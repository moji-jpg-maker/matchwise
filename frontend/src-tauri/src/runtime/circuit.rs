//! The model circuit breaker, derived from `mm_model_usage` so it survives a restart.
//!
//! Open: the last five usage rows are all non-`ok` and the newest is under five minutes old. Half-open: more than
//! five minutes have passed since the newest failure, so one tick may probe the model. A successful probe writes an
//! `ok` row and closes the breaker; a failed one re-opens it.

use sqlx::SqlitePool;

use crate::ai::repo;

pub const FAILURE_WINDOW_SECS: i64 = 300;
pub const STREAK: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Closed,
    Open,
    HalfOpen,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Closed => "closed",
            State::Open => "open",
            State::HalfOpen => "half_open",
        }
    }
}

/// `rows` are newest first. Pure so the thresholds are unit-tested without a database.
pub fn state_from(rows: &[(i64, String)], now: i64) -> State {
    if rows.len() < STREAK {
        return State::Closed;
    }
    let last = &rows[..STREAK];
    if last.iter().any(|(_, outcome)| outcome == "ok") {
        return State::Closed;
    }
    let newest = last[0].0;
    if now - newest < FAILURE_WINDOW_SECS {
        State::Open
    } else {
        State::HalfOpen
    }
}

pub async fn state(pool: &SqlitePool, now: i64) -> State {
    let rows = match repo::usage_since(pool, now - 86_400).await {
        Ok(rows) => rows,
        Err(_) => return State::Closed,
    };
    let rows: Vec<(i64, String)> = rows.into_iter().map(|row| (row.at, row.outcome)).collect();
    state_from(&rows, now)
}

/// Whether new model calls must be refused right now. Half-open allows the single probe.
pub async fn is_open(pool: &SqlitePool, now: i64) -> bool {
    state(pool, now).await == State::Open
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failures(at: i64, n: usize) -> Vec<(i64, String)> {
        (0..n).map(|i| (at - i as i64, "server".to_string())).collect()
    }

    #[test]
    fn fewer_than_five_rows_is_closed() {
        assert_eq!(state_from(&failures(1_000, 4), 1_000), State::Closed);
    }

    #[test]
    fn five_recent_failures_open_the_circuit() {
        assert_eq!(state_from(&failures(1_000, 5), 1_000), State::Open);
        assert_eq!(state_from(&failures(1_000, 5), 1_000 + 299), State::Open);
    }

    #[test]
    fn after_five_minutes_it_is_half_open() {
        assert_eq!(state_from(&failures(1_000, 5), 1_000 + 300), State::HalfOpen);
    }

    #[test]
    fn any_ok_in_the_last_five_closes_it() {
        let mut rows = failures(1_000, 5);
        rows[2].1 = "ok".into();
        assert_eq!(state_from(&rows, 1_000), State::Closed);
    }

    #[test]
    fn a_failed_probe_reopens_it() {
        let mut rows = failures(1_000, 5);
        // The probe failed a minute after the last failure: five newest are still all non-ok.
        rows.insert(0, (1_060, "server".to_string()));
        assert_eq!(state_from(&rows, 1_060), State::Open);
        // A successful probe closes it.
        rows[0].1 = "ok".into();
        assert_eq!(state_from(&rows, 1_060), State::Closed);
    }
}
