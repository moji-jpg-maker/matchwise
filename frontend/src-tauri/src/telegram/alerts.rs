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
    /// Every operator chat that receives alerts. Empty or `enabled = false` turns alerts off.
    recipients: Vec<i64>,
    enabled: bool,
    dedup: Duration,
}

impl Alerter {
    pub(crate) fn new(pool: SqlitePool, api: Arc<dyn TelegramApi>, recipients: Vec<i64>, enabled: bool, dedup: Duration) -> Self {
        Self { pool, api, recipients, enabled, dedup }
    }

    /// Send `text` unless the same key was sent within the dedup window. The key is recorded before sending, so a
    /// crash between the two loses one alert rather than repeating it. Each alert goes to every recipient.
    pub(crate) async fn alert(&self, key: &str, text: &str) -> bool {
        if !self.enabled || self.recipients.is_empty() {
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
        let message = format!("Matchwise alert: {text}");
        let mut delivered = false;
        for chat in &self.recipients {
            if *chat == 0 {
                continue;
            }
            match self.api.send_message(*chat, &message, None).await {
                Ok(_) => delivered = true,
                Err(error) => log::warn!("could not deliver an operator alert: {error}"),
            }
        }
        if delivered {
            metrics::inc_alert(key);
        }
        delivered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::api::{BotInfo, FileInfo, TgError};
    use crate::telegram::types::{Keyboard, Update};
    use async_trait::async_trait;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<i64>>,
    }

    #[async_trait]
    impl TelegramApi for Recorder {
        async fn get_me(&self) -> Result<BotInfo, TgError> {
            Ok(BotInfo { id: 1, username: "bot".into() })
        }
        async fn get_updates(&self, _offset: i64, _timeout: u32) -> Result<Vec<Update>, TgError> {
            Ok(vec![])
        }
        async fn send_message(&self, chat_id: i64, _html: &str, _keyboard: Option<&Keyboard>) -> Result<i64, TgError> {
            self.sent.lock().unwrap().push(chat_id);
            Ok(1)
        }
        async fn answer_callback(&self, _id: &str, _text: Option<&str>) -> Result<(), TgError> {
            Ok(())
        }
        async fn edit_markup(&self, _chat: i64, _message: i64, _keyboard: Option<&Keyboard>) -> Result<(), TgError> {
            Ok(())
        }
        async fn set_commands(&self) -> Result<(), TgError> {
            Ok(())
        }
        async fn get_file(&self, _file_id: &str) -> Result<FileInfo, TgError> {
            Err(TgError::BadRequest("none".into()))
        }
        async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
            Err(TgError::BadRequest("none".into()))
        }
    }

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn an_alert_reaches_every_recipient_once_per_key() {
        let pool = test_pool().await;
        let api = Arc::new(Recorder::default());
        let alerter = Alerter::new(pool.clone(), api.clone(), vec![7, 9], true, Duration::from_secs(3600));
        assert!(alerter.alert("key", "first").await);
        assert!(!alerter.alert("key", "again").await, "the same key is deduplicated");
        assert_eq!(*api.sent.lock().unwrap(), vec![7, 9]);
    }

    #[tokio::test]
    async fn a_disabled_alerter_sends_nothing() {
        let pool = test_pool().await;
        let api = Arc::new(Recorder::default());
        let alerter = Alerter::new(pool.clone(), api.clone(), vec![7], false, Duration::from_secs(3600));
        assert!(!alerter.alert("key", "first").await);
        assert!(api.sent.lock().unwrap().is_empty());
    }
}
