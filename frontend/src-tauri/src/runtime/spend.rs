//! Estimated model spend read from `mm_model_usage` and the prices `apply_config` stores in `mm_meta`.
//!
//! Tokens are estimated as characters / 4, rounded up per call, so the number never understates a call. Prices are
//! USD per million tokens. A price of 0 reports spend as 0; the metric is still exposed.

use crate::ai::repo as ai_repo;
use crate::telegram::repo;
use sqlx::SqlitePool;

pub const PRICE_INPUT_KEY: &str = "spend_price_input";
pub const PRICE_OUTPUT_KEY: &str = "spend_price_output";
pub const CAP_KEY: &str = "spend_cap_usd";

/// Estimated USD for one call: `ceil(chars / 4) / 1e6 × price`, input and output summed.
pub fn call_usd(input_chars: i64, output_chars: i64, input_price: f64, output_price: f64) -> f64 {
    let tokens = |chars: i64| ((chars.max(0) as f64) / 4.0).ceil();
    (tokens(input_chars) * input_price + tokens(output_chars) * output_price) / 1_000_000.0
}

pub async fn prices(pool: &SqlitePool) -> Result<(f64, f64), String> {
    let input = repo::get_meta(pool, PRICE_INPUT_KEY)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    let output = repo::get_meta(pool, PRICE_OUTPUT_KEY)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    Ok((input, output))
}

pub async fn cap_usd(pool: &SqlitePool) -> Result<f64, String> {
    Ok(repo::get_meta(pool, CAP_KEY)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0))
}

/// Estimated spend over the rolling 24 hours ending at `now` (unix seconds).
pub async fn spend_usd_24h(pool: &SqlitePool, now: i64) -> Result<f64, String> {
    let (input_price, output_price) = prices(pool).await?;
    let rows = ai_repo::usage_since(pool, now - 86_400)
        .await
        .map_err(|e| e.to_string())?;
    // `f64`'s empty sum is `-0.0`; an estimate is never negative, so normalise the sign.
    Ok(rows
        .iter()
        .map(|row| call_usd(row.input_chars, row.output_chars, input_price, output_price))
        .sum::<f64>()
        .max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_is_rounded_up_per_call() {
        // 400 chars = 100 tokens; 1000 chars = 250 tokens.
        assert_eq!(call_usd(400, 1000, 1.0, 2.0), (100.0 + 500.0) / 1_000_000.0);
        // 401 chars = 101 tokens (ceil), never 100.
        assert_eq!(call_usd(401, 0, 1_000_000.0, 0.0), 101.0);
        // Zero prices report zero.
        assert_eq!(call_usd(10_000, 10_000, 0.0, 0.0), 0.0);
        // Empty call contributes nothing.
        assert_eq!(call_usd(0, 0, 3.0, 3.0), 0.0);
    }
}
