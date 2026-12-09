//! Operator alerts to the admin chat, deduplicated per key to one an hour (stored in `mm_meta`, so a restart does
//! not repeat them). Alert text carries counts and fixed words only. Shared by the Telegram supervisor (its own
//! checks) and the anomaly monitor.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::api::TelegramApi;
use super::repo;
use crate::runtime::metrics;

pub(crate) struct Alerter {
    pool: SqlitePool,
    api: Arc<dyn TelegramApi>,
    chat: i64,
    enabled: bool,
    dedup: Duration,
}

impl Alerter {
    pub(crate) fn new(pool: SqlitePool, api: Arc<dyn TelegramApi>, chat: i64, enabled: bool, dedup: Duration) -> Self {
        Self { pool, api, chat, enabled, dedup }
    }

    /// Send `text` unless the same key was sent within the dedup window. The key is recorded before sending, so a
    /// crash between the two loses one alert rather than repeating it.
    pub(crate) async fn alert(&self, key: &str, text: &str) -> bool {
        if !self.enabled || self.chat == 0 {
            return false;
        }
        let meta = format!("alert_at:{key}");
        if let Ok(Some(at)) = repo::get_meta(&self.pool, &meta).await {
            if let Ok(at) = DateTime::parse_from_rfc3339(&at) {
                if (Utc::now() - at.with_timezone(&Utc)).to_std().map(|age| age < self.dedup).unwrap_or(true) {
                    return false;
                }
            }
        }
        let _ = repo::set_meta(&self.pool, &meta, &repo::now_str()).await;
        match self.api.send_message(self.chat, &format!("Matchwise alert: {text}"), None).await {
            Ok(_) => {
                metrics::inc_alert(key);
                true
            }
            Err(error) => {
                log::warn!("could not deliver an operator alert: {error}");
                false
            }
        }
    }
}
