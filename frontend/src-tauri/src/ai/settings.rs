//! AI configuration and the gate that decides whether a model may be used at all.
//!
//! Default stance: AI is off, and when switched on it is meant to run on this computer. A provider that is not
//! on a loopback address counts as "cloud": data leaves the machine, so it needs a recorded consent, an API key
//! kept in the credential store, HTTPS, and sensitive fields stay out unless the consent says otherwise.

use super::backend::{is_local_url, Kind};
use matchmaking_core::Locale;
use crate::telegram::repo::{delete_meta, get_meta, set_meta};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

pub const CLOUD_CONSENT_VERSION: i64 = 3;

pub const CLOUD_CONSENT_TEXT: &str = "Using a cloud AI provider sends text about your candidates to that provider's servers, outside this computer and outside Matchwise's control.\n\n\
Matchwise removes nothing from the text before sending: names, phone numbers, e-mail addresses, @handles, links, numbers and dates all go to the provider exactly as they were written. \
Every stored field is sent except the four that are never shared: full name, Telegram username, phone and Telegram phone. That includes date of birth, health, finances, religion, children and questionnaire scores.\n\n\
Only agree if you have a lawful basis and your candidates' consent to this kind of processing, and if you accept the provider's own terms. You can withdraw this consent at any time.";

pub const CLOUD_CONSENT_TEXT_FA: &str = "استفاده از یک ارائه‌دهنده هوش مصنوعی ابری یعنی متن مربوط به داوطلبان شما به سرورهای آن ارائه‌دهنده ارسال می‌شود؛ بیرون از این رایانه و خارج از کنترل Matchwise.\n\n\
Matchwise پیش از ارسال هیچ چیز را از متن حذف نمی‌کند: نام‌ها، شماره‌های تلفن، نشانی‌های ایمیل، شناسه‌های @، پیوندها، عددها و تاریخ‌ها همان‌طور که نوشته شده‌اند به ارائه‌دهنده ارسال می‌شوند. \
همه فیلدهای ذخیره‌شده فرستاده می‌شوند به‌جز چهار فیلدی که هرگز به اشتراک گذاشته نمی‌شوند: نام کامل، نام کاربری تلگرام، شماره تلفن و شماره تلگرام. این شامل تاریخ تولد، سلامت، وضعیت مالی، دین، فرزندان و امتیازهای پرسشنامه هم می‌شود.\n\n\
فقط در صورتی موافقت کنید که مبنای قانونی و رضایت داوطلبان خود را برای این نوع پردازش دارید و شرایط خود ارائه‌دهنده را می‌پذیرید. هر زمان می‌توانید این رضایت را پس بگیرید.";

pub fn consent_text_for(locale: Locale) -> &'static str {
    locale.pick(CLOUD_CONSENT_TEXT, CLOUD_CONSENT_TEXT_FA)
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AiConfig {
    /// "none", "ollama", "openai_compatible" or "anthropic"
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// For a model on this computer: allow sensitive fields (the data does not leave the machine).
    #[serde(default = "yes")]
    pub local_include_sensitive: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        AiConfig { provider: "none".into(), model: String::new(), base_url: String::new(), local_include_sensitive: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudConsent {
    pub version: i64,
    pub at: String,
    pub include_sensitive: bool,
}

pub fn default_base_url(provider: &str) -> &'static str {
    match provider {
        "ollama" => "http://localhost:11434",
        "openai_compatible" => "https://api.openai.com/v1",
        "anthropic" => "https://api.anthropic.com",
        _ => "",
    }
}

pub fn kind_of(provider: &str) -> Option<Kind> {
    match provider {
        "ollama" => Some(Kind::Ollama),
        "openai_compatible" => Some(Kind::OpenAiCompatible),
        "anthropic" => Some(Kind::Anthropic),
        _ => None,
    }
}

pub const BUILTIN: &str = "builtin";

pub fn validate_config(c: &AiConfig) -> Result<(), String> {
    validate_config_for(c, Locale::En)
}

pub fn validate_config_for(c: &AiConfig, locale: Locale) -> Result<(), String> {
    if c.provider == "none" {
        return Ok(());
    }
    if c.provider == BUILTIN {
        return if super::models::find_model(&c.model).is_some() {
            Ok(())
        } else {
            Err(match locale {
                Locale::En => format!("'{}' is not a built-in model MatchWise offers", c.model),
                Locale::Fa => format!("«{}» مدل داخلی ارائه‌شده در MatchWise نیست", c.model),
            })
        };
    }
    if kind_of(&c.provider).is_none() {
        return Err(match locale {
            Locale::En => format!("Unknown AI provider '{}'", c.provider),
            Locale::Fa => format!("ارائه‌دهنده هوش مصنوعی «{}» ناشناخته است", c.provider),
        });
    }
    if c.model.trim().is_empty() || c.model.len() > 100 {
        return Err(locale.pick("Enter the model name (for example the one shown by `ollama list`)", "نام مدل را وارد کنید (مثلاً همان که `ollama list` نشان می‌دهد)").into());
    }
    let url = c.base_url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.contains(char::is_whitespace) || url.len() > 300 {
        return Err(locale.pick("The address must start with http:// or https:// and contain no spaces", "نشانی باید با http:// یا https:// شروع شود و فاصله نداشته باشد").into());
    }
    if !is_local_url(url) && url.starts_with("http://") {
        return Err(locale
            .pick(
                "A provider outside this computer must use https:// so data and keys are encrypted in transit",
                "ارائه‌دهنده‌ای بیرون از این رایانه باید از https:// استفاده کند تا داده‌ها و کلیدها هنگام انتقال رمزگذاری شوند",
            )
            .into());
    }
    Ok(())
}

pub async fn load_config(pool: &SqlitePool) -> Result<AiConfig, String> {
    match get_meta(pool, "ai_config").await.map_err(|e| e.to_string())? {
        Some(j) => serde_json::from_str::<AiConfig>(&j).map(|mut c| {
            c.provider = super::models::normalize_provider(&c.provider);
            c
        }).map_err(|e| e.to_string()),
        None => Ok(AiConfig::default()),
    }
}

pub async fn save_config(pool: &SqlitePool, c: &AiConfig) -> Result<(), String> {
    let mut c = c.clone();
    c.provider = super::models::normalize_provider(&c.provider);
    set_meta(pool, "ai_config", &serde_json::to_string(&c).map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())
}

pub async fn load_consent(pool: &SqlitePool) -> Result<Option<CloudConsent>, String> {
    match get_meta(pool, "ai_cloud_consent").await.map_err(|e| e.to_string())? {
        Some(j) => Ok(serde_json::from_str(&j).ok()),
        None => Ok(None),
    }
}

pub async fn save_consent(pool: &SqlitePool, include_sensitive: bool) -> Result<CloudConsent, String> {
    let c = CloudConsent { version: CLOUD_CONSENT_VERSION, at: chrono::Utc::now().to_rfc3339(), include_sensitive };
    set_meta(pool, "ai_cloud_consent", &serde_json::to_string(&c).map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
    Ok(c)
}

pub async fn clear_consent(pool: &SqlitePool) -> Result<(), String> {
    delete_meta(pool, "ai_cloud_consent").await.map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ API key (never in the database)

const KEYRING_SERVICE: &str = "com.matchwise.desktop";
const KEYRING_ACCOUNT: &str = "ai-api-key";
const KEY_ENV: &str = "MATCHWISE_AI_API_KEY";
const DB_KEY_NAME: &str = "ai_api_key";

/// The AI key stored in the encrypted database, if any. It takes precedence over the environment and the keyring.
pub async fn load_db_key(pool: &SqlitePool) -> Result<Option<String>, String> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM mm_secrets WHERE name = ?")
        .bind(DB_KEY_NAME)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(value.filter(|v| !v.trim().is_empty()))
}

/// Store the AI key in the encrypted database.
pub async fn store_db_key(pool: &SqlitePool, key: &str) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO mm_secrets (name, value, updated_at) VALUES (?, ?, ?)
         ON CONFLICT(name) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(DB_KEY_NAME)
    .bind(key)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove the database-held key. The environment variable, if set, becomes the source again.
pub async fn delete_db_key(pool: &SqlitePool) -> Result<(), String> {
    sqlx::query("DELETE FROM mm_secrets WHERE name = ?")
        .bind(DB_KEY_NAME)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Resolve the AI key: the encrypted database first, then the environment, then the OS keyring. The second value
/// is the source label shown to an operator (`database`, `environment`, `credential store`).
pub async fn resolve_key(pool: &SqlitePool) -> Result<Option<(String, &'static str)>, String> {
    if let Some(key) = load_db_key(pool).await? {
        return Ok(Some((key.trim().to_string(), "database")));
    }
    load_key()
}

pub fn load_key() -> Result<Option<(String, &'static str)>, String> {
    if let Ok(k) = std::env::var(KEY_ENV) {
        if !k.trim().is_empty() {
            return Ok(Some((k.trim().to_string(), "environment")));
        }
    }
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).map_err(|e| format!("OS credential store unavailable: {e}"))?;
    match entry.get_password() {
        Ok(k) => Ok(Some((k, "credential store"))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("OS credential store unavailable: {e}")),
    }
}

pub fn store_key(key: &str) -> Result<(), String> {
    if std::env::var(KEY_ENV).map_or(false, |v| !v.trim().is_empty()) {
        return Err(format!("{KEY_ENV} is set and takes precedence; unset it to store a key in the credential store."));
    }
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .and_then(|e| e.set_password(key))
        .map_err(|e| format!("Could not store the key in the OS credential store: {e}. On WSL without a Secret Service, set {KEY_ENV} instead."))
}

pub fn delete_key() {
    if let Ok(e) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT) {
        let _ = e.delete_credential();
    }
}

// ------------------------------------------------------------------ the gate

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Mode {
    /// Data leaves this computer.
    pub is_cloud: bool,
    pub include_sensitive: bool,
}

/// May a model be used right now, and under which privacy mode? Checked before every call.
pub fn check_gate(config: &AiConfig, consent: Option<&CloudConsent>, has_key: bool) -> Result<Mode, String> {
    check_gate_for(config, consent, has_key, Locale::En)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateBlock {
    Off,
    Invalid,
    NeedsConsent,
    NeedsKey,
}

pub fn gate_block(config: &AiConfig, consent: Option<&CloudConsent>, has_key: bool) -> Option<GateBlock> {
    if config.provider == "none" {
        return Some(GateBlock::Off);
    }
    if validate_config(config).is_err() {
        return Some(GateBlock::Invalid);
    }
    if config.provider == BUILTIN || is_local_url(&config.base_url) {
        return None;
    }
    if consent.filter(|c| c.version == CLOUD_CONSENT_VERSION).is_none() {
        return Some(GateBlock::NeedsConsent);
    }
    if config.provider == "anthropic" && !has_key {
        return Some(GateBlock::NeedsKey);
    }
    None
}

pub fn check_gate_for(config: &AiConfig, consent: Option<&CloudConsent>, has_key: bool, locale: Locale) -> Result<Mode, String> {
    if config.provider == "none" {
        return Err(locale.pick("AI is turned off. Choose a provider on the AI page.", "هوش مصنوعی خاموش است. در صفحه هوش مصنوعی یک ارائه‌دهنده انتخاب کنید.").into());
    }
    validate_config_for(config, locale)?;
    if config.provider == BUILTIN {
        return Ok(Mode { is_cloud: false, include_sensitive: config.local_include_sensitive });
    }
    if is_local_url(&config.base_url) {
        return Ok(Mode { is_cloud: false, include_sensitive: config.local_include_sensitive });
    }
    let consent = consent
        .filter(|c| c.version == CLOUD_CONSENT_VERSION)
        .ok_or(locale.pick(
            "This provider is outside your computer. Read and accept the cloud notice on the AI page first.",
            "این ارائه‌دهنده بیرون از رایانه شماست. ابتدا اطلاعیه ابری را در صفحه هوش مصنوعی بخوانید و بپذیرید.",
        ))?;
    if config.provider == "anthropic" && !has_key {
        return Err(locale.pick("Add the provider's API key on the AI page first.", "ابتدا کلید API ارائه‌دهنده را در صفحه هوش مصنوعی اضافه کنید.").into());
    }
    Ok(Mode { is_cloud: true, include_sensitive: consent.include_sensitive })
}
