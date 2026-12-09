//! `matchwise provision`: everything a fresh host needs before `matchwise daemon` can start, done once and safe
//! to repeat. It creates the encrypted database and its key file, seeds the defaults, writes the AI settings,
//! records cloud consent only when the operator passes `--accept-cloud-processing`, and writes the autonomy
//! policy. The agent never records consent; a human does it here.

use std::collections::BTreeMap;
use std::path::Path;

use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Level};
use matchmaking_core::Locale;
use rand::RngCore;
use sqlx::SqlitePool;

use super::config::{self, RuntimeConfig, Severity};
use crate::ai::settings::{self, AiConfig};
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::MmRepository;

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(unix)]
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(not(unix))]
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Creates `data_dir/db.key` unless a key is already supplied or stored. Returns whether a key was created.
pub fn ensure_db_key(data_dir: &Path, env: &BTreeMap<String, String>) -> Result<bool, String> {
    std::fs::create_dir_all(data_dir).map_err(|error| format!("{}: {error}", data_dir.display()))?;
    let has_env = env
        .get("MATCHWISE_DB_KEY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let file = config::db_key_file(data_dir);
    let created = if has_env || file.exists() {
        false
    } else {
        write_private(&file, &random_hex(32))?;
        true
    };
    config::export_db_key_from_file(data_dir, env)?;
    Ok(created)
}

/// Creates the admin token file (64 hex characters, 0600) when it is missing.
pub fn ensure_admin_token(path: &Path) -> Result<bool, String> {
    if path.as_os_str().is_empty() || path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    write_private(path, &random_hex(32))?;
    Ok(true)
}

pub fn is_cloud(config: &RuntimeConfig) -> bool {
    !matches!(
        crate::ai::models::normalize_provider(&config.ai.provider).as_str(),
        "none" | "builtin"
    ) && !crate::ai::backend::is_local_url(&config.ai.base_url)
}

/// Writes the resolved configuration into the database as the `operator`. Called on provision, on every boot and
/// on reload, so the UI and the agent always read what the file says. An operator pause survives it.
pub async fn apply_config(pool: &SqlitePool, config: &RuntimeConfig, level: Level) -> Result<(), String> {
    settings::save_config(
        pool,
        &AiConfig {
            provider: config.ai.provider.clone(),
            model: config.ai.model.clone(),
            base_url: config.ai.base_url.clone(),
            local_include_sensitive: false,
        },
    )
    .await?;

    let current = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|error| error.to_string())?;
    let mut wanted = AutonomyPolicy::preset(level);
    wanted.paused = current.paused;
    wanted.budgets.model_calls_per_hour = config.autonomy.model_calls_per_hour;
    wanted.budgets.model_calls_per_day = config.autonomy.model_calls_per_day;
    wanted.budgets.steps_per_run = config.autonomy.steps_per_run;
    wanted.budgets.profile_cooldown_minutes = config.autonomy.profile_cooldown_minutes;
    wanted.budgets.profile_runs_per_day = config.autonomy.profile_runs_per_day;
    wanted.budgets.open_introductions_per_profile = config.autonomy.open_introductions_per_profile;
    wanted.budgets.messages_per_candidate_per_day = config.autonomy.messages_per_candidate_per_day;
    wanted.budgets.follow_up_after_days = config.autonomy.follow_up_after_days;
    wanted.budgets.close_after_days = config.autonomy.close_after_days;
    wanted.min_confidence = current.min_confidence;

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_agent_policy WHERE org_id = 'default'")
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
    let unchanged = stored > 0
        && current.level == wanted.level
        && current.budgets == wanted.budgets
        && current.steps == wanted.steps;
    if !unchanged {
        let saved = AutonomyRepo::save_policy(pool, &wanted).await?;
        MmRepository::audit_as(
            pool,
            Actor::Operator,
            "agent_policy_applied",
            "agent_policy",
            &saved.version.to_string(),
            Some(&format!("{:?}", saved.level)),
        )
        .await;
    }

    // Self-service intake settings come from the file too, so the bot and the config cannot drift apart.
    crate::telegram::repo::set_meta(
        pool,
        "telegram_open_registration",
        if config.telegram.open_registration { "1" } else { "0" },
    )
    .await
    .map_err(|error| error.to_string())?;
    crate::telegram::repo::set_meta(
        pool,
        "telegram_registrations_per_day",
        &config.telegram.max_registrations_per_day.to_string(),
    )
    .await
    .map_err(|error| error.to_string())?;
    // Spend prices and cap live in `mm_meta` so the chat, the API and the monitor read the same numbers.
    crate::telegram::repo::set_meta(pool, crate::runtime::spend::PRICE_INPUT_KEY, &config.ai.input_usd_per_million.to_string())
        .await
        .map_err(|error| error.to_string())?;
    crate::telegram::repo::set_meta(pool, crate::runtime::spend::PRICE_OUTPUT_KEY, &config.ai.output_usd_per_million.to_string())
        .await
        .map_err(|error| error.to_string())?;
    crate::telegram::repo::set_meta(pool, crate::runtime::spend::CAP_KEY, &config.autonomy.daily_spend_cap_usd.to_string())
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Opens (creating and migrating if needed) the database for `config` and seeds the defaults.
pub async fn open_and_seed(
    config: &RuntimeConfig,
) -> Result<crate::database::manager::DatabaseManager, String> {
    let path = config.database_path();
    let manager = crate::database::manager::DatabaseManager::new(&path.to_string_lossy())
        .await
        .map_err(|error| format!("database {}: {error}", path.display()))?;
    MmRepository::registry(manager.pool())
        .await
        .map_err(|error| error.to_string())?;
    MmRepository::ensure_default_rule_set(manager.pool())
        .await
        .map_err(|error| error.to_string())?;
    Ok(manager)
}

pub fn run_cli(config_path: Option<&Path>, accept_cloud: bool, level: Option<&str>) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("matchwise provision: could not start the runtime: {error}");
            return 1;
        }
    };
    match runtime.block_on(provision(config_path, accept_cloud, level)) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("matchwise provision: {error}");
            1
        }
    }
}

async fn provision(config_path: Option<&Path>, accept_cloud: bool, level: Option<&str>) -> Result<(), String> {
    let env = config::env_from_process();
    let loaded = config::load(config_path, &env);
    let mut config = loaded.config.clone();
    if let Some(level) = level {
        config.autonomy.level = level.to_string();
    }
    let level = config.level()?;
    // Consent and the admin chat are provisioned separately, so only structural errors stop provisioning.
    for issue in loaded.issues.iter().chain(config.validate(&env).iter()) {
        let skip = matches!(
            issue.code,
            "cloud_consent_missing" | "ai_key_missing" | "admin_chat_unset"
        );
        if issue.severity == Severity::Error && !skip {
            return Err(issue.message.clone());
        }
    }

    let created_key = ensure_db_key(&config.server.data_dir, &env)?;
    let created_token = ensure_admin_token(&config.server.admin_token_file)?;
    let manager = open_and_seed(&config).await?;
    let pool = manager.pool();
    apply_config(pool, &config, level).await?;

    let mut consent = "not required";
    if is_cloud(&config) {
        println!("{}\n", settings::consent_text_for(Locale::En));
        if accept_cloud {
            settings::save_consent(pool, false).await?;
            MmRepository::audit_as(pool, Actor::Operator, "ai_cloud_consent_recorded", "ai", "cloud", None).await;
            consent = "recorded";
        } else if settings::load_consent(pool).await?.map(|c| c.version >= settings::CLOUD_CONSENT_VERSION).unwrap_or(false) {
            consent = "already recorded";
        } else {
            consent = "NOT recorded (re-run with --accept-cloud-processing)";
        }
    }
    manager.cleanup().await.map_err(|error| error.to_string())?;

    println!("database:  {}", config.database_path().display());
    println!("db key:    {}", if created_key { "created in data_dir/db.key" } else { "already available" });
    println!("admin token: {}", if created_token { "created" } else { "already present or not configured" });
    println!("level:     {level:?}");
    println!("cloud consent: {consent}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_key_is_created_once_with_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let env = BTreeMap::new();
        std::env::remove_var("MATCHWISE_DB_KEY");
        assert!(ensure_db_key(dir.path(), &env).unwrap());
        let key = std::fs::read_to_string(config::db_key_file(dir.path())).unwrap();
        assert_eq!(key.len(), 64);
        assert!(!ensure_db_key(dir.path(), &env).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config::db_key_file(dir.path())).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::env::remove_var("MATCHWISE_DB_KEY");
    }

    #[test]
    fn admin_token_is_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin.token");
        assert!(ensure_admin_token(&path).unwrap());
        assert!(!ensure_admin_token(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), 64);
    }

    #[tokio::test]
    async fn apply_config_is_idempotent_and_keeps_pause() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut cfg = RuntimeConfig::default();
        cfg.autonomy.model_calls_per_hour = 77;
        cfg.ai.input_usd_per_million = 0.15;
        cfg.ai.output_usd_per_million = 0.6;
        cfg.autonomy.daily_spend_cap_usd = 5.0;
        apply_config(&pool, &cfg, Level::L4Autonomous).await.unwrap();
        let first = AutonomyRepo::load_policy(&pool).await.unwrap();
        assert_eq!(first.level, Level::L4Autonomous);
        assert_eq!(first.budgets.model_calls_per_hour, 77);
        assert_eq!(
            crate::telegram::repo::get_meta(&pool, crate::runtime::spend::PRICE_INPUT_KEY).await.unwrap().as_deref(),
            Some("0.15")
        );
        assert_eq!(
            crate::telegram::repo::get_meta(&pool, crate::runtime::spend::CAP_KEY).await.unwrap().as_deref(),
            Some("5")
        );
        apply_config(&pool, &cfg, Level::L4Autonomous).await.unwrap();
        assert_eq!(AutonomyRepo::load_policy(&pool).await.unwrap().version, first.version);
    }
}
