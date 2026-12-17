//! The configuration a headless Matchwise reads at boot.
//!
//! Precedence is CLI flag, then the environment, then the file, then the built-in defaults. Phase 0 only needs to
//! parse and validate it (`matchwise doctor`); the daemon applies the resolved values in Phase 1.
//!
//! Every value has a default that matches `docs/matchmaking/M13_STATUS.md`, so a fresh host can be checked before
//! its operator writes a file. Unknown keys are rejected: a typo in `data_dir` must not silently start a second,
//! empty database somewhere else.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use matchmaking_core::autonomy::Level;
use serde::Deserialize;

/// Where the daemon looks for its configuration when nothing else says otherwise.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/matchwise/matchwise.toml";

const CONFIG_ENV: &str = "MATCHWISE_CONFIG";
const DB_KEY_ENV: &str = "MATCHWISE_DB_KEY";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub data_dir: PathBuf,
    pub admin_addr: String,
    pub admin_token_file: PathBuf,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/var/lib/matchwise"),
            admin_addr: "127.0.0.1:8787".into(),
            admin_token_file: PathBuf::from("/etc/matchwise/admin.token"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ai {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    /// The consent text version the operator accepted during provisioning.
    pub consent_version: i64,
    /// Estimated price of one million input characters (roughly tokens × 4) in USD. 0 reports spend as 0.
    pub input_usd_per_million: f64,
    /// Estimated price of one million output characters in USD.
    pub output_usd_per_million: f64,
}

impl Default for Ai {
    fn default() -> Self {
        Self {
            provider: "openai_compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4.1-mini".into(),
            api_key_env: "MATCHWISE_AI_API_KEY".into(),
            consent_version: crate::ai::settings::CLOUD_CONSENT_VERSION,
            input_usd_per_million: 0.0,
            output_usd_per_million: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Telegram {
    pub token_env: String,
    pub token_file: PathBuf,
    pub admin_chat_id: i64,
    pub open_registration: bool,
    pub max_registrations_per_day: u32,
    /// Whether operational alerts go to the admin chat. The daemon refuses to start without a chat when on.
    pub alerts: bool,
    /// Overridable so a test or a self-hosted Bot API server can be pointed at.
    pub api_base: String,
}

impl Default for Telegram {
    fn default() -> Self {
        Self {
            token_env: "MATCHWISE_TELEGRAM_TOKEN".into(),
            token_file: PathBuf::new(),
            admin_chat_id: 0,
            open_registration: true,
            max_registrations_per_day: 50,
            alerts: true,
            api_base: "https://api.telegram.org".into(),
        }
    }
}

/// One configured staff member. The name is for the operator's own reading only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaffMember {
    pub chat_id: i64,
    pub role: String,
    #[serde(default)]
    pub name: Option<String>,
}

/// The optional second bot for the people running the operation. Enabled only when a staff token resolves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Staff {
    pub token_env: String,
    pub token_file: PathBuf,
    pub api_base: String,
    /// Whether operational alerts go to the owners through the staff bot.
    pub alerts: bool,
    pub members: Vec<StaffMember>,
}

impl Default for Staff {
    fn default() -> Self {
        Self {
            token_env: "MATCHWISE_STAFF_TOKEN".into(),
            token_file: PathBuf::new(),
            api_base: "https://api.telegram.org".into(),
            alerts: true,
            members: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Autonomy {
    pub level: String,
    pub model_calls_per_hour: u32,
    pub model_calls_per_day: u32,
    pub steps_per_run: u32,
    pub profile_cooldown_minutes: u32,
    pub profile_runs_per_day: u32,
    pub open_introductions_per_profile: u32,
    pub messages_per_candidate_per_day: u32,
    pub follow_up_after_days: u32,
    pub close_after_days: u32,
    /// Rolling 24h spend cap in USD. 0 turns the spend trigger off; the metric is still reported.
    pub daily_spend_cap_usd: f64,
}

impl Default for Autonomy {
    fn default() -> Self {
        Self {
            level: "l4".into(),
            model_calls_per_hour: 120,
            model_calls_per_day: 1200,
            steps_per_run: 20,
            profile_cooldown_minutes: 15,
            profile_runs_per_day: 12,
            open_introductions_per_profile: 1,
            messages_per_candidate_per_day: 3,
            follow_up_after_days: 3,
            close_after_days: 21,
            daily_spend_cap_usd: 0.0,
        }
    }
}

/// Autonomous intake: the live sources and the worker's own budget. Disabled unless `enabled` is set.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Intake {
    pub enabled: bool,
    /// Channels whose posts are read. The staff bot must be an admin of each.
    pub channels: Vec<i64>,
    pub concurrency: usize,
    /// A separate daily model-call budget for intake extraction runs. 0 disables the cap.
    pub model_calls_per_day: u32,
    pub max_attempts: i64,
    /// How long a channel/export bundle may keep collecting new posts before it is closed.
    pub bundle_window_secs: i64,
    /// How long a forwarded-message bundle waits after the last message before it is closed.
    pub quiet_secs: i64,
}

impl Default for Intake {
    fn default() -> Self {
        Self {
            enabled: false,
            channels: Vec::new(),
            concurrency: 2,
            model_calls_per_day: 5000,
            max_attempts: 3,
            bundle_window_secs: 120,
            quiet_secs: 20,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Introductions {
    pub chat_window_hours: u32,
}

impl Default for Introductions {
    fn default() -> Self {
        Self { chat_window_hours: 72 }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeConfig {
    pub introductions: Introductions,
    pub server: Server,
    pub ai: Ai,
    pub telegram: Telegram,
    pub autonomy: Autonomy,
    pub staff: Staff,
    pub intake: Intake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    pub severity: Severity,
    /// Stable machine name, used by tests and the status document.
    pub code: &'static str,
    pub message: String,
}

impl ConfigIssue {
    pub fn error(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
        }
    }

    pub fn warning(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            code,
            message: message.into(),
        }
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    /// `None` means no file was read and the built-in defaults apply.
    pub path: Option<PathBuf>,
    pub config: RuntimeConfig,
    /// Problems found while locating or parsing the file, and while applying environment overrides.
    pub issues: Vec<ConfigIssue>,
}

impl LoadedConfig {
    pub fn errors(&self) -> impl Iterator<Item = &ConfigIssue> {
        self.issues.iter().filter(|issue| issue.is_error())
    }
}

/// Read the configuration `cli_path` asks for, overlaying `env`.
///
/// Path precedence: an explicit CLI path, then `MATCHWISE_CONFIG`, then the default location when it exists.
pub fn load(cli_path: Option<&Path>, env: &BTreeMap<String, String>) -> LoadedConfig {
    let mut issues = Vec::new();
    let (path, explicit) = match cli_path {
        Some(path) => (Some(path.to_path_buf()), true),
        None => match env
            .get(CONFIG_ENV)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            Some(value) => (Some(PathBuf::from(value)), true),
            None => {
                let default = PathBuf::from(DEFAULT_CONFIG_PATH);
                let exists = default.exists();
                (exists.then_some(default), false)
            }
        },
    };

    let mut config = RuntimeConfig::default();
    if let Some(path) = &path {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<RuntimeConfig>(&text) {
                Ok(parsed) => config = parsed,
                Err(error) => issues.push(ConfigIssue::error(
                    "config_parse",
                    format!("{} could not be parsed: {error}", path.display()),
                )),
            },
            Err(error) => {
                let message = if explicit {
                    format!("{} could not be read: {error}", path.display())
                } else {
                    format!(
                        "{} could not be read ({error}); using built-in defaults",
                        path.display()
                    )
                };
                let issue = if explicit {
                    ConfigIssue::error("config_unreadable", message)
                } else {
                    ConfigIssue::warning("config_unreadable", message)
                };
                issues.push(issue);
            }
        }
    }

    config.apply_env(env, &mut issues);
    LoadedConfig {
        path,
        config,
        issues,
    }
}

fn env_str<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

fn env_parse<T: std::str::FromStr>(
    env: &BTreeMap<String, String>,
    key: &str,
    issues: &mut Vec<ConfigIssue>,
) -> Option<T> {
    let raw = env_str(env, key)?;
    match raw.parse::<T>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            issues.push(ConfigIssue::error(
                "env_invalid",
                format!(
                    "{key} is not a valid {}: {raw:?}",
                    std::any::type_name::<T>()
                ),
            ));
            None
        }
    }
}

impl RuntimeConfig {
    /// Apply `MATCHWISE_*` variables. Every parse failure is recorded: a bad override must never be ignored.
    pub fn apply_env(&mut self, env: &BTreeMap<String, String>, issues: &mut Vec<ConfigIssue>) {
        if let Some(value) = env_str(env, "MATCHWISE_CHAT_WINDOW_HOURS") {
            match value.parse::<u32>() {
                Ok(hours) if hours > 0 => self.introductions.chat_window_hours = hours,
                _ => issues.push(ConfigIssue::error("chat_window_hours", "MATCHWISE_CHAT_WINDOW_HOURS must be a positive integer")),
            }
        }
        if let Some(value) = env_str(env, "MATCHWISE_DATA_DIR") {
            self.server.data_dir = PathBuf::from(value);
        }
        if let Some(value) = env_str(env, "MATCHWISE_ADMIN_ADDR") {
            self.server.admin_addr = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_ADMIN_TOKEN_FILE") {
            self.server.admin_token_file = PathBuf::from(value);
        }

        if let Some(value) = env_str(env, "MATCHWISE_AI_PROVIDER") {
            self.ai.provider = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_AI_BASE_URL") {
            self.ai.base_url = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_AI_MODEL") {
            self.ai.model = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_AI_API_KEY_ENV") {
            self.ai.api_key_env = value.to_string();
        }
        if let Some(value) = env_parse::<i64>(env, "MATCHWISE_AI_CONSENT_VERSION", issues) {
            self.ai.consent_version = value;
        }
        if let Some(value) = env_parse::<f64>(env, "MATCHWISE_AI_INPUT_USD_PER_MILLION", issues) {
            self.ai.input_usd_per_million = value;
        }
        if let Some(value) = env_parse::<f64>(env, "MATCHWISE_AI_OUTPUT_USD_PER_MILLION", issues) {
            self.ai.output_usd_per_million = value;
        }

        if let Some(value) = env_str(env, "MATCHWISE_TELEGRAM_TOKEN_ENV") {
            self.telegram.token_env = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_TELEGRAM_TOKEN_FILE") {
            self.telegram.token_file = PathBuf::from(value);
        }
        if let Some(value) = env_parse::<i64>(env, "MATCHWISE_TELEGRAM_ADMIN_CHAT_ID", issues) {
            self.telegram.admin_chat_id = value;
        }
        if let Some(value) = env_parse::<bool>(env, "MATCHWISE_TELEGRAM_ALERTS", issues) {
            self.telegram.alerts = value;
        }
        if let Some(value) = env_parse::<bool>(env, "MATCHWISE_TELEGRAM_OPEN_REGISTRATION", issues)
        {
            self.telegram.open_registration = value;
        }
        if let Some(value) =
            env_parse::<u32>(env, "MATCHWISE_TELEGRAM_MAX_REGISTRATIONS_PER_DAY", issues)
        {
            self.telegram.max_registrations_per_day = value;
        }
        if let Some(value) = env_str(env, "MATCHWISE_TELEGRAM_API_BASE") {
            self.telegram.api_base = value.to_string();
        }

        if let Some(value) = env_str(env, "MATCHWISE_STAFF_TOKEN_ENV") {
            self.staff.token_env = value.to_string();
        }
        if let Some(value) = env_str(env, "MATCHWISE_STAFF_TOKEN_FILE") {
            self.staff.token_file = PathBuf::from(value);
        }
        if let Some(value) = env_str(env, "MATCHWISE_STAFF_API_BASE") {
            self.staff.api_base = value.to_string();
        }
        if let Some(value) = env_parse::<bool>(env, "MATCHWISE_STAFF_ALERTS", issues) {
            self.staff.alerts = value;
        }

        if let Some(value) = env_str(env, "MATCHWISE_AUTONOMY_LEVEL") {
            self.autonomy.level = value.to_string();
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_MODEL_CALLS_PER_HOUR", issues) {
            self.autonomy.model_calls_per_hour = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_MODEL_CALLS_PER_DAY", issues) {
            self.autonomy.model_calls_per_day = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_STEPS_PER_RUN", issues) {
            self.autonomy.steps_per_run = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_PROFILE_COOLDOWN_MINUTES", issues) {
            self.autonomy.profile_cooldown_minutes = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_PROFILE_RUNS_PER_DAY", issues) {
            self.autonomy.profile_runs_per_day = value;
        }
        if let Some(value) =
            env_parse::<u32>(env, "MATCHWISE_OPEN_INTRODUCTIONS_PER_PROFILE", issues)
        {
            self.autonomy.open_introductions_per_profile = value;
        }
        if let Some(value) =
            env_parse::<u32>(env, "MATCHWISE_MESSAGES_PER_CANDIDATE_PER_DAY", issues)
        {
            self.autonomy.messages_per_candidate_per_day = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_FOLLOW_UP_AFTER_DAYS", issues) {
            self.autonomy.follow_up_after_days = value;
        }
        if let Some(value) = env_parse::<u32>(env, "MATCHWISE_CLOSE_AFTER_DAYS", issues) {
            self.autonomy.close_after_days = value;
        }
        if let Some(value) = env_parse::<f64>(env, "MATCHWISE_DAILY_SPEND_CAP_USD", issues) {
            self.autonomy.daily_spend_cap_usd = value;
        }
    }

    pub fn database_path(&self) -> PathBuf {
        self.server.data_dir.join("matchwise.sqlite")
    }

    pub fn level(&self) -> Result<Level, String> {
        parse_level(&self.autonomy.level)
    }

    /// The key a cloud provider needs, read from the variable named in `[ai].api_key_env`.
    pub fn api_key(&self, env: &BTreeMap<String, String>) -> Option<String> {
        env_str(env, &self.ai.api_key_env).map(str::to_string)
    }

    /// The bot token, from `token_file` when set, otherwise from `token_env`.
    pub fn telegram_token(&self, env: &BTreeMap<String, String>) -> Result<Option<String>, String> {
        if !self.telegram.token_file.as_os_str().is_empty() {
            let text = std::fs::read_to_string(&self.telegram.token_file).map_err(|error| {
                format!(
                    "{} could not be read: {error}",
                    self.telegram.token_file.display()
                )
            })?;
            let token = text.trim();
            return Ok((!token.is_empty()).then(|| token.to_string()));
        }
        Ok(env_str(env, &self.telegram.token_env).map(str::to_string))
    }

    /// The staff bot token, from `token_file` when set, otherwise from `token_env`. `None` keeps the legacy
    /// single-bot behaviour.
    pub fn telegram_staff_token(&self, env: &BTreeMap<String, String>) -> Result<Option<String>, String> {
        if !self.staff.token_file.as_os_str().is_empty() {
            let text = std::fs::read_to_string(&self.staff.token_file).map_err(|error| {
                format!("{} could not be read: {error}", self.staff.token_file.display())
            })?;
            let token = text.trim();
            return Ok((!token.is_empty()).then(|| token.to_string()));
        }
        Ok(env_str(env, &self.staff.token_env).map(str::to_string))
    }

    /// The configured staff members, with the admin-chat fallback applied. A duplicate chat id keeps the last
    /// entry. When staff is enabled with no owner and `admin_chat_id` is set, an owner named "admin" is added.
    pub fn resolved_staff_members(&self, env: &BTreeMap<String, String>) -> Vec<crate::staff::access::Member> {
        use crate::staff::access::{Member, Role};
        let mut members: Vec<Member> = Vec::new();
        for configured in &self.staff.members {
            let Ok(role) = Role::parse(&configured.role) else { continue };
            if configured.chat_id == 0 {
                continue;
            }
            if let Some(existing) = members.iter_mut().find(|m| m.chat_id == configured.chat_id) {
                *existing = Member { chat_id: configured.chat_id, role, name: configured.name.clone() };
            } else {
                members.push(Member { chat_id: configured.chat_id, role, name: configured.name.clone() });
            }
        }
        let enabled = self.telegram_staff_token(env).ok().flatten().is_some();
        if enabled && !members.iter().any(|m| m.role == Role::Owner) && self.telegram.admin_chat_id != 0 {
            members.push(Member { chat_id: self.telegram.admin_chat_id, role: Role::Owner, name: Some("admin".into()) });
        }
        members
    }

    /// Everything `doctor` should report about this configuration. Errors are reasons a daemon must not start;
    /// warnings are things an operator should know before it does.
    pub fn validate(&self, env: &BTreeMap<String, String>) -> Vec<ConfigIssue> {
        self.validate_with_key(env, false)
    }

    /// Like [`RuntimeConfig::validate`], but a cloud provider with only a key stored in the encrypted database is
    /// valid. `doctor` and the daemon pass `true` once the database has been opened.
    pub fn validate_with_key(&self, env: &BTreeMap<String, String>, stored_ai_key: bool) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        if self.introductions.chat_window_hours == 0 {
            issues.push(ConfigIssue::error("chat_window_hours", "[introductions].chat_window_hours must be positive"));
        }

        if self.server.data_dir.as_os_str().is_empty() {
            issues.push(ConfigIssue::error(
                "data_dir_empty",
                "[server].data_dir must not be empty",
            ));
        } else if !self.server.data_dir.is_absolute() {
            issues.push(ConfigIssue::warning(
                "data_dir_relative",
                format!(
                    "[server].data_dir {} is relative; use an absolute path",
                    self.server.data_dir.display()
                ),
            ));
        }

        match self.server.admin_addr.parse::<std::net::SocketAddr>() {
            Ok(addr) if addr.ip().is_loopback() => {}
            Ok(addr) => issues.push(ConfigIssue::error(
                "admin_addr_not_loopback",
                format!("[server].admin_addr {addr} is not a loopback address; the admin API must stay local"),
            )),
            Err(_) => issues.push(ConfigIssue::error(
                "admin_addr_invalid",
                format!("[server].admin_addr {:?} is not an IP:port pair", self.server.admin_addr),
            )),
        }

        if !self.server.admin_token_file.as_os_str().is_empty() {
            if self.server.admin_token_file.exists() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    match std::fs::metadata(&self.server.admin_token_file) {
                        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
                            issues.push(ConfigIssue::error(
                                "admin_token_permissions",
                                format!(
                                    "{} is readable by other users; chmod 600 it",
                                    self.server.admin_token_file.display()
                                ),
                            ))
                        }
                        Ok(_) => {}
                        Err(error) => issues.push(ConfigIssue::warning(
                            "admin_token_unreadable",
                            format!(
                                "{} could not be inspected: {error}",
                                self.server.admin_token_file.display()
                            ),
                        )),
                    }
                }
            } else {
                issues.push(ConfigIssue::warning(
                    "admin_token_missing",
                    format!(
                        "{} does not exist yet; `matchwise provision` creates it",
                        self.server.admin_token_file.display()
                    ),
                ));
            }
        } else {
            issues.push(ConfigIssue::warning(
                "admin_token_unset",
                "[server].admin_token_file is empty; the loopback admin API will be disabled",
            ));
        }

        match self.ai.provider.as_str() {
            "none" | "builtin" | "ollama" | "openai_compatible" | "anthropic" => {}
            other => issues.push(ConfigIssue::error(
                "ai_provider_unknown",
                format!("[ai].provider {other:?} is not one of none, builtin, ollama, openai_compatible, anthropic"),
            )),
        }
        if !(self.ai.base_url.starts_with("http://") || self.ai.base_url.starts_with("https://")) {
            issues.push(ConfigIssue::error(
                "ai_base_url_invalid",
                format!(
                    "[ai].base_url {:?} must start with http:// or https://",
                    self.ai.base_url
                ),
            ));
        }
        if self.ai.model.trim().is_empty() {
            issues.push(ConfigIssue::error(
                "ai_model_empty",
                "[ai].model must not be empty",
            ));
        }
        if self.ai.api_key_env.trim().is_empty() {
            issues.push(ConfigIssue::error(
                "ai_key_env_empty",
                "[ai].api_key_env must name an environment variable",
            ));
        }
        for (name, value) in [
            ("input_usd_per_million", self.ai.input_usd_per_million),
            ("output_usd_per_million", self.ai.output_usd_per_million),
        ] {
            if !value.is_finite() || value < 0.0 {
                issues.push(ConfigIssue::error(
                    "ai_price_invalid",
                    format!("[ai].{name} must be a finite number of USD, 0 or more"),
                ));
            }
        }

        let cloud = self.ai.provider != "none"
            && self.ai.provider != "builtin"
            && !crate::ai::backend::is_local_url(&self.ai.base_url);
        if cloud {
            let required = crate::ai::settings::CLOUD_CONSENT_VERSION;
            if self.ai.consent_version < required {
                issues.push(ConfigIssue::error(
                    "cloud_consent_missing",
                    format!(
                        "cloud processing of candidate text is not consented: [ai].consent_version is {} but consent version {required} is required; run `matchwise provision --accept-cloud-processing`",
                        self.ai.consent_version
                    ),
                ));
            }
            if !stored_ai_key && self.api_key(env).is_none() {
                issues.push(ConfigIssue::error(
                    "ai_key_missing",
                    format!(
                        "cloud provider needs an API key in ${} (or set [ai].api_key_env)",
                        self.ai.api_key_env
                    ),
                ));
            }
        }
        if self.ai.provider == "none" {
            issues.push(ConfigIssue::warning(
                "ai_disabled",
                "[ai].provider is \"none\"; the autonomous loop will have no model to call",
            ));
        }

        match self.telegram_token(env) {
            Ok(None) => issues.push(ConfigIssue::warning(
                "telegram_disabled",
                format!(
                    "no bot token in ${} and [telegram].token_file is empty; the Telegram control plane will stay off",
                    self.telegram.token_env
                ),
            )),
            Ok(Some(token)) => {
                if !valid_bot_token(&token) {
                    issues.push(ConfigIssue::error(
                        "telegram_token_malformed",
                        "the bot token is not shaped like <digits>:<secret>; check the BotFather value",
                    ));
                }
            }
            Err(error) => issues.push(ConfigIssue::error("telegram_token_unreadable", error)),
        }
        // The staff bot is enabled only when its token resolves.
        let staff_token = match self.telegram_staff_token(env) {
            Ok(token) => token,
            Err(error) => {
                issues.push(ConfigIssue::error("staff_token_unreadable", error));
                None
            }
        };
        let staff_enabled = staff_token.is_some();
        if let Some(token) = &staff_token {
            if !valid_bot_token(token) {
                issues.push(ConfigIssue::error(
                    "staff_token_malformed",
                    "the staff bot token is not shaped like <digits>:<secret>; check the BotFather value",
                ));
            }
            if let Ok(Some(candidate)) = self.telegram_token(env) {
                if &candidate == token {
                    issues.push(ConfigIssue::error(
                        "staff_token_same_as_candidate",
                        "the staff bot token is identical to the candidate bot token; use a separate bot",
                    ));
                }
            }
        }
        // With the staff bot on, `[staff].alerts` governs alerting and the candidate `[telegram]` chat is unused,
        // so a zero admin chat is only a problem for the legacy single-bot setup.
        if self.telegram.admin_chat_id == 0 && !staff_enabled {
            if self.telegram.alerts {
                issues.push(ConfigIssue::error(
                    "admin_chat_unset",
                    "[telegram].admin_chat_id is 0 while alerts are enabled; set it, or set alerts = false",
                ));
            } else {
                issues.push(ConfigIssue::warning(
                    "admin_chat_unset",
                    "[telegram].admin_chat_id is 0; operational alerts and admin commands are disabled",
                ));
            }
        }
        if self.telegram.max_registrations_per_day == 0 {
            issues.push(ConfigIssue::warning(
                "registrations_disabled",
                "[telegram].max_registrations_per_day is 0; open registration accepts nobody",
            ));
        }
        if !self.telegram.api_base.starts_with("http") {
            issues.push(ConfigIssue::error(
                "telegram_api_base_invalid",
                format!(
                    "[telegram].api_base {:?} must be an http(s) URL",
                    self.telegram.api_base
                ),
            ));
        }

        if !self.staff.api_base.starts_with("http") {
            issues.push(ConfigIssue::error(
                "staff_api_base_invalid",
                format!("[staff].api_base {:?} must be an http(s) URL", self.staff.api_base),
            ));
        }
        let mut seen_chats: Vec<i64> = Vec::new();
        let mut owner_seen = false;
        for member in &self.staff.members {
            match crate::staff::access::Role::parse(&member.role) {
                Ok(crate::staff::access::Role::Owner) => owner_seen = true,
                Ok(_) => {}
                Err(error) => issues.push(ConfigIssue::error("staff_role_invalid", error)),
            }
            if member.chat_id == 0 {
                issues.push(ConfigIssue::error(
                    "staff_chat_id_invalid",
                    "[staff.members].chat_id must be a non-zero chat id",
                ));
            } else if seen_chats.contains(&member.chat_id) {
                issues.push(ConfigIssue::error(
                    "staff_chat_id_duplicate",
                    format!("[staff.members].chat_id {} is listed more than once", member.chat_id),
                ));
            } else {
                seen_chats.push(member.chat_id);
            }
        }
        if staff_enabled && !owner_seen {
            if self.telegram.admin_chat_id != 0 {
                issues.push(ConfigIssue::warning(
                    "staff_owner_from_admin",
                    "[staff] has no owner; the admin chat is being used as an owner by default. Add an explicit [staff.members] owner.",
                ));
            } else {
                issues.push(ConfigIssue::error(
                    "staff_owner_missing",
                    "[staff] is enabled with no owner and [telegram].admin_chat_id is 0; add an owner or set the admin chat",
                ));
            }
        }
        if !staff_enabled && !self.staff.members.is_empty() {
            issues.push(ConfigIssue::warning(
                "staff_members_ignored",
                "[staff.members] is configured but no staff token is set; the staff bot stays off",
            ));
        }

        if self.intake.enabled {
            if !(1..=8).contains(&self.intake.concurrency) {
                issues.push(ConfigIssue::error(
                    "intake_concurrency_range",
                    "[intake].concurrency must be between 1 and 8",
                ));
            }
            if self.intake.max_attempts < 1 {
                issues.push(ConfigIssue::error("intake_attempts_zero", "[intake].max_attempts must be at least 1"));
            }
            if !(10..=3600).contains(&self.intake.bundle_window_secs) {
                issues.push(ConfigIssue::error(
                    "intake_bundle_window_range",
                    "[intake].bundle_window_secs must be between 10 and 3600",
                ));
            }
            if !(5..=600).contains(&self.intake.quiet_secs) {
                issues.push(ConfigIssue::error(
                    "intake_quiet_range",
                    "[intake].quiet_secs must be between 5 and 600",
                ));
            }
            if self.intake.channels.iter().any(|id| *id == 0) {
                issues.push(ConfigIssue::error("intake_channel_invalid", "[intake].channels must not contain a zero chat id"));
            }
            if !self.intake.channels.is_empty() && !staff_enabled {
                issues.push(ConfigIssue::warning(
                    "intake_channel_needs_staff",
                    "[intake].channels is set but no staff bot token resolves; live channel posts cannot be read",
                ));
            }
            // At L1 the AcceptExtraction step only suggests, so intake could never fill a profile on its own.
            if let Ok(level) = self.level() {
                if level < Level::L2Supervised {
                    issues.push(ConfigIssue::warning(
                        "intake_level_low",
                        "[intake] is enabled but the autonomy level is below L2; intake would only suggest, not apply",
                    ));
                }
            }
        }

        if let Err(error) = self.level() {
            issues.push(ConfigIssue::error("autonomy_level_invalid", error));
        }
        let a = &self.autonomy;
        if a.model_calls_per_hour == 0 {
            issues.push(ConfigIssue::error(
                "budget_zero",
                "[autonomy].model_calls_per_hour must be at least 1",
            ));
        }
        if a.model_calls_per_day < a.model_calls_per_hour {
            issues.push(ConfigIssue::error(
                "budget_inconsistent",
                "[autonomy].model_calls_per_day must be at least model_calls_per_hour",
            ));
        }
        if a.steps_per_run == 0 || a.steps_per_run > 200 {
            issues.push(ConfigIssue::error(
                "steps_per_run_out_of_range",
                "[autonomy].steps_per_run must be between 1 and 200",
            ));
        }
        if a.profile_runs_per_day == 0 {
            issues.push(ConfigIssue::error(
                "profile_runs_zero",
                "[autonomy].profile_runs_per_day must be at least 1",
            ));
        }
        if a.open_introductions_per_profile == 0 {
            issues.push(ConfigIssue::error(
                "open_introductions_zero",
                "[autonomy].open_introductions_per_profile must be at least 1",
            ));
        }
        if a.messages_per_candidate_per_day == 0 {
            issues.push(ConfigIssue::error(
                "messages_zero",
                "[autonomy].messages_per_candidate_per_day must be at least 1",
            ));
        }
        if a.follow_up_after_days >= a.close_after_days {
            issues.push(ConfigIssue::error(
                "follow_up_after_close",
                "[autonomy].follow_up_after_days must be smaller than close_after_days",
            ));
        }
        if !a.daily_spend_cap_usd.is_finite() || a.daily_spend_cap_usd < 0.0 {
            issues.push(ConfigIssue::error(
                "spend_cap_invalid",
                "[autonomy].daily_spend_cap_usd must be a finite number of USD, 0 or more",
            ));
        }

        issues
    }
}

fn parse_level(value: &str) -> Result<Level, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "l0" | "l0_manual" => Ok(Level::L0Manual),
        "l1" | "l1_assisted" => Ok(Level::L1Assisted),
        "l2" | "l2_supervised" => Ok(Level::L2Supervised),
        "l3" | "l3_delegated" => Ok(Level::L3Delegated),
        "l4" | "l4_autonomous" => Ok(Level::L4Autonomous),
        other => Err(format!(
            "[autonomy].level {other:?} is not one of l0, l1, l2, l3, l4 (or l0_manual … l4_autonomous)"
        )),
    }
}

/// BotFather tokens are `<bot id>:<secret>`. Only the shape is checked here; `doctor --deep` asks Telegram.
pub fn valid_bot_token(token: &str) -> bool {
    let Some((id, secret)) = token.split_once(':') else {
        return false;
    };
    id.len() >= 6
        && id.chars().all(|c| c.is_ascii_digit())
        && secret.len() >= 30
        && secret
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Environment as a map, so tests never have to mutate the process environment.
pub fn env_from_process() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// The database key kept next to the database by `matchwise provision` (mode 0600).
pub fn db_key_file(data_dir: &Path) -> PathBuf {
    data_dir.join("db.key")
}

/// Makes the key in `data_dir/db.key` visible to the database layer when `MATCHWISE_DB_KEY` is not set.
pub fn export_db_key_from_file(data_dir: &Path, env: &BTreeMap<String, String>) -> Result<(), String> {
    if env_str(env, DB_KEY_ENV).is_some() {
        return Ok(());
    }
    let file = db_key_file(data_dir);
    if !file.exists() {
        return Ok(());
    }
    let key = std::fs::read_to_string(&file)
        .map_err(|error| format!("{} could not be read: {error}", file.display()))?;
    std::env::set_var(DB_KEY_ENV, key.trim());
    Ok(())
}

/// Whether the process environment carries a database key. `doctor` reports its presence, never its value.
pub fn has_database_key(env: &BTreeMap<String, String>) -> bool {
    env_str(env, DB_KEY_ENV).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn codes(issues: &[ConfigIssue]) -> Vec<&'static str> {
        issues.iter().map(|issue| issue.code).collect()
    }

    #[test]
    fn defaults_match_the_status_document() {
        let config = RuntimeConfig::default();
        assert_eq!(config.server.data_dir, PathBuf::from("/var/lib/matchwise"));
        assert_eq!(config.server.admin_addr, "127.0.0.1:8787");
        assert_eq!(config.ai.provider, "openai_compatible");
        assert_eq!(config.ai.consent_version, crate::ai::settings::CLOUD_CONSENT_VERSION);
        assert_eq!(config.ai.model, "gpt-4.1-mini");
        assert_eq!(config.ai.api_key_env, "MATCHWISE_AI_API_KEY");
        assert_eq!(config.ai.input_usd_per_million, 0.0);
        assert_eq!(config.ai.output_usd_per_million, 0.0);
        assert_eq!(config.telegram.token_env, "MATCHWISE_TELEGRAM_TOKEN");
        assert_eq!(config.telegram.max_registrations_per_day, 50);
        assert_eq!(config.autonomy.level, "l4");
        assert_eq!(config.autonomy.model_calls_per_hour, 120);
        assert_eq!(config.autonomy.model_calls_per_day, 1200);
        assert_eq!(config.autonomy.steps_per_run, 20);
        assert_eq!(config.autonomy.profile_cooldown_minutes, 15);
        assert_eq!(config.autonomy.profile_runs_per_day, 12);
        assert_eq!(config.autonomy.open_introductions_per_profile, 1);
        assert_eq!(config.autonomy.messages_per_candidate_per_day, 3);
        assert_eq!(config.autonomy.follow_up_after_days, 3);
        assert_eq!(config.autonomy.close_after_days, 21);
        assert_eq!(config.autonomy.daily_spend_cap_usd, 0.0);
        assert_eq!(config.level(), Ok(Level::L4Autonomous));
    }

    #[test]
    fn spend_keys_parse_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matchwise.toml");
        std::fs::write(
            &path,
            r#"
[ai]
input_usd_per_million = 0.15
output_usd_per_million = 0.6

[autonomy]
daily_spend_cap_usd = 5.0
"#,
        )
        .unwrap();
        let loaded = load(Some(&path), &env(&[]));
        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(loaded.config.ai.input_usd_per_million, 0.15);
        assert_eq!(loaded.config.ai.output_usd_per_million, 0.6);
        assert_eq!(loaded.config.autonomy.daily_spend_cap_usd, 5.0);
        let valid_codes = codes(&loaded.config.validate(&env(&[])));
        assert!(!valid_codes.contains(&"ai_price_invalid"));
        assert!(!valid_codes.contains(&"spend_cap_invalid"));

        let loaded = load(
            Some(&path),
            &env(&[
                ("MATCHWISE_AI_INPUT_USD_PER_MILLION", "-1"),
                ("MATCHWISE_DAILY_SPEND_CAP_USD", "nan"),
            ]),
        );
        let codes = codes(&loaded.config.validate(&env(&[])));
        assert!(codes.contains(&"ai_price_invalid"), "{codes:?}");
        assert!(codes.contains(&"spend_cap_invalid"), "{codes:?}");
    }

    #[test]
    fn file_values_are_overridden_by_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matchwise.toml");
        std::fs::write(
            &path,
            r#"
[server]
data_dir = "/srv/matchwise"
admin_addr = "127.0.0.1:9000"

[ai]
model = "from-file"
base_url = "http://127.0.0.1:1234"

[autonomy]
level = "l2"
model_calls_per_hour = 40
"#,
        )
        .unwrap();

        let loaded = load(
            Some(&path),
            &env(&[
                ("MATCHWISE_AI_MODEL", "from-env"),
                ("MATCHWISE_MODEL_CALLS_PER_HOUR", "55"),
            ]),
        );
        assert!(loaded.issues.is_empty(), "{:?}", loaded.issues);
        assert_eq!(
            loaded.config.server.data_dir,
            PathBuf::from("/srv/matchwise")
        );
        assert_eq!(loaded.config.server.admin_addr, "127.0.0.1:9000");
        assert_eq!(loaded.config.ai.model, "from-env");
        assert_eq!(loaded.config.autonomy.model_calls_per_hour, 55);
        assert_eq!(loaded.config.autonomy.model_calls_per_day, 1200);
        assert_eq!(loaded.config.autonomy.level, "l2");
    }

    #[test]
    fn a_missing_explicit_file_is_an_error_not_a_silent_default() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.toml");
        let loaded = load(Some(&missing), &env(&[]));
        assert_eq!(codes(&loaded.issues), vec!["config_unreadable"]);
        assert!(loaded.issues[0].is_error());
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matchwise.toml");
        std::fs::write(&path, "[server]\ndata_dirs = \"/x\"\n").unwrap();
        let loaded = load(Some(&path), &env(&[]));
        assert_eq!(codes(&loaded.issues), vec!["config_parse"]);

        let loaded = load(Some(&path), &env(&[("MATCHWISE_STEPS_PER_RUN", "many")]));
        assert!(codes(&loaded.issues).contains(&"env_invalid"));
    }

    #[test]
    fn a_cloud_provider_needs_consent_and_a_key() {
        let mut config = RuntimeConfig::default();
        config.ai.consent_version = 0;
        let issues = config.validate(&env(&[]));
        assert!(
            codes(&issues).contains(&"cloud_consent_missing"),
            "{issues:?}"
        );
        assert!(codes(&issues).contains(&"ai_key_missing"), "{issues:?}");

        let mut ok = config.clone();
        ok.ai.consent_version = crate::ai::settings::CLOUD_CONSENT_VERSION;
        let issues = ok.validate(&env(&[("MATCHWISE_AI_API_KEY", "sk-test")]));
        assert!(!codes(&issues).contains(&"cloud_consent_missing"));
        assert!(!codes(&issues).contains(&"ai_key_missing"));
    }

    #[test]
    fn a_loopback_model_needs_no_cloud_consent() {
        let mut config = RuntimeConfig::default();
        config.ai.base_url = "http://127.0.0.1:8080/v1".into();
        let issues = config.validate(&env(&[]));
        assert!(!codes(&issues).contains(&"cloud_consent_missing"));
        assert!(!codes(&issues).contains(&"ai_key_missing"));
    }

    #[test]
    fn the_admin_api_must_stay_on_loopback() {
        let mut config = RuntimeConfig::default();
        config.ai.base_url = "http://127.0.0.1:8080".into();
        config.server.admin_addr = "0.0.0.0:8787".into();
        assert!(codes(&config.validate(&env(&[]))).contains(&"admin_addr_not_loopback"));

        config.server.admin_addr = "not-an-address".into();
        assert!(codes(&config.validate(&env(&[]))).contains(&"admin_addr_invalid"));
    }

    #[test]
    fn a_malformed_bot_token_is_blocking() {
        let mut config = RuntimeConfig::default();
        config.ai.base_url = "http://127.0.0.1:8080".into();
        let issues = config.validate(&env(&[("MATCHWISE_TELEGRAM_TOKEN", "123:short")]));
        assert!(codes(&issues).contains(&"telegram_token_malformed"));
        assert!(!valid_bot_token("123:short"));
        assert!(valid_bot_token("123456789:AAH6yq3nb2gS9l0vXW1pQ7rT4uY8zK"));
    }

    #[test]
    fn level_aliases_are_the_presets_they_name() {
        for (text, level) in [
            ("l0", Level::L0Manual),
            ("L1", Level::L1Assisted),
            ("l2_supervised", Level::L2Supervised),
            ("l3", Level::L3Delegated),
            ("l4_autonomous", Level::L4Autonomous),
        ] {
            assert_eq!(parse_level(text), Ok(level));
        }
        assert!(parse_level("l9").is_err());
    }

    fn local_config() -> RuntimeConfig {
        let mut config = RuntimeConfig::default();
        config.ai.base_url = "http://127.0.0.1:8080".into();
        config
    }

    fn member(chat_id: i64, role: &str) -> StaffMember {
        StaffMember { chat_id, role: role.into(), name: None }
    }

    const STAFF_TOKEN: &str = "223456789:AAH6yq3nb2gS9l0vXW1pQ7rT4uY8zK";

    #[test]
    fn staff_members_are_validated() {
        let staff_env = env(&[("MATCHWISE_STAFF_TOKEN", STAFF_TOKEN)]);

        let mut config = local_config();
        config.staff.members = vec![member(5, "boss")];
        assert!(codes(&config.validate(&staff_env)).contains(&"staff_role_invalid"));

        let mut config = local_config();
        config.staff.members = vec![member(0, "owner")];
        assert!(codes(&config.validate(&staff_env)).contains(&"staff_chat_id_invalid"));

        let mut config = local_config();
        config.staff.members = vec![member(5, "owner"), member(5, "matchmaker")];
        assert!(codes(&config.validate(&staff_env)).contains(&"staff_chat_id_duplicate"));

        let mut config = local_config();
        config.staff.members = vec![member(5, "owner")];
        let same = env(&[("MATCHWISE_TELEGRAM_TOKEN", STAFF_TOKEN), ("MATCHWISE_STAFF_TOKEN", STAFF_TOKEN)]);
        assert!(codes(&config.validate(&same)).contains(&"staff_token_same_as_candidate"));
    }

    #[test]
    fn staff_needs_an_owner_or_the_admin_chat() {
        let staff_env = env(&[("MATCHWISE_STAFF_TOKEN", STAFF_TOKEN)]);

        // A matchmaker only, with no admin chat to fall back on, is an error.
        let mut config = local_config();
        config.staff.members = vec![member(5, "matchmaker")];
        assert!(codes(&config.validate(&staff_env)).contains(&"staff_owner_missing"));

        // The admin chat stands in as an owner, with a deprecation warning.
        let mut config = local_config();
        config.staff.members = vec![member(5, "matchmaker")];
        config.telegram.admin_chat_id = 42;
        assert!(codes(&config.validate(&staff_env)).contains(&"staff_owner_from_admin"));
        let members = config.resolved_staff_members(&staff_env);
        assert!(members.iter().any(|m| m.chat_id == 42
            && m.role == crate::staff::access::Role::Owner
            && m.name.as_deref() == Some("admin")));

        // Members configured while the staff bot is off are only a warning.
        let mut config = local_config();
        config.staff.members = vec![member(5, "owner")];
        let issues = config.validate(&env(&[("MATCHWISE_TELEGRAM_TOKEN", "123456789:AAH6yq3nb2gS9l0vXW1pQ7rT4uY8zK")]));
        assert!(codes(&issues).contains(&"staff_members_ignored"));
        assert!(!codes(&issues).contains(&"staff_owner_missing"));
    }
}
