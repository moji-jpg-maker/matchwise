//! Durable agent request accounting. The atomic INSERT prevents concurrent
//! callers from reserving the same final slot. Human requests are excluded.
use crate::mm::{autonomy_repo::AutonomyRepo, repository::ORG};
use sqlx::SqlitePool;

pub const MODEL_CALL_LIMIT: &str = "model_call_limit";
pub const MODEL_CALL_LIMIT_HOUR: &str = "model_call_limit:hour";
pub const MODEL_CALL_LIMIT_DAY: &str = "model_call_limit:day";

pub fn is_model_call_limit(error: &str) -> bool {
    matches!(error, MODEL_CALL_LIMIT | MODEL_CALL_LIMIT_HOUR | MODEL_CALL_LIMIT_DAY)
}

pub fn budget_name(error: &str) -> &'static str {
    if error == MODEL_CALL_LIMIT_DAY {
        "model_calls_per_day"
    } else {
        "model_calls_per_hour"
    }
}

pub async fn reserve_model_call(pool: &SqlitePool, run_id: i64, kind: &str) -> Result<(), String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    let result = sqlx::query("INSERT INTO mm_agent_model_calls (org_id, run_id, kind, started_at) SELECT ?, ?, ?, ? WHERE (SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id = ? AND started_at > ?) < ? AND (SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id = ? AND started_at > ?) < ?")
        .bind(ORG).bind(run_id).bind(kind).bind(now)
        .bind(ORG).bind(now - 3600).bind(i64::from(policy.budgets.model_calls_per_hour))
        .bind(ORG).bind(now - 86_400).bind(i64::from(policy.budgets.model_calls_per_day))
        .execute(pool).await.map_err(|e| e.to_string())?;
    if result.rows_affected() == 0 {
        let hour: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls WHERE org_id = ? AND started_at > ?")
            .bind(ORG).bind(now - 3600).fetch_one(pool).await.map_err(|e| e.to_string())?;
        return Err(if hour >= i64::from(policy.budgets.model_calls_per_hour) {
            MODEL_CALL_LIMIT_HOUR
        } else {
            MODEL_CALL_LIMIT_DAY
        }
        .into());
    }
    Ok(())
}

/// Read-only admission preview. Delivery repeats this count inside its write transaction.
#[cfg(test)]
pub async fn introduction_allowed(pool: &SqlitePool, a: &str, b: &str) -> Result<bool, String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|e| e.to_string())?;
    let mut counts = [0u64; 2];
    for (index, profile) in [a, b].iter().enumerate() {
        counts[index] = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_matches WHERE org_id = ? AND (profile_a = ? OR profile_b = ?) AND status IN ('introduction_proposed', 'both_interested', 'contact_exchanged', 'conversation', 'meeting', 'feedback')")
            .bind(ORG).bind(profile).bind(profile).fetch_one(pool).await.map_err(|e| e.to_string())? as u64;
    }
    Ok(policy.budgets.introduction_allowed(counts[0], counts[1]))
}
