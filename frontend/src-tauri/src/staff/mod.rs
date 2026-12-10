//! The staff-facing bot: a second Telegram bot that runs next to the candidate bot for the people running the
//! operation. It has its own allowlist and roles, a persistent home menu, and owner-only `/ops`. It never shows
//! stored profile values, names, scores or identifiers.

pub mod access;
pub mod engine;
pub mod menu;
pub mod ops;
pub mod render;
pub mod state;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::runtime::config::RuntimeConfig;
use crate::telegram::api::TelegramApi;

pub use access::{can, Area, Member, Role, StaffDirectory};

/// How often one non-allowlisted private chat may be refused. Resets on restart (an in-memory map).
pub const REFUSAL_WINDOW: Duration = Duration::from_secs(3600);

/// What a reload needs to re-read the configuration and report what only a restart can change.
#[derive(Clone)]
pub struct ReloadContext {
    pub config: Arc<Mutex<RuntimeConfig>>,
    pub config_path: Option<PathBuf>,
    /// The admin-API token, so a reload notices when it changed.
    pub token: Option<Arc<String>>,
    pub env: BTreeMap<String, String>,
}

/// The staff bot's shared state: the allowlist, the refusal rate-limit, its API and the reload handle.
pub struct StaffRuntime {
    directory: RwLock<StaffDirectory>,
    refusals: Mutex<HashMap<i64, Instant>>,
    api: Arc<dyn TelegramApi>,
    reload: Option<ReloadContext>,
}

impl StaffRuntime {
    pub fn new(api: Arc<dyn TelegramApi>, members: Vec<Member>, reload: Option<ReloadContext>) -> Self {
        Self {
            directory: RwLock::new(StaffDirectory::new(members)),
            refusals: Mutex::new(HashMap::new()),
            api,
            reload,
        }
    }

    pub fn role_of(&self, chat_id: i64) -> Option<Role> {
        self.directory.read().ok().and_then(|d| d.role_of(chat_id))
    }

    pub fn owners(&self) -> Vec<i64> {
        self.directory.read().map(|d| d.owners()).unwrap_or_default()
    }

    pub fn has_owner(&self) -> bool {
        self.directory.read().map(|d| d.has_owner()).unwrap_or(false)
    }

    pub fn members(&self) -> Vec<Member> {
        self.directory.read().map(|d| d.members().cloned().collect()).unwrap_or_default()
    }

    /// Swap the member list in place (used by reload).
    pub fn replace_members(&self, members: Vec<Member>) {
        if let Ok(mut dir) = self.directory.write() {
            *dir = StaffDirectory::new(members);
        }
    }

    pub fn api(&self) -> Arc<dyn TelegramApi> {
        self.api.clone()
    }

    pub fn reload(&self) -> Option<&ReloadContext> {
        self.reload.as_ref()
    }

    /// Whether a not-allowlisted private chat should receive the one refusal. Records the time when it answers yes.
    pub fn should_refuse(&self, chat_id: i64) -> bool {
        let Ok(mut map) = self.refusals.lock() else { return false };
        let now = Instant::now();
        match map.get(&chat_id) {
            Some(at) if now.duration_since(*at) < REFUSAL_WINDOW => false,
            _ => {
                map.insert(chat_id, now);
                true
            }
        }
    }
}
