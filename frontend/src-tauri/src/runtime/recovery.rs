//! Boot-time recovery: undo what a crash or `kill -9` left half-finished, and nothing else.
//!
//! A run that was `running` when the process died will never finish; it is marked `interrupted` so that the
//! history is honest and nothing waits on it. Work items for profiles that can no longer be worked on are
//! dropped. Model-call rows age out of the budget window on their own, so they are left alone.

use chrono::Utc;
use sqlx::SqlitePool;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    pub interrupted_runs: u64,
    pub cleared_work: u64,
}

pub async fn recover(pool: &SqlitePool) -> Result<Recovered, String> {
    let now = Utc::now().to_rfc3339();
    let interrupted_runs = sqlx::query(
        "UPDATE mm_agent_runs SET status = 'interrupted', stop_reason = 'interrupted', finished_at = ? WHERE status = 'running'",
    )
    .bind(now)
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?
    .rows_affected();
    let cleared_work = sqlx::query(
        "DELETE FROM mm_agent_work WHERE profile_id NOT IN (SELECT id FROM mm_profiles WHERE status = 'active')",
    )
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?
    .rows_affected();
    Ok(Recovered {
        interrupted_runs,
        cleared_work,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn marks_running_runs_interrupted_and_is_idempotent() {
        let pool = pool().await;
        sqlx::query("INSERT INTO mm_agent_runs (org_id, profile_id, status, actor, created_at) VALUES ('default','p','running','agent','t')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO mm_agent_runs (org_id, profile_id, status, actor, created_at) VALUES ('default','p','finished','agent','t')")
            .execute(&pool).await.unwrap();
        let first = recover(&pool).await.unwrap();
        assert_eq!(first.interrupted_runs, 1);
        let status: String = sqlx::query_scalar("SELECT status FROM mm_agent_runs WHERE id = 1")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(status, "interrupted");
        let finished: Option<String> = sqlx::query_scalar("SELECT finished_at FROM mm_agent_runs WHERE id = 1")
            .fetch_one(&pool).await.unwrap();
        assert!(finished.is_some());
        assert_eq!(recover(&pool).await.unwrap(), Recovered::default());
    }
}
