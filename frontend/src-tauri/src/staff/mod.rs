//! The staff-facing bot: a second Telegram bot that runs next to the candidate bot for the people running the
//! operation. It has its own allowlist and roles, a persistent home menu, and owner-only `/ops`. It never shows
//! stored profile values, names, scores or identifiers.

pub mod access;
pub(crate) mod advanced;
pub(crate) mod agent;
pub(crate) mod batch;
mod callback;
pub(crate) mod editor;
pub mod ephemeral;
pub mod engine;
pub(crate) mod export;
pub(crate) mod find_matches;
pub(crate) mod inbox;
pub mod jobs;
pub(crate) mod matches;
pub mod menu;
pub mod ops;
pub mod oversight;
pub(crate) mod questionnaires;
pub mod render;
pub(crate) mod settings;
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

/// Builds the intake worker dependencies from a configuration. The daemon installs one after the alerter exists;
/// a bot save or reload then restarts the worker with the new `[intake]` values without a service restart.
pub type IntakeDepsBuilder = Arc<dyn Fn(&RuntimeConfig) -> Arc<crate::intake::worker::WorkerDeps> + Send + Sync>;

/// How often one non-allowlisted private chat may be refused. Resets on restart (an in-memory map).
pub const REFUSAL_WINDOW: Duration = Duration::from_secs(3600);

/// What a reload needs to re-read the configuration and report what only a restart can change.
pub struct ReloadContext {
    pub config: Arc<Mutex<RuntimeConfig>>,
    pub config_path: Option<PathBuf>,
    /// The admin-API token, so a reload notices when it changed.
    pub token: Option<Arc<String>>,
    pub env: BTreeMap<String, String>,
    /// The running intake worker, so a change to `[intake]` stops and starts it in place.
    pub intake: Arc<crate::intake::worker::IntakeRuntime>,
    /// Installed by the daemon once the alerter exists.
    pub deps: Mutex<Option<IntakeDepsBuilder>>,
}

impl ReloadContext {
    pub fn new(
        config: Arc<Mutex<RuntimeConfig>>,
        config_path: Option<PathBuf>,
        token: Option<Arc<String>>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            config,
            config_path,
            token,
            env,
            intake: Arc::new(crate::intake::worker::IntakeRuntime::default()),
            deps: Mutex::new(None),
        }
    }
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

    /// Install the intake dependency builder (called by the daemon after the alerter exists).
    pub fn set_intake_deps(&self, builder: IntakeDepsBuilder) {
        if let Some(reload) = &self.reload {
            if let Ok(mut slot) = reload.deps.lock() {
                *slot = Some(builder);
            }
        }
    }

    /// Stop and (when enabled) start the intake worker with `config`. A no-op without a daemon builder.
    pub async fn restart_intake(&self, config: &RuntimeConfig) {
        let Some(reload) = &self.reload else { return };
        let builder = reload.deps.lock().ok().and_then(|slot| slot.clone());
        reload.intake.stop().await;
        if config.intake.enabled {
            if let Some(builder) = builder {
                reload.intake.start(builder(config)).await;
            }
        }
    }

    /// The channels intake may read. Read live from the shared configuration so a reload takes effect.
    pub fn intake_channels(&self) -> Vec<i64> {
        self.reload
            .as_ref()
            .and_then(|ctx| ctx.config.lock().ok().map(|config| config.intake.channels.clone()))
            .unwrap_or_default()
    }

    /// Whether autonomous intake is switched on. Read live so a reload takes effect; a staff bot without a reload
    /// handle (the tests) is treated as off.
    pub fn intake_enabled(&self) -> bool {
        self.reload
            .as_ref()
            .and_then(|ctx| ctx.config.lock().ok().map(|config| config.intake.enabled))
            .unwrap_or(false)
    }

    /// How long a channel/export bundle may collect. Read live from the shared configuration.
    pub fn intake_bundle_window_secs(&self) -> i64 {
        self.reload
            .as_ref()
            .and_then(|ctx| ctx.config.lock().ok().map(|config| config.intake.bundle_window_secs))
            .unwrap_or(120)
    }

    /// How long a forwarded bundle waits for quiet. Read live from the shared configuration.
    pub fn intake_quiet_secs(&self) -> i64 {
        self.reload
            .as_ref()
            .and_then(|ctx| ctx.config.lock().ok().map(|config| config.intake.quiet_secs))
            .unwrap_or(20)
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
