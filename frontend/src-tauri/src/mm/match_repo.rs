use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{Interest, MatchStatus, Outcome};
use serde_json::Value as Json;
use sqlx::{Row, SqlitePool};
use std::collections::BTreeMap;

use super::repository::ORG;

fn bad(msg: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(msg.into())
}

#[derive(Debug, Clone)]
pub struct MatchRow {
    pub id: String,
    pub profile_a: String,
    pub profile_b: String,
    pub source_profile: Option<String>,
    pub rule_set_id: String,
    pub rule_set_version: u32,
    pub scoring_config_id: Option<String>,
    pub scoring_config_version: Option<u32>,
    pub status: MatchStatus,
    pub hold_reason: Option<String>,
    pub a_response: Interest,
    pub b_response: Interest,
    pub outcome: Option<Outcome>,
    pub outcome_by: Option<String>,
    pub override_reason: Option<String>,
    pub override_by: Option<String>,
    pub weight_overrides: BTreeMap<String, f64>,
    pub hidden: bool,
    pub created_at: String,
    pub updated_at: String,
}

pub struct SnapshotRow {
    pub rule_set_version: u32,
    pub scoring_config_id: Option<String>,
    pub scoring_config_version: Option<u32>,
    pub trigger: String,
    pub scorecard: Json,
    pub created_at: String,
}

pub struct NoteRow {
    pub id: i64,
    pub text: String,
    pub created_at: String,
}

pub struct EventRow {
    pub id: i64,
    pub undo_event_id: Option<i64>,
    pub at: String,
    pub actor: String,
    pub kind: String,
    pub from_status: Option<String>,
    pub to_status: Option<String>,
    pub detail: Option<String>,
}

/// Store a pair in a fixed order so (x, y) and (y, x) are the same match.
pub fn pair_key(a: &str, b: &str) -> (String, String) {
    if a <= b { (a.to_string(), b.to_string()) } else { (b.to_string(), a.to_string()) }
}

const COLS: &str = "id, profile_a, profile_b, source_profile, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, status, hold_reason, a_response, b_response, outcome, outcome_by, override_reason, override_by, weight_overrides, hidden, created_at, updated_at";

fn row_to_match(r: &sqlx::sqlite::SqliteRow) -> Result<MatchRow, sqlx::Error> {
    let status: String = r.get("status");
    let a: String = r.get("a_response");
    let b: String = r.get("b_response");
    let outcome: Option<String> = r.get("outcome");
    let weights: Option<String> = r.get("weight_overrides");
    Ok(MatchRow {
        id: r.get("id"),
        profile_a: r.get("profile_a"),
        profile_b: r.get("profile_b"),
        source_profile: r.get("source_profile"),
        rule_set_id: r.get("rule_set_id"),
        rule_set_version: r.get::<i64, _>("rule_set_version") as u32,
        scoring_config_id: r.get("scoring_config_id"),
        scoring_config_version: r.get::<Option<i64>, _>("scoring_config_version").map(|v| v as u32),
        status: status.parse().map_err(bad)?,
        hold_reason: r.get("hold_reason"),
        a_response: a.parse().map_err(bad)?,
        b_response: b.parse().map_err(bad)?,
        outcome: outcome.map(|o| o.parse().map_err(bad)).transpose()?,
        outcome_by: r.get("outcome_by"),
        override_reason: r.get("override_reason"),
        override_by: r.get("override_by"),
        weight_overrides: match weights {
            Some(w) => serde_json::from_str(&w).map_err(|e| bad(e.to_string()))?,
            None => BTreeMap::new(),
        },
        hidden: r.get::<i64, _>("hidden") != 0,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub struct MatchRepo;

impl MatchRepo {
    pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<MatchRow>, sqlx::Error> {
        let row = sqlx::query(&format!("SELECT {COLS} FROM mm_matches WHERE id = ? AND org_id = ?")).bind(id).bind(ORG).fetch_optional(pool).await?;
        row.as_ref().map(row_to_match).transpose()
    }

    pub async fn find_by_pair(pool: &SqlitePool, x: &str, y: &str) -> Result<Option<MatchRow>, sqlx::Error> {
        let (a, b) = pair_key(x, y);
        let row = sqlx::query(&format!("SELECT {COLS} FROM mm_matches WHERE org_id = ? AND profile_a = ? AND profile_b = ?"))
            .bind(ORG).bind(a).bind(b).fetch_optional(pool).await?;
        row.as_ref().map(row_to_match).transpose()
    }

    /// Every match with its latest score snapshot (JSON), newest activity first.
    pub async fn list(pool: &SqlitePool) -> Result<Vec<(MatchRow, Option<Json>)>, sqlx::Error> {
        let sql = format!(
            "SELECT {COLS}, (SELECT s.scorecard FROM mm_match_snapshots s WHERE s.match_id = mm_matches.id ORDER BY s.id DESC LIMIT 1) AS card
             FROM mm_matches WHERE org_id = ? ORDER BY updated_at DESC"
        );
        let rows = sqlx::query(&sql).bind(ORG).fetch_all(pool).await?;
        rows.iter()
            .map(|r| {
                let card: Option<String> = r.get("card");
                let card = card.map(|c| serde_json::from_str(&c).map_err(|e| bad(e.to_string()))).transpose()?;
                Ok((row_to_match(r)?, card))
            })
            .collect()
    }

    /// One page of matches with the latest snapshot, newest activity first. Names are not loaded here: the caller
    /// loads names only for the page's profiles.
    pub async fn page(
        pool: &SqlitePool,
        status: Option<MatchStatus>,
        include_hidden: bool,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<(MatchRow, Option<Json>)>, sqlx::Error> {
        let mut sql = format!(
            "SELECT {COLS}, (SELECT s.scorecard FROM mm_match_snapshots s WHERE s.match_id = mm_matches.id ORDER BY s.id DESC LIMIT 1) AS card
             FROM mm_matches WHERE org_id = ?"
        );
        if status.is_some() {
            sql.push_str(" AND status = ?");
        }
        if !include_hidden {
            sql.push_str(" AND hidden = 0");
        }
        sql.push_str(" ORDER BY updated_at DESC LIMIT ? OFFSET ?");
        let mut query = sqlx::query(&sql).bind(ORG);
        if let Some(status) = status {
            query = query.bind(status.as_str());
        }
        let rows = query.bind(limit.max(0)).bind(offset.max(0)).fetch_all(pool).await?;
        rows.iter()
            .map(|r| {
                let card: Option<String> = r.get("card");
                let card = card.map(|c| serde_json::from_str(&c).map_err(|e| bad(e.to_string()))).transpose()?;
                Ok((row_to_match(r)?, card))
            })
            .collect()
    }

    /// One page of matches involving one profile.
    pub async fn page_for_profile(
        pool: &SqlitePool,
        profile_id: &str,
        status: Option<MatchStatus>,
        include_hidden: bool,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<(MatchRow, Option<Json>)>, sqlx::Error> {
        let mut sql = format!(
            "SELECT {COLS}, (SELECT s.scorecard FROM mm_match_snapshots s WHERE s.match_id = mm_matches.id ORDER BY s.id DESC LIMIT 1) AS card
             FROM mm_matches WHERE org_id = ? AND (profile_a = ? OR profile_b = ?)"
        );
        if status.is_some() {
            sql.push_str(" AND status = ?");
        }
        if !include_hidden {
            sql.push_str(" AND hidden = 0");
        }
        sql.push_str(" ORDER BY updated_at DESC LIMIT ? OFFSET ?");
        let mut query = sqlx::query(&sql).bind(ORG).bind(profile_id).bind(profile_id);
        if let Some(status) = status {
            query = query.bind(status.as_str());
        }
        let rows = query.bind(limit.max(0)).bind(offset.max(0)).fetch_all(pool).await?;
        rows.iter()
            .map(|r| {
                let card: Option<String> = r.get("card");
                let card = card.map(|c| serde_json::from_str(&c).map_err(|e| bad(e.to_string()))).transpose()?;
                Ok((row_to_match(r)?, card))
            })
            .collect()
    }

    /// Create the match, its first snapshot and a "created" event in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_as(
        pool: &SqlitePool,
        actor: Actor,
        x: &str,
        y: &str,
        source_profile: Option<&str>,
        rule_set_id: &str,
        rule_set_version: u32,
        scoring_config_id: Option<&str>,
        scoring_config_version: Option<u32>,
        status: MatchStatus,
        scorecard: &Json,
    ) -> Result<String, sqlx::Error> {
        let actor_text = actor.as_text();
        let (a, b) = pair_key(x, y);
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO mm_matches (id, org_id, profile_a, profile_b, source_profile, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(&id).bind(ORG).bind(&a).bind(&b).bind(source_profile).bind(rule_set_id).bind(rule_set_version as i64)
            .bind(scoring_config_id).bind(scoring_config_version.map(|v| v as i64)).bind(status.as_str()).bind(&now).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_match_snapshots (match_id, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, trigger, scorecard, created_at) VALUES (?, ?, ?, ?, ?, 'created', ?, ?)")
            .bind(&id).bind(rule_set_id).bind(rule_set_version as i64).bind(scoring_config_id).bind(scoring_config_version.map(|v| v as i64))
            .bind(scorecard.to_string()).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, 'created', NULL, ?, NULL)")
            .bind(&id).bind(&now).bind(&actor_text).bind(status.as_str())
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(id)
    }

    pub async fn latest_snapshot(pool: &SqlitePool, id: &str) -> Result<Option<SnapshotRow>, sqlx::Error> {
        let row = sqlx::query("SELECT rule_set_version, scoring_config_id, scoring_config_version, trigger, scorecard, created_at FROM mm_match_snapshots WHERE match_id = ? ORDER BY id DESC LIMIT 1")
            .bind(id).fetch_optional(pool).await?;
        row.map(|r| {
            let card: String = r.get("scorecard");
            Ok(SnapshotRow {
                rule_set_version: r.get::<i64, _>("rule_set_version") as u32,
                scoring_config_id: r.get("scoring_config_id"),
                scoring_config_version: r.get::<Option<i64>, _>("scoring_config_version").map(|v| v as u32),
                trigger: r.get("trigger"),
                scorecard: serde_json::from_str(&card).map_err(|e| bad(e.to_string()))?,
                created_at: r.get("created_at"),
            })
        })
        .transpose()
    }

    pub async fn snapshot_count(pool: &SqlitePool, id: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM mm_match_snapshots WHERE match_id = ?").bind(id).fetch_one(pool).await
    }

    /// Store a new snapshot and, if requested, switch the match to a different rule-set version, with an event.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_snapshot_as(
        pool: &SqlitePool,
        actor: Actor,
        id: &str,
        rule_set_id: &str,
        rule_set_version: u32,
        scoring_config_id: Option<&str>,
        scoring_config_version: Option<u32>,
        trigger: &str,
        scorecard: &Json,
        weights: Option<&BTreeMap<String, f64>>,
    ) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO mm_match_snapshots (match_id, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, trigger, scorecard, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(id).bind(rule_set_id).bind(rule_set_version as i64).bind(scoring_config_id).bind(scoring_config_version.map(|v| v as i64))
            .bind(trigger).bind(scorecard.to_string()).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE mm_matches SET rule_set_version = ?, scoring_config_id = ?, scoring_config_version = ?, updated_at = ? WHERE id = ?")
            .bind(rule_set_version as i64).bind(scoring_config_id).bind(scoring_config_version.map(|v| v as i64)).bind(&now).bind(id)
            .execute(&mut *tx).await?;
        if let Some(w) = weights {
            let json = if w.is_empty() { None } else { Some(serde_json::to_string(w).map_err(|e| bad(e.to_string()))?) };
            sqlx::query("UPDATE mm_matches SET weight_overrides = ? WHERE id = ?").bind(json).bind(id).execute(&mut *tx).await?;
        }
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, ?, NULL, NULL, ?)")
            .bind(id).bind(&now).bind(&actor_text).bind(trigger).bind(format!("rule set v{rule_set_version}"))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Move to a new status, optionally recording an outcome and an override reason, plus the event: one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_transition_as(
        pool: &SqlitePool,
        actor: Actor,
        id: &str,
        from: MatchStatus,
        to: MatchStatus,
        outcome: Option<Outcome>,
        override_reason: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::record_transition_on(&mut tx, actor, id, from, to, outcome, override_reason, detail).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Shared transaction path for transitions that atomically enqueue candidate messages.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_transition_on(
        connection: &mut sqlx::SqliteConnection, actor: Actor, id: &str,
        from: MatchStatus, to: MatchStatus, outcome: Option<Outcome>,
        override_reason: Option<&str>, detail: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        if to == MatchStatus::ContactExchanged {
            let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_match_chats WHERE match_id=? AND status!='shared')")
                .bind(id).fetch_one(&mut *connection).await?;
            if pending { return Err(bad("Both payments must be confirmed before sharing contacts")); }
        }
        if to == MatchStatus::Closed && actor.is_agent() {
            let evidenced: bool = sqlx::query_scalar("SELECT outcome IS NOT NULL AND (COALESCE(outcome_by,'') NOT LIKE 'agent:%' OR agent_outcome_evidenced=1) FROM mm_matches WHERE id=?")
                .bind(id).fetch_one(&mut *connection).await?;
            if !evidenced { return Err(bad("No evidence for an outcome")); }
        }
        let prior = sqlx::query("SELECT override_reason, override_by FROM mm_matches WHERE id = ?")
            .bind(id).fetch_one(&mut *connection).await?;
        let updated = sqlx::query("UPDATE mm_matches SET status = ?, outcome = COALESCE(?, outcome), outcome_by = CASE WHEN ? IS NOT NULL THEN ? ELSE outcome_by END, override_reason = COALESCE(?, override_reason), override_by = CASE WHEN ? IS NOT NULL THEN ? ELSE override_by END, updated_at = ? WHERE id = ? AND status = ?")
            .bind(to.as_str()).bind(outcome.map(|o| o.as_str())).bind(outcome.map(|o| o.as_str())).bind(&actor_text).bind(override_reason).bind(override_reason).bind(&actor_text).bind(&now).bind(id).bind(from.as_str())
            .execute(&mut *connection).await?;
        if updated.rows_affected() != 1 { return Err(bad("Match status changed")); }
        let event = sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, 'status_changed', ?, ?, ?)")
            .bind(id).bind(&now).bind(&actor_text).bind(from.as_str()).bind(to.as_str()).bind(detail)
            .execute(&mut *connection).await?;
        if actor == Actor::Candidate && matches!(to, MatchStatus::Conversation | MatchStatus::Meeting | MatchStatus::Feedback | MatchStatus::Stopped) {
            sqlx::query("INSERT INTO mm_match_events (match_id,at,actor,kind) VALUES (?,?,?,\'outcome_button\')")
                .bind(id).bind(Utc::now().to_rfc3339()).bind(&actor_text).execute(&mut *connection).await?;
        }
        if to == MatchStatus::BothInterested {
            crate::telegram::match_chat::open_on(connection, id).await?;
        } else if to == MatchStatus::Declined {
            crate::telegram::match_chat::end_on(connection, id).await?;
        }
        if actor.is_agent() && matches!((from, to),
            (MatchStatus::Identified, MatchStatus::Recommended) | (MatchStatus::Recommended, MatchStatus::Reviewed)) {
            sqlx::query("INSERT INTO mm_agent_transition_undo (event_id, prior_override_reason, prior_override_by) VALUES (?, ?, ?)")
                .bind(event.last_insert_rowid()).bind(prior.get::<Option<String>, _>("override_reason"))
                .bind(prior.get::<Option<String>, _>("override_by")).execute(&mut *connection).await?;
        }
        Ok(())
    }

    /// Restore only the latest lifecycle event, atomically. A later move away and back still invalidates the receipt.
    pub async fn undo_agent_transition(pool: &SqlitePool, event_id: i64) -> Result<String, sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query("SELECT e.match_id, e.from_status, e.to_status, u.prior_override_reason, u.prior_override_by FROM mm_match_events e JOIN mm_agent_transition_undo u ON u.event_id = e.id JOIN mm_matches m ON m.id = e.match_id WHERE e.id = ? AND u.undone_at IS NULL AND m.status = e.to_status AND NOT EXISTS (SELECT 1 FROM mm_match_events later WHERE later.match_id = e.match_id AND later.id > e.id AND later.to_status IS NOT NULL)")
            .bind(event_id).fetch_optional(&mut *tx).await?.ok_or_else(|| bad("Transition is no longer undoable"))?;
        let id: String = row.get("match_id");
        let from: String = row.get("from_status");
        let to: String = row.get("to_status");
        // The receipt table is only populated for these two transitions; also check on read.
        if !matches!((from.as_str(), to.as_str()), ("identified", "recommended") | ("recommended", "reviewed")) {
            return Err(bad("Transition is not undoable"));
        }
        let now = Utc::now().to_rfc3339();
        let updated = sqlx::query("UPDATE mm_matches SET status = ?, override_reason = ?, override_by = ?, updated_at = ? WHERE id = ? AND status = ?")
            .bind(&from).bind(row.get::<Option<String>, _>("prior_override_reason"))
            .bind(row.get::<Option<String>, _>("prior_override_by")).bind(&now).bind(&id).bind(&to).execute(&mut *tx).await?;
        if updated.rows_affected() != 1 { return Err(bad("Match status changed")); }
        sqlx::query("UPDATE mm_agent_transition_undo SET undone_at = ? WHERE event_id = ?")
            .bind(&now).bind(event_id).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, 'matchmaker', 'transition_undone', ?, ?, ?)")
            .bind(&id).bind(&now).bind(&to).bind(&from).bind(event_id.to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Record what the two people said and any status change that follows, in one transaction.
    pub async fn record_responses_as(
        pool: &SqlitePool,
        actor: Actor,
        id: &str,
        from: MatchStatus,
        a: Interest,
        b: Interest,
        new_status: Option<MatchStatus>,
        who: &str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::record_responses_on(&mut tx, actor, id, from, a, b, new_status, who).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn record_one_response(pool: &SqlitePool, id: &str, side: &str, response: Interest, expected: Option<MatchStatus>) -> Result<(MatchStatus, MatchStatus), sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(&format!("SELECT {COLS} FROM mm_matches WHERE id=? AND org_id=?"))
            .bind(id).bind(ORG).fetch_one(&mut *tx).await?;
        let pair = row_to_match(&row)?;
        if expected.is_some_and(|status| status != pair.status) || !matchmaking_core::can_record_responses(pair.status) {
            return Err(bad("Match status changed"));
        }
        let (first, second) = match side {
            "a" => (response, pair.b_response),
            "b" => (pair.a_response, response),
            _ => return Err(bad("Unknown match side")),
        };
        let next = matchmaking_core::apply_responses(pair.status, first, second);
        Self::record_responses_on(&mut tx, Actor::Matchmaker, id, pair.status, first, second, next, side).await?;
        tx.commit().await?;
        Ok((pair.status, next.unwrap_or(pair.status)))
    }

    async fn record_responses_on(
        conn: &mut sqlx::SqliteConnection, actor: Actor, id: &str, from: MatchStatus,
        a: Interest, b: Interest, new_status: Option<MatchStatus>, who: &str,
    ) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        let updated = sqlx::query("UPDATE mm_matches SET a_response = ?, b_response = ?, status = COALESCE(?, status), updated_at = ? WHERE id = ? AND status=?")
            .bind(a.as_str()).bind(b.as_str()).bind(new_status.map(|s| s.as_str())).bind(&now).bind(id).bind(from.as_str())
            .execute(&mut *conn).await?;
        if updated.rows_affected() != 1 { return Err(bad("Match status changed")); }
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, 'response_recorded', NULL, NULL, ?)")
            .bind(id).bind(&now).bind(&actor_text).bind(format!("{who}: a={}, b={}", a.as_str(), b.as_str()))
            .execute(&mut *conn).await?;
        if let Some(to) = new_status {
            if to == MatchStatus::BothInterested {
                crate::telegram::match_chat::open_on(conn, id).await?;
            } else if to == MatchStatus::Declined {
                crate::telegram::match_chat::end_on(conn, id).await?;
            }
            sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, 'system', 'status_changed', ?, ?, 'follows from the responses')")
                .bind(id).bind(&now).bind(from.as_str()).bind(to.as_str())
                .execute(&mut *conn).await?;
        }
        Ok(())
    }

    pub async fn set_outcome_as(pool: &SqlitePool, actor: Actor, id: &str, outcome: Outcome) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::set_outcome_on(&mut tx, actor, id, outcome, false).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn set_outcome_on(conn: &mut sqlx::SqliteConnection, actor: Actor, id: &str, outcome: Outcome, evidenced: bool) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE mm_matches SET outcome=?,outcome_by=?,updated_at=?,agent_outcome_evidenced=? WHERE id=?")
            .bind(outcome.as_str()).bind(&actor_text).bind(&now).bind(evidenced).bind(id).execute(&mut *conn).await?;
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, 'outcome_recorded', NULL, NULL, ?)")
            .bind(id).bind(&now).bind(&actor_text).bind(outcome.as_str()).execute(conn).await?;
        Ok(())
    }

    /// Set or clear the "waiting for more information" hold.
    pub async fn set_hold_as(pool: &SqlitePool, actor: Actor, id: &str, reason: Option<&str>) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("UPDATE mm_matches SET hold_reason = ?, updated_at = ? WHERE id = ?").bind(reason).bind(&now).bind(id).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, ?, NULL, NULL, ?)")
            .bind(id).bind(&now).bind(&actor_text).bind(if reason.is_some() { "info_requested" } else { "hold_cleared" }).bind(reason)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_hidden_as(pool: &SqlitePool, actor: Actor, id: &str, hidden: bool) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("UPDATE mm_matches SET hidden = ?, updated_at = ? WHERE id = ?").bind(hidden).bind(&now).bind(id).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, ?, NULL, NULL, NULL)")
            .bind(id).bind(&now).bind(&actor_text).bind(if hidden { "hidden" } else { "unhidden" }).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn add_note_as(pool: &SqlitePool, actor: Actor, id: &str, text: &str) -> Result<(), sqlx::Error> {
        let actor_text = actor.as_text();
        let now = Utc::now().to_rfc3339();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO mm_match_notes (match_id, text, created_at) VALUES (?, ?, ?)").bind(id).bind(text).bind(&now).execute(&mut *tx).await?;
        sqlx::query("UPDATE mm_matches SET updated_at = ? WHERE id = ?").bind(&now).bind(id).execute(&mut *tx).await?;
        // the event deliberately carries no text
        sqlx::query("INSERT INTO mm_match_events (match_id, at, actor, kind, from_status, to_status, detail) VALUES (?, ?, ?, 'note_added', NULL, NULL, NULL)")
            .bind(id).bind(&now).bind(&actor_text).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn notes(pool: &SqlitePool, id: &str) -> Result<Vec<NoteRow>, sqlx::Error> {
        let rows = sqlx::query("SELECT id, text, created_at FROM mm_match_notes WHERE match_id = ? ORDER BY id DESC").bind(id).fetch_all(pool).await?;
        Ok(rows.iter().map(|r| NoteRow { id: r.get("id"), text: r.get("text"), created_at: r.get("created_at") }).collect())
    }

    pub async fn events(pool: &SqlitePool, id: &str) -> Result<Vec<EventRow>, sqlx::Error> {
        let rows = sqlx::query("SELECT e.id, e.at, e.actor, e.kind, e.from_status, e.to_status, e.detail,
            CASE WHEN u.undone_at IS NULL AND m.status = e.to_status AND NOT EXISTS
                (SELECT 1 FROM mm_match_events later WHERE later.match_id = e.match_id AND later.id > e.id AND later.to_status IS NOT NULL)
                THEN u.event_id END AS undo_event_id
            FROM mm_match_events e LEFT JOIN mm_agent_transition_undo u ON u.event_id = e.id
            JOIN mm_matches m ON m.id = e.match_id WHERE e.match_id = ? ORDER BY e.id DESC").bind(id).fetch_all(pool).await?;
        Ok(rows
            .iter()
            .map(|r| EventRow { id: r.get("id"), undo_event_id: r.get("undo_event_id"), at: r.get("at"), actor: r.get("actor"), kind: r.get("kind"), from_status: r.get("from_status"), to_status: r.get("to_status"), detail: r.get("detail") })
            .collect())
    }

    pub async fn counts(pool: &SqlitePool) -> Result<BTreeMap<String, i64>, sqlx::Error> {
        let rows = sqlx::query("SELECT status, count(*) AS n FROM mm_matches WHERE org_id = ? AND hidden = 0 GROUP BY status").bind(ORG).fetch_all(pool).await?;
        Ok(rows.iter().map(|r| (r.get::<String, _>("status"), r.get::<i64, _>("n"))).collect())
    }

    /// The matchmaker's own writes. Each `*_as` variant takes the [`Actor`] that is recorded on the event.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        pool: &SqlitePool,
        x: &str,
        y: &str,
        source_profile: Option<&str>,
        rule_set_id: &str,
        rule_set_version: u32,
        scoring_config_id: Option<&str>,
        scoring_config_version: Option<u32>,
        status: MatchStatus,
        scorecard: &Json,
    ) -> Result<String, sqlx::Error> {
        Self::create_as(pool, Actor::Matchmaker, x, y, source_profile, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, status, scorecard).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_snapshot(
        pool: &SqlitePool,
        id: &str,
        rule_set_id: &str,
        rule_set_version: u32,
        scoring_config_id: Option<&str>,
        scoring_config_version: Option<u32>,
        trigger: &str,
        scorecard: &Json,
        weights: Option<&BTreeMap<String, f64>>,
    ) -> Result<(), sqlx::Error> {
        Self::add_snapshot_as(pool, Actor::Matchmaker, id, rule_set_id, rule_set_version, scoring_config_id, scoring_config_version, trigger, scorecard, weights).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_transition(
        pool: &SqlitePool,
        id: &str,
        from: MatchStatus,
        to: MatchStatus,
        outcome: Option<Outcome>,
        override_reason: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        Self::record_transition_as(pool, Actor::Matchmaker, id, from, to, outcome, override_reason, detail).await
    }

    pub async fn record_responses(
        pool: &SqlitePool,
        id: &str,
        from: MatchStatus,
        a: Interest,
        b: Interest,
        new_status: Option<MatchStatus>,
        who: &str,
    ) -> Result<(), sqlx::Error> {
        Self::record_responses_as(pool, Actor::Matchmaker, id, from, a, b, new_status, who).await
    }

    pub async fn set_outcome(pool: &SqlitePool, id: &str, outcome: Outcome) -> Result<(), sqlx::Error> {
        Self::set_outcome_as(pool, Actor::Matchmaker, id, outcome).await
    }

    pub async fn set_hold(pool: &SqlitePool, id: &str, reason: Option<&str>) -> Result<(), sqlx::Error> {
        Self::set_hold_as(pool, Actor::Matchmaker, id, reason).await
    }

    pub async fn set_hidden(pool: &SqlitePool, id: &str, hidden: bool) -> Result<(), sqlx::Error> {
        Self::set_hidden_as(pool, Actor::Matchmaker, id, hidden).await
    }

    pub async fn add_note(pool: &SqlitePool, id: &str, text: &str) -> Result<(), sqlx::Error> {
        Self::add_note_as(pool, Actor::Matchmaker, id, text).await
    }
}
