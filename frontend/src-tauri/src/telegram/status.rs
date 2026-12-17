//! One status message per job, edited in place and paced.
//!
//! Callers describe the text they want a message to show; the pump decides when to send it. It coalesces bursts,
//! edits a given message at most once every three seconds, sends at most one new message per second per chat and
//! keeps the whole bot under 25 calls per second. A 429 never blocks a caller: the latest text is kept and retried
//! after the delay Telegram asked for. A final state is always delivered, even when it arrives inside the edit
//! interval.
//!
//! The pump holds nothing but the text a caller already rendered: no profile data, no identifiers beyond the
//! message it edits and the queue row or batch prefix it belongs to.

use super::api::{TelegramApi, TgError};
use super::repo::Bot;
use super::types::Keyboard;
use crate::runtime::metrics;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// A given message is edited at most this often while work is in progress.
pub const MIN_EDIT_INTERVAL: Duration = Duration::from_secs(3);
/// At most one new message is sent per chat in this window.
pub const MIN_SEND_INTERVAL_PER_CHAT: Duration = Duration::from_secs(1);
/// The whole bot stays under Telegram's roughly 30 calls per second.
pub const MAX_CALLS_PER_SEC: usize = 25;
/// How often the background runner wakes even without a nudge, so a coalesced edit is eventually sent.
const TICK: Duration = Duration::from_millis(250);
/// After an unexpected error the same text is retried after this delay rather than spinning.
const RETRY_AFTER_ERROR: Duration = Duration::from_secs(5);

/// What a status message belongs to. It decides where a newly sent message id is stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StatusKey {
    /// An intake receipt, keyed by its queue row.
    Receipt(i64),
    /// The one summary message of a document batch, keyed by its source-key prefix.
    Batch(String),
    /// The one status message of a durable staff job, keyed by its row.
    Job(i64),
    /// A status message with no durable owner.
    Chat(i64),
}

#[derive(Debug, Clone)]
struct Pending {
    text: String,
    keyboard: Option<Keyboard>,
    /// A final state is never dropped by the edit interval; it is only held back by the rate limits.
    final_: bool,
    revision: Option<i64>,
}

struct Entry {
    chat_id: i64,
    message_id: Option<i64>,
    /// The last text Telegram accepted for this message.
    last_text: Option<String>,
    last_keyboard: Option<Keyboard>,
    permanent_errors: u8,
    gone: bool,
    abandoned: Option<Pending>,
    last_edit_at: Option<Instant>,
    pending: Option<Pending>,
    /// Set after a 429 (or an unexpected error) so the same text is not retried immediately.
    not_before: Option<Instant>,
}

#[derive(Default)]
struct PumpState {
    entries: HashMap<StatusKey, Entry>,
    last_send_at: HashMap<i64, Instant>,
    /// Timestamps of every send or edit in the last second, for the bot-wide budget.
    call_times: Vec<Instant>,
}

struct Inner {
    bot: Bot,
    pool: SqlitePool,
    api: Arc<dyn TelegramApi>,
    state: Mutex<PumpState>,
    notify: tokio::sync::Notify,
    /// Serialises `process_at` so the background runner and a test cannot send the same edit twice.
    gate: tokio::sync::Mutex<()>,
}

/// A cloneable handle to one bot's status pump.
#[derive(Clone)]
pub struct StatusPump {
    inner: Arc<Inner>,
}

impl StatusPump {
    pub(super) fn reset_chat(&self, chat_id: i64) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.entries.remove(&StatusKey::Chat(chat_id));
        }
    }

    pub(super) fn replace_chat(&self, chat_id: i64, message_id: i64, text: String) {
        self.reset_chat(chat_id);
        self.seed(StatusKey::Chat(chat_id), chat_id, message_id, text);
    }
    /// Build a pump without starting its background runner. Tests drive it with [`StatusPump::process_at`].
    pub fn manual(pool: SqlitePool, api: Arc<dyn TelegramApi>, bot: Bot) -> StatusPump {
        StatusPump {
            inner: Arc::new(Inner {
                bot,
                pool,
                api,
                state: Mutex::new(PumpState::default()),
                notify: tokio::sync::Notify::new(),
                gate: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// Build a pump and spawn the task that drains it until `cancel` fires.
    pub fn spawn(pool: SqlitePool, api: Arc<dyn TelegramApi>, bot: Bot, cancel: CancellationToken) -> StatusPump {
        let pump = Self::manual(pool, api, bot);
        let runner = pump.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = runner.inner.notify.notified() => {}
                    _ = tokio::time::sleep(TICK) => {}
                }
                runner.process_at(Instant::now()).await;
            }
        });
        pump
    }

    /// Ask for a message to show `text`. `message_id` is only a hint used the first time a key is seen; after that
    /// the pump remembers the id it sent or was told about.
    pub fn set(
        &self,
        key: StatusKey,
        chat_id: i64,
        message_id: Option<i64>,
        text: String,
        keyboard: Option<Keyboard>,
        final_: bool,
    ) {
        self.set_revision(key, chat_id, message_id, text, keyboard, final_, None);
    }

    pub(crate) fn set_revision(
        &self, key: StatusKey, chat_id: i64, message_id: Option<i64>, text: String,
        keyboard: Option<Keyboard>, final_: bool, revision: Option<i64>,
    ) {
        let mut state = match self.inner.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let entry = state.entries.entry(key).or_insert_with(|| Entry {
            chat_id,
            message_id,
            last_text: None,
            last_keyboard: None,
            permanent_errors: 0,
            gone: false,
            abandoned: None,
            last_edit_at: None,
            pending: None,
            not_before: None,
        });
        if entry.message_id.is_none() && !entry.gone {
            entry.message_id = message_id;
        }
        // Identical to what is already queued: nothing to do.
        if entry.pending.as_ref().is_some_and(|p| p.text == text && p.keyboard == keyboard && p.final_ == final_ && p.revision == revision) {
            return;
        }
        if entry.abandoned.as_ref().is_some_and(|p| p.text == text && p.keyboard == keyboard && p.final_ == final_) {
            return;
        }
        if entry.pending.as_ref().and_then(|pending| pending.revision).zip(revision)
            .is_some_and(|(pending, incoming)| pending > incoming) {
            return;
        }
        entry.abandoned = None;
        entry.pending = Some(Pending { text, keyboard, final_, revision });
        drop(state);
        self.inner.notify.notify_one();
    }

    /// Adopt a message the caller already sent for `key`, so later edits reuse it instead of sending a second one.
    /// A key the pump already knows is left untouched, so a newer stage is never overwritten by an older line.
    pub fn seed(&self, key: StatusKey, chat_id: i64, message_id: i64, text: String) {
        let Ok(mut state) = self.inner.state.lock() else { return };
        if state.entries.contains_key(&key) {
            return;
        }
        state.entries.insert(
            key,
            Entry {
                chat_id,
                message_id: Some(message_id),
                last_text: Some(text),
                last_keyboard: None,
                permanent_errors: 0,
                gone: false,
                abandoned: None,
                last_edit_at: Some(Instant::now()),
                pending: None,
                not_before: None,
            },
        );
    }

    /// Process everything that is due at `now`. Returns how many Telegram calls were attempted.
    pub async fn process_at(&self, now: Instant) -> usize {
        let _gate = self.inner.gate.lock().await;
        let work = {
            let mut state = match self.inner.state.lock() {
                Ok(state) => state,
                Err(_) => return 0,
            };
            state.call_times.retain(|at| now.saturating_duration_since(*at) < Duration::from_secs(1));
            if state.call_times.len() >= MAX_CALLS_PER_SEC {
                return 0;
            }
            let PumpState { entries, last_send_at, .. } = &mut *state;
            let mut out: Vec<(StatusKey, i64, Option<i64>, bool, Pending)> = Vec::new();
            for (key, entry) in entries.iter_mut() {
                let Some(pending) = entry.pending.clone() else { continue };
                if entry.not_before.is_some_and(|at| at > now) {
                    continue;
                }
                if entry.message_id.is_some() && entry.last_text.as_deref() == Some(pending.text.as_str()) && entry.last_keyboard == pending.keyboard && (!pending.final_ || matches!(key, StatusKey::Chat(_))) {
                    entry.pending = None;
                    metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "unchanged");
                    continue;
                }
                match entry.message_id {
                    Some(id) => {
                        if !pending.final_ && entry.last_edit_at.is_some_and(|at| now.saturating_duration_since(at) < MIN_EDIT_INTERVAL) {
                            metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "coalesced");
                            continue;
                        }
                        out.push((key.clone(), entry.chat_id, Some(id), false, pending));
                    }
                    None => {
                        if last_send_at
                            .get(&entry.chat_id)
                            .is_some_and(|at| now.saturating_duration_since(*at) < MIN_SEND_INTERVAL_PER_CHAT)
                        {
                            metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "coalesced");
                            continue;
                        }
                        out.push((key.clone(), entry.chat_id, None, entry.gone, pending));
                    }
                }
            }
            out
        };
        let mut attempted = 0;
        for (key, chat_id, message_id, gone, pending) in work {
            // Re-check the bot-wide budget before each call, in case the previous one filled it.
            {
                let mut state = match self.inner.state.lock() {
                    Ok(state) => state,
                    Err(_) => return attempted,
                };
                state.call_times.retain(|at| now.saturating_duration_since(*at) < Duration::from_secs(1));
                if state.call_times.len() >= MAX_CALLS_PER_SEC {
                    break;
                }
                if message_id.is_none() && state.last_send_at.get(&chat_id).is_some_and(|at|
                    now.saturating_duration_since(*at) < MIN_SEND_INTERVAL_PER_CHAT) {
                    continue;
                }
                state.call_times.push(now);
            }
            let revision = if pending.final_ { pending.revision.or(self.revision(&key).await) } else { None };
            attempted += 1;
            let html = super::render::fit_html(&pending.text, super::render::MAX_MESSAGE_CHARS);
            let result = match message_id {
                Some(id) => self
                    .inner
                    .api
                    .edit_message_text(chat_id, id, &html, pending.keyboard.as_ref())
                    .await
                    .map(|_| None),
                None => {
                    let reply_to = if let (true, StatusKey::Receipt(id)) = (gone, &key) {
                        crate::intake::repo::get(&self.inner.pool, *id).await.ok().flatten()
                            .and_then(|row| {
                                if let Some(id) = row.source_message_id { return Some(id); }
                                let source = row.source_key.strip_prefix("fw:")?;
                                let (chat, msg) = source.split_once(':')?;
                                (chat.parse::<i64>().ok()? == chat_id).then_some(msg.parse::<i64>().ok()?)
                            })
                    } else { None };
                    match reply_to {
                        Some(id) => self.inner.api.send_reply(chat_id, &html, pending.keyboard.as_ref(), id).await,
                        None => self.inner.api.send_message(chat_id, &html, pending.keyboard.as_ref()).await,
                    }.map(Some)
                }
            };
            let result = match result {
                Err(TgError::BadRequest(message)) if self.inner.bot == Bot::Staff && message_id.is_some()
                    && message.to_ascii_lowercase().contains("message is not modified") => Ok(None),
                result => result,
            };
            self.finish(key, chat_id, message_id, pending, result, now, revision).await;
        }
        attempted
    }

    async fn finish(
        &self,
        key: StatusKey,
        chat_id: i64,
        message_id: Option<i64>,
        pending: Pending,
        result: Result<Option<i64>, TgError>,
        now: Instant,
        revision: Option<i64>,
    ) {
        match result {
            Ok(sent_id) => {
                let mut new_message_id = None;
                let mut delivered = false;
                if let Ok(mut state) = self.inner.state.lock() {
                    let PumpState { entries, last_send_at, .. } = &mut *state;
                    if let Some(entry) = entries.get_mut(&key) {
                        entry.last_keyboard = pending.keyboard.clone();
                        entry.permanent_errors = 0;
                        entry.not_before = None;
                        entry.gone = false;
                        entry.last_text = Some(pending.text.clone());
                        // A fresh message counts as an edit for pacing, so an immediate follow-up edit is coalesced.
                        entry.last_edit_at = Some(now);
                        if let Some(id) = sent_id {
                            entry.message_id = Some(id);
                            last_send_at.insert(chat_id, now);
                            new_message_id = Some(id);
                        }
                        // Only drop the pending text if no newer one arrived while the call was in flight.
                        if entry.pending.as_ref().is_some_and(|p| p.text == pending.text && p.keyboard == pending.keyboard && p.final_ == pending.final_ && p.revision == pending.revision) {
                            entry.pending = None;
                            delivered = true;
                        }
                    }
                }
                metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "sent");
                if let Some(id) = new_message_id {
                    self.persist(&key, id).await;
                }
                if delivered && pending.final_ {
                    if let Some(revision) = revision { self.clear_dirty(&key, revision).await; }
                }
            }
            Err(TgError::RateLimited { retry_after_secs }) => {
                if let Ok(mut state) = self.inner.state.lock() {
                    if let Some(entry) = state.entries.get_mut(&key) {
                        entry.not_before = Some(now + Duration::from_secs(retry_after_secs));
                    }
                }
                metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "rate_limited");
            }
            Err(TgError::BadRequest(message)) if message_id.is_some() && message_is_gone(&message) => {
                // The message was deleted or can no longer be edited: send a fresh one next time and remember it.
                if let Ok(mut state) = self.inner.state.lock() {
                    if let Some(entry) = state.entries.get_mut(&key) {
                        entry.gone = true;
                        entry.message_id = None;
                        entry.last_text = None;
                    }
                }
                metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "coalesced");
            }
            Err(error) => {
                log::debug!("a status message could not be delivered: {error}");
                if let Ok(mut state) = self.inner.state.lock() {
                    if let Some(entry) = state.entries.get_mut(&key) {
                        if self.inner.bot == Bot::Staff && matches!(error, TgError::BadRequest(_) | TgError::Forbidden) {
                            entry.permanent_errors += 1;
                            if entry.permanent_errors >= 5 {
                                log::warn!("giving up delivering status {key:?}: {error}");
                                metrics::inc_telegram_status_edit(self.inner.bot.as_str(), "gave_up");
                                entry.abandoned = entry.pending.take();
                                entry.permanent_errors = 0;
                            }
                        }
                        entry.not_before = Some(now + RETRY_AFTER_ERROR);
                    }
                }
            }
        }
    }

    async fn revision(&self, key: &StatusKey) -> Option<i64> {
        if let StatusKey::Batch(prefix) = key {
            return sqlx::query_scalar("SELECT COALESCE(SUM(receipt_revision),0) FROM mm_intake_queue WHERE org_id=? AND substr(source_key,1,length(?))=?")
                .bind(crate::mm::repository::ORG).bind(prefix).bind(prefix).fetch_one(&self.inner.pool).await.ok();
        }
        let (sql, id) = match key {
            StatusKey::Receipt(id) => ("SELECT receipt_revision FROM mm_intake_queue WHERE id=? AND status IN ('done','failed','duplicate','orphan','cancelled')", id),
            StatusKey::Job(id) => ("SELECT message_revision FROM mm_staff_jobs WHERE id=? AND status NOT IN ('queued','running')", id),
            _ => return None,
        };
        sqlx::query_scalar(sql).bind(id).fetch_optional(&self.inner.pool).await.ok().flatten()
    }

    async fn clear_dirty(&self, key: &StatusKey, revision: i64) {
        let (sql, id) = match key {
            StatusKey::Receipt(id) => ("UPDATE mm_intake_queue SET receipt_dirty=0 WHERE id=? AND receipt_revision=? AND status IN ('done','failed','duplicate','orphan','cancelled')", id),
            StatusKey::Job(id) => ("UPDATE mm_staff_jobs SET message_dirty=0 WHERE id=? AND message_revision=? AND status NOT IN ('queued','running')", id),
            _ => return,
        };
        if let Err(error) = sqlx::query(sql).bind(id).bind(revision).execute(&self.inner.pool).await {
            log::warn!("could not record delivery of status {key:?}: {error}");
        }
    }

    async fn persist(&self, key: &StatusKey, message_id: i64) {
        match key {
            StatusKey::Receipt(id) => {
                if let Err(error) = crate::intake::repo::set_receipt(&self.inner.pool, *id, message_id).await {
                    log::debug!("could not store a receipt message id: {error}");
                }
            }
            StatusKey::Batch(prefix) => {
                if let Err(error) = crate::intake::repo::set_receipt_for_prefix(&self.inner.pool, prefix, message_id).await {
                    log::debug!("could not store a batch summary message id: {error}");
                }
            }
            StatusKey::Job(id) => {
                if let Err(error) = crate::staff::jobs::set_message_id(&self.inner.pool, *id, message_id).await {
                    log::debug!("could not store a job status message id: {error}");
                }
            }
            StatusKey::Chat(chat_id) if self.inner.bot == Bot::Candidate => {
                let _ = sqlx::query("UPDATE mm_candidate_jobs SET message_id=? WHERE id=(
                    SELECT id FROM mm_candidate_jobs WHERE chat_id=? ORDER BY id DESC LIMIT 1)")
                    .bind(message_id).bind(chat_id).execute(&self.inner.pool).await;
            }
            StatusKey::Chat(_) => {}
        }
    }

    /// The message id the pump currently knows for a key, if any. Used by tests.
    #[cfg(test)]
    pub fn message_id(&self, key: &StatusKey) -> Option<i64> {
        self.inner.state.lock().ok().and_then(|state| state.entries.get(key).and_then(|entry| entry.message_id))
    }
}

/// Whether a Telegram `BadRequest` means the message to edit is gone, so a new one should be sent.
fn message_is_gone(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("message to edit not found")
        || message.contains("message can't be edited")
        || message.contains("message_id_invalid")
        || message.contains("message not found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::api::{BotInfo, FileInfo};
    use crate::telegram::types::Update;
    use async_trait::async_trait;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicI64, Ordering};

    #[derive(Default)]
    struct FakeApi {
        edits: Mutex<Vec<(i64, i64, String)>>,
        sends: Mutex<Vec<(i64, String)>>,
        replies: Mutex<Vec<(i64, i64)>>,
        edit_script: Mutex<VecDeque<Result<(), TgError>>>,
        next_id: AtomicI64,
    }

    impl FakeApi {
        fn new() -> Self {
            Self { next_id: AtomicI64::new(100), ..Default::default() }
        }
        fn edits(&self) -> Vec<(i64, i64, String)> {
            self.edits.lock().unwrap().clone()
        }
        fn sends(&self) -> Vec<(i64, String)> {
            self.sends.lock().unwrap().clone()
        }
        fn script_edit(&self, outcome: Result<(), TgError>) {
            self.edit_script.lock().unwrap().push_back(outcome);
        }
    }

    #[async_trait]
    impl TelegramApi for FakeApi {
        async fn get_me(&self) -> Result<BotInfo, TgError> {
            Ok(BotInfo { id: 1, username: "test_bot".into() })
        }
        async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
            Ok(vec![])
        }
        async fn send_message(&self, chat_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
            self.sends.lock().unwrap().push((chat_id, html.to_string()));
            Ok(self.next_id.fetch_add(1, Ordering::SeqCst))
        }
        async fn send_reply(&self, chat_id: i64, html: &str, keyboard: Option<&Keyboard>, reply_to: i64) -> Result<i64, TgError> {
            self.replies.lock().unwrap().push((chat_id, reply_to));
            self.send_message(chat_id, html, keyboard).await
        }
        async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> {
            Ok(())
        }
        async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
            Ok(())
        }
        async fn set_commands(&self) -> Result<(), TgError> {
            Ok(())
        }
        async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<(), TgError> {
            if let Some(outcome) = self.edit_script.lock().unwrap().pop_front() {
                outcome?;
            }
            self.edits.lock().unwrap().push((chat_id, message_id, html.to_string()));
            Ok(())
        }
        async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> {
            Err(TgError::BadRequest("none".into()))
        }
        async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> {
            Err(TgError::BadRequest("none".into()))
        }
    }

    async fn pool() -> SqlitePool {
        SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap()
    }

    #[tokio::test]
    async fn unchanged_edit_succeeds_and_permanent_errors_stop_after_five() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        api.script_edit(Err(TgError::BadRequest("message is not modified".into())));
        pump.set(StatusKey::Chat(1), 1, Some(55), "same".into(), None, true);
        assert_eq!(pump.process_at(now).await, 1);
        assert_eq!(pump.process_at(now + Duration::from_secs(6)).await, 0);
        for _ in 0..5 {
            api.script_edit(Err(TgError::BadRequest("can't parse entities".into())));
        }
        pump.set(StatusKey::Chat(1), 1, Some(55), "invalid".into(), None, true);
        for attempt in 1..=5 {
            assert_eq!(pump.process_at(now + Duration::from_secs(6 * attempt)).await, 1);
        }
        assert_eq!(pump.process_at(now + Duration::from_secs(36)).await, 0);
        assert!(api.sends().is_empty());
    }

    #[tokio::test]
    async fn a_gone_receipt_replies_to_the_forward_and_edits_its_replacement() {
        let pool = pool().await;
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let id = crate::intake::repo::insert_collecting(
            &pool, crate::intake::segment::SourceKind::Forward, "fw:1:44", 1, "intro", &[], 0
        ).await.unwrap();
        crate::intake::repo::set_receipt(&pool, id, 55).await.unwrap();
        let api = Arc::new(FakeApi::new());
        api.script_edit(Err(TgError::BadRequest("message to edit not found".into())));
        let pump = StatusPump::manual(pool.clone(), api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Receipt(id), 1, Some(55), "queued".into(), None, false);
        pump.process_at(now).await;
        pump.process_at(now + Duration::from_secs(1)).await;
        assert_eq!(*api.replies.lock().unwrap(), vec![(1, 44)]);
        let row = crate::intake::repo::get(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.receipt_message_id, Some(100));
        pump.set(StatusKey::Receipt(id), 1, row.receipt_message_id, "working".into(), None, false);
        pump.process_at(now + Duration::from_secs(10)).await;
        assert_eq!(api.edits(), vec![(1, 100, "working".into())]);
    }

    #[tokio::test]
    async fn unchanged_text_is_skipped() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Chat(1), 1, None, "hello".into(), None, false);
        assert_eq!(pump.process_at(now).await, 1);
        assert_eq!(api.sends().len(), 1);

        pump.set(StatusKey::Chat(1), 1, None, "hello".into(), None, false);
        assert_eq!(pump.process_at(now + Duration::from_secs(10)).await, 0, "the same text is not sent again");
        assert_eq!(api.sends().len(), 1);
        assert!(api.edits().is_empty());
    }

    #[tokio::test]
    async fn bursts_collapse_but_the_final_state_is_delivered() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Chat(1), 1, None, "a".into(), None, false);
        assert_eq!(pump.process_at(now).await, 1);

        pump.set(StatusKey::Chat(1), 1, None, "b".into(), None, false);
        assert_eq!(pump.process_at(now + Duration::from_secs(1)).await, 0, "an edit inside the interval is coalesced");

        pump.set(StatusKey::Chat(1), 1, None, "done".into(), None, true);
        assert_eq!(pump.process_at(now + Duration::from_secs(1)).await, 1, "a final state is always delivered");
        assert_eq!(api.edits().last().unwrap().2, "done");
    }

    #[tokio::test]
    async fn a_429_keeps_the_latest_text_and_waits_without_blocking() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Chat(1), 1, Some(55), "one".into(), None, false);
        api.script_edit(Err(TgError::RateLimited { retry_after_secs: 5 }));
        assert_eq!(pump.process_at(now).await, 1);

        pump.set(StatusKey::Chat(1), 1, Some(55), "two".into(), None, false);
        assert_eq!(pump.process_at(now + Duration::from_secs(1)).await, 0, "nothing is sent while waiting");

        assert_eq!(pump.process_at(now + Duration::from_secs(6)).await, 1);
        assert_eq!(api.edits().last().unwrap().2, "two", "the latest text wins after the delay");
    }

    #[tokio::test]
    async fn a_deleted_message_is_replaced_and_its_new_id_stored() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Chat(1), 1, Some(55), "hello".into(), None, false);
        api.script_edit(Err(TgError::BadRequest("message to edit not found".into())));
        assert_eq!(pump.process_at(now).await, 1);
        assert_eq!(pump.message_id(&StatusKey::Chat(1)), None, "the gone id is forgotten");

        assert_eq!(pump.process_at(now + Duration::from_secs(1)).await, 1);
        assert!(pump.message_id(&StatusKey::Chat(1)).is_some(), "a fresh message id is remembered");
        assert_eq!(api.sends().len(), 1);
    }

    #[tokio::test]
    async fn two_receipts_in_one_chat_keep_their_own_message_ids() {
        let api = Arc::new(FakeApi::new());
        let pump = StatusPump::manual(pool().await, api.clone(), Bot::Staff);
        let now = Instant::now();
        pump.set(StatusKey::Receipt(1), 1, Some(41), "first".into(), None, false);
        pump.set(StatusKey::Receipt(2), 1, Some(42), "second".into(), None, false);
        assert_eq!(pump.process_at(now).await, 2);
        let mut edits = api.edits();
        edits.sort();
        assert_eq!(edits, vec![(1, 41, "first".into()), (1, 42, "second".into())]);
        assert!(api.sends().is_empty());
    }

}
