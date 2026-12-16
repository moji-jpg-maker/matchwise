//! `matchwise doctor`: can this host run unattended right now, and if not, why not?
//!
//! The shallow checks are local and read-only: the configuration parses, the database opens with the available
//! key, the stored autonomy policy parses, and the data directory has room. `--deep` adds the questions only the
//! network can answer: does the model accept a one-token completion, does the bot token work, can the admin chat
//! receive a message, and is the host clock close enough to the providers' clocks for token windows to line up.
//!
//! Doctor never creates a database, never runs migrations and never writes to the database. A missing file is a
//! failure with the command that fixes it, not something to paper over by starting a second, empty installation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::config::{self, Severity, DEFAULT_CONFIG_PATH};

/// Below this the daemon has no room for logs, backups and a growing database.
pub const DEFAULT_DISK_MIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// A clock this far from a provider's `Date` header breaks short-lived tokens and rate windows.
pub const CLOCK_SKEW_LIMIT_SECS: i64 = 60;

const DB_KEY_ENV: &str = "MATCHWISE_DB_KEY";
const HTTP_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|check| check.status == Status::Fail)
    }

    pub fn count(&self, status: Status) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == status)
            .count()
    }

    pub fn check(&self, name: &str) -> Option<&Check> {
        self.checks.iter().find(|check| check.name == name)
    }

    /// A stable, plain-text report. Nothing here carries a secret: details name variables, never values.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("matchwise doctor\n");
        for check in &self.checks {
            out.push_str(&format!(
                "  [{:<4}] {:<16} {}\n",
                check.status.label(),
                check.name,
                check.detail
            ));
        }
        out.push_str(&format!(
            "\nResult: {} ok, {} warning{}, {} failed\n",
            self.count(Status::Ok),
            self.count(Status::Warn),
            if self.count(Status::Warn) == 1 {
                ""
            } else {
                "s"
            },
            self.count(Status::Fail),
        ));
        out
    }
}

/// Everything `run` reads, passed in rather than pulled from the process so tests stay deterministic.
pub struct DoctorOptions {
    pub config: Option<PathBuf>,
    pub deep: bool,
    pub env: BTreeMap<String, String>,
    /// Wall clock used for the skew check.
    pub now: DateTime<Utc>,
    pub disk_min_bytes: u64,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            config: None,
            deep: false,
            env: config::env_from_process(),
            now: Utc::now(),
            disk_min_bytes: DEFAULT_DISK_MIN_BYTES,
        }
    }
}

fn issue_text(issue: &config::ConfigIssue) -> String {
    format!("{}: {}", issue.code, issue.message)
}

pub async fn run(options: &DoctorOptions) -> Report {
    let start = Instant::now();
    let loaded = config::load(options.config.as_deref(), &options.env);
    let runtime = &loaded.config;

    let mut issues = loaded.issues.clone();
    issues.extend(runtime.validate(&options.env));
    let errors: Vec<&config::ConfigIssue> =
        issues.iter().filter(|issue| issue.is_error()).collect();
    let warnings: Vec<&config::ConfigIssue> = issues
        .iter()
        .filter(|issue| issue.severity == Severity::Warning)
        .collect();

    let mut checks = Vec::new();

    let source = match &loaded.path {
        Some(path) => path.display().to_string(),
        None => format!("built-in defaults (no {DEFAULT_CONFIG_PATH})"),
    };
    checks.push(Check {
        name: "config",
        status: if errors.is_empty() {
            Status::Ok
        } else {
            Status::Fail
        },
        detail: if errors.is_empty() {
            format!("{source}; level {}", runtime.autonomy.level)
        } else {
            errors
                .iter()
                .map(|issue| issue_text(issue))
                .collect::<Vec<_>>()
                .join("; ")
        },
    });
    if !warnings.is_empty() {
        checks.push(Check {
            name: "config.warnings",
            status: Status::Warn,
            detail: warnings
                .iter()
                .map(|issue| issue_text(issue))
                .collect::<Vec<_>>()
                .join("; "),
        });
    }

    checks.extend(check_database(runtime, &options.env).await);
    checks.push(check_disk(&runtime.server.data_dir, options.disk_min_bytes));
    checks.extend(check_staff(runtime, &options.env));

    if options.deep && errors.is_empty() {
        let net = probe_network(runtime, &options.env).await;
        checks.extend(net.checks);
        checks.push(check_clock(
            net.clock.map(|(date, sampled)| {
                date + chrono::Duration::from_std(sampled.elapsed()).unwrap_or_default()
            }),
            options.now + chrono::Duration::from_std(start.elapsed()).unwrap_or_default(),
        ));
    } else if options.deep {
        checks.push(Check {
            name: "network",
            status: Status::Warn,
            detail: "skipped: fix the configuration errors first".into(),
        });
    }

    Report { checks }
}

/// Run the checks against the process environment and print the report. The exit code is 0 unless something failed.
pub fn run_cli(config_path: Option<&Path>, deep: bool) -> i32 {
    let options = DoctorOptions {
        config: config_path.map(Path::to_path_buf),
        deep,
        ..DoctorOptions::default()
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("matchwise doctor: could not start the runtime: {error}");
            return 1;
        }
    };
    let report = runtime.block_on(run(&options));
    print!("{}", report.render());
    if report.has_failures() {
        1
    } else {
        0
    }
}

// ------------------------------------------------------------------ local checks

fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn check_database(
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> Vec<Check> {
    let path = runtime.database_path();
    if !path.exists() {
        return vec![Check {
            name: "database",
            status: Status::Fail,
            detail: format!(
                "database not found at {}; run `matchwise provision` first",
                path.display()
            ),
        }];
    }
    if crate::database::encryption::is_plaintext_sqlite(&path).unwrap_or(false) {
        return vec![Check {
            name: "database",
            status: Status::Fail,
            detail: format!(
                "{} is still plaintext; start the desktop app or `matchwise provision` once to encrypt it",
                path.display()
            ),
        }];
    }

    let supplied = env
        .get(DB_KEY_ENV)
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let file = path.parent().map(config::db_key_file)?;
            std::fs::read_to_string(file)
                .ok()
                .map(|text| text.trim().to_lowercase())
                .filter(|text| !text.is_empty())
        });
    if let Some(key) = &supplied {
        if !valid_key(key) {
            return vec![Check {
                name: "database",
                status: Status::Fail,
                detail: format!("{DB_KEY_ENV} must be exactly 64 hexadecimal characters"),
            }];
        }
    }
    let key = match supplied
        .map(Ok)
        .unwrap_or_else(|| crate::database::encryption::database_key(false))
    {
        Ok(key) => key,
        Err(detail) => {
            return vec![Check {
                name: "database",
                status: Status::Fail,
                detail,
            }]
        }
    };
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .read_only(true)
        .create_if_missing(false)
        .pragma("key", crate::database::encryption::key_pragma_value(&key));
    let pool = match sqlx::SqlitePool::connect_with(options).await {
        Ok(pool) => pool,
        Err(error) => {
            return vec![Check {
                name: "database",
                status: Status::Fail,
                detail: format!("{} could not be opened: {error}", path.display()),
            }]
        }
    };

    let result = async {
        sqlx::query_scalar::<_, i64>("SELECT 1")
            .fetch_one(&pool)
            .await
            .map_err(|error| format!("the database does not answer: {error}"))?;
        let migrations: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = 1")
                .fetch_one(&pool)
                .await
                .map_err(|error| format!("the migration table is unreadable: {error}"))?;
        if migrations == 0 {
            return Err("no applied migrations; run `matchwise provision`".to_string());
        }
        let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool)
            .await
            .map_err(|error| format!("the stored autonomy policy does not parse: {error}"))?;
        policy
            .validate()
            .map_err(|error| format!("the stored autonomy policy is invalid: {error}"))?;
        let overrides: Vec<String> = sqlx::query_scalar("SELECT key FROM mm_settings_overrides ORDER BY key")
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
        let key_source = crate::ai::settings::resolve_key(&pool)
            .await
            .ok()
            .flatten()
            .map(|(_, source)| source)
            .unwrap_or("none");
        use matchmaking_core::autonomy::{AiGate, Step, StepMode};
        let template_warn = matches!(crate::mm::autonomy::ai_gate(&pool).await, Ok(AiGate::Open))
            && (policy.paused || policy.mode_of(Step::AcceptExtraction) != StepMode::Auto);
        Ok((format!(
            "{} opens; {migrations} migrations; policy v{} level {:?}{}",
            path.display(),
            policy.version,
            policy.level,
            if policy.paused { " (paused)" } else { "" }
        ), overrides, key_source, template_warn))
    }
    .await;
    let _ = pool.close().await;

    match result {
        Ok((detail, overrides, key_source, template_warn)) => {
            let mut checks = vec![
            Check {
            name: "database",
            status: Status::Ok,
            detail,
            },
            Check {
                name: "settings",
                status: Status::Ok,
                detail: format!(
                    "overrides: {}; AI key: {}",
                    if overrides.is_empty() { "none".to_string() } else { overrides.join(", ") },
                    key_source
                ),
            },
            ];
            if template_warn {
                checks.push(Check {
                    name: "candidate template AI",
                    status: Status::Warn,
                    detail: "AI is enabled but AcceptExtraction is not automatic; candidates will still be asked to fill suggested answers.".into(),
                });
            }
            checks
        }
        Err(detail) => vec![Check {
            name: "database",
            status: Status::Fail,
            detail,
        }],
    }
}

fn check_disk(data_dir: &Path, minimum: u64) -> Check {
    check_disk_inner(data_dir, minimum)
}

/// The staff bot and the people who may run it. Local only: `--deep` asks Telegram and sends a test message.
fn check_staff(runtime: &config::RuntimeConfig, env: &BTreeMap<String, String>) -> Vec<Check> {
    let mut checks = Vec::new();
    match runtime.telegram_staff_token(env) {
        Ok(None) => checks.push(Check {
            name: "staff",
            status: Status::Warn,
            detail: format!("disabled: no token in ${} and [staff].token_file is empty", runtime.staff.token_env),
        }),
        Ok(Some(token)) => {
            let well_formed = config::valid_bot_token(&token);
            let same_as_candidate = runtime
                .telegram_token(env)
                .ok()
                .flatten()
                .is_some_and(|candidate| candidate == token);
            let detail = if !well_formed {
                "the staff token is not shaped like <digits>:<secret>".to_string()
            } else if same_as_candidate {
                "the staff token is identical to the candidate token".to_string()
            } else {
                "staff token present and well-formed".to_string()
            };
            checks.push(Check {
                name: "staff",
                status: if well_formed && !same_as_candidate { Status::Ok } else { Status::Fail },
                detail,
            });
        }
        Err(error) => checks.push(Check {
            name: "staff",
            status: Status::Fail,
            detail: error,
        }),
    }

    let members = runtime.resolved_staff_members(env);
    let owners: Vec<_> = members
        .iter()
        .filter(|m| m.role == crate::staff::access::Role::Owner)
        .collect();
    let from_admin = owners.iter().any(|m| m.name.as_deref() == Some("admin"));
    checks.push(Check {
        name: "owners",
        status: if owners.is_empty() { Status::Warn } else { Status::Ok },
        detail: format!(
            "{} owner(s), {} member(s){}",
            owners.len(),
            members.len(),
            if from_admin { "; owner comes from [telegram].admin_chat_id" } else { "" }
        ),
    });
    checks
}

fn check_disk_inner(data_dir: &Path, minimum: u64) -> Check {
    let probe = nearest_existing_ancestor(data_dir);
    match available_space_for(&probe) {
        Some((mount, available)) => {
            let enough = available >= minimum;
            Check {
                name: "disk",
                status: if enough { Status::Ok } else { Status::Fail },
                detail: format!(
                    "{} on {} has {} free; at least {} needed",
                    probe.display(),
                    mount.display(),
                    human_bytes(available),
                    human_bytes(minimum)
                ),
            }
        }
        None => Check {
            name: "disk",
            status: Status::Fail,
            detail: format!(
                "could not find the filesystem holding {}",
                data_dir.display()
            ),
        },
    }
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.exists() {
            return candidate.to_path_buf();
        }
        current = candidate.parent();
    }
    PathBuf::from("/")
}

/// The disk with the longest mount point that is a prefix of `path`, so `/var/lib` wins over `/`.
fn available_space_for(path: &Path) -> Option<(PathBuf, u64)> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut best: Option<(PathBuf, u64)> = None;
    for disk in disks.iter() {
        let mount = disk.mount_point();
        if !path.starts_with(mount) {
            continue;
        }
        if best
            .as_ref()
            .is_some_and(|(current, _)| current.as_os_str().len() >= mount.as_os_str().len())
        {
            continue;
        }
        best = Some((mount.to_path_buf(), disk.available_space()));
    }
    best
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

// ------------------------------------------------------------------ network checks

struct Answer {
    status: u16,
    body: Value,
    date: Option<ClockSample>,
}

type ClockSample = (DateTime<Utc>, Instant);

struct NetworkChecks {
    checks: Vec<Check>,
    clock: Option<ClockSample>,
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(&str, String)],
) -> Result<Answer, String> {
    let mut request = client.post(url).json(body);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    let status = response.status().as_u16();
    let date = response
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| DateTime::parse_from_rfc2822(text).ok())
        .map(|parsed| (parsed.with_timezone(&Utc), Instant::now()));
    let text = response
        .text()
        .await
        .map_err(|error| error.without_url().to_string())?;
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(Answer { status, body, date })
}

async fn probe_network(
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> NetworkChecks {
    let client = match client() {
        Ok(client) => client,
        Err(error) => {
            return NetworkChecks {
                checks: vec![Check {
                    name: "network",
                    status: Status::Fail,
                    detail: format!("could not build an HTTP client: {error}"),
                }],
                clock: None,
            }
        }
    };

    let model = probe_model(&client, runtime, env).await;
    let mut clock = model.1;
    let mut checks = vec![model.0];

    let telegram = probe_telegram(&client, runtime, env).await;
    if clock.is_none() {
        clock = telegram.1;
    }
    checks.extend(telegram.0);

    let admin = probe_admin_chat(&client, runtime, env).await;
    if clock.is_none() {
        clock = admin.1;
    }
    checks.extend(admin.0);

    let staff = probe_staff(&client, runtime, env).await;
    if clock.is_none() {
        clock = staff.1;
    }
    checks.extend(staff.0);

    NetworkChecks { checks, clock }
}

/// The staff bot's deep check: `getMe` succeeds, the token differs from the candidate's, and each owner receives
/// a test message. A disabled staff bot is reported as a warning, not a failure.
async fn probe_staff(
    client: &reqwest::Client,
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> (Vec<Check>, Option<ClockSample>) {
    let token = match runtime.telegram_staff_token(env) {
        Ok(Some(token)) => token,
        Ok(None) => {
            return (
                vec![Check { name: "staff.deep", status: Status::Warn, detail: "skipped: staff bot disabled".into() }],
                None,
            )
        }
        Err(error) => return (vec![Check { name: "staff.deep", status: Status::Fail, detail: error }], None),
    };
    let base = runtime.staff.api_base.trim_end_matches('/');

    // getMe
    let url = format!("{base}/bot{token}/getMe");
    let answer = post_json(client, &url, &json!({}), &[]).await;
    let mut clock = None;
    match answer {
        Ok(answer) => {
            clock = answer.date;
            if !telegram_ok(&answer) || answer.body.pointer("/result/id").and_then(Value::as_i64).is_none() {
                let detail = answer.body.get("description").and_then(Value::as_str).unwrap_or("unknown error");
                return (
                    vec![Check { name: "staff.deep", status: Status::Fail, detail: format!("getMe failed: {}", redact(detail, Some(&token))) }],
                    clock,
                );
            }
        }
        Err(error) => {
            return (
                vec![Check { name: "staff.deep", status: Status::Fail, detail: format!("{base} could not be reached: {}", redact(&error, Some(&token))) }],
                None,
            )
        }
    }

    // A test message to each owner.
    let owners: Vec<i64> = runtime
        .resolved_staff_members(env)
        .into_iter()
        .filter(|m| m.role == crate::staff::access::Role::Owner)
        .map(|m| m.chat_id)
        .collect();
    if owners.is_empty() {
        return (
            vec![Check { name: "staff.deep", status: Status::Warn, detail: "getMe ok; no owner to message".into() }],
            clock,
        );
    }
    let mut delivered = 0;
    let mut failed = 0;
    for chat in &owners {
        let url = format!("{base}/bot{token}/sendMessage");
        let body = json!({
            "chat_id": chat,
            "text": "Matchwise doctor: this chat is registered as a staff owner.",
            "disable_web_page_preview": true
        });
        match post_json(client, &url, &body, &[]).await {
            Ok(answer) if telegram_ok(&answer) && answer.body.pointer("/result/message_id").and_then(Value::as_i64).is_some() => delivered += 1,
            _ => failed += 1,
        }
    }
    let status = if failed == 0 { Status::Ok } else if delivered > 0 { Status::Warn } else { Status::Fail };
    (
        vec![Check {
            name: "staff.deep",
            status,
            detail: format!("getMe ok; test message delivered to {delivered}/{}, {failed} failed", owners.len()),
        }],
        clock,
    )
}

async fn probe_model(
    client: &reqwest::Client,
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> (Check, Option<ClockSample>) {
    let provider = runtime.ai.provider.as_str();
    let model = runtime.ai.model.trim();
    let base = runtime.ai.base_url.trim_end_matches('/');
    let key = runtime.api_key(env);

    let (url, body, headers) = match provider {
        "none" | "builtin" => {
            return (
                Check {
                    name: "model",
                    status: Status::Warn,
                    detail: format!("skipped: provider {provider:?} does not need a network model"),
                },
                None,
            )
        }
        "ollama" => (
            format!("{base}/api/chat"),
            json!({
                "model": model,
                "messages": [{"role": "user", "content": "Reply with OK."}],
                "stream": false,
                "options": {"temperature": 0, "num_predict": 16}
            }),
            vec![],
        ),
        "anthropic" => (
            format!("{base}/v1/messages"),
            json!({
                "model": model,
                "max_tokens": 64,
                "temperature": 0,
                "messages": [{"role": "user", "content": "Reply with OK."}]
            }),
            vec![
                ("x-api-key", key.clone().unwrap_or_default()),
                ("anthropic-version", "2023-06-01".to_string()),
            ],
        ),
        _ => {
            let mut headers = vec![];
            if let Some(key) = &key {
                headers.push(("Authorization", format!("Bearer {key}")));
            }
            (
                format!("{base}/chat/completions"),
                json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "Reply with OK."}],
                    // Reasoning models spend this budget on their reasoning before writing content.
                    "max_tokens": 64,
                    "temperature": 0
                }),
                headers,
            )
        }
    };

    match post_json(client, &url, &body, &headers).await {
        Ok(answer) => {
            let date = answer.date;
            let (status, detail) = match answer.status {
                200..=299
                    if completion_text(provider, &answer.body)
                        .is_some() =>
                {
                    (
                        Status::Ok,
                        format!("{provider} answered with HTTP {} ({model})", answer.status),
                    )
                }
                200..=299 => (Status::Fail, "provider returned no completion text".into()),
                401 | 403 => (
                    Status::Fail,
                    format!(
                        "{provider} rejected the API key with HTTP {}",
                        answer.status
                    ),
                ),
                429 => (
                    Status::Fail,
                    format!("{provider} rate-limited the check with HTTP 429; try again later"),
                ),
                other => (Status::Fail, format!("{provider} answered HTTP {other}")),
            };
            (
                Check {
                    name: "model",
                    status,
                    detail,
                },
                date,
            )
        }
        Err(error) => (
            Check {
                name: "model",
                status: Status::Fail,
                detail: format!(
                    "{url} could not be reached: {}",
                    redact(&error, key.as_deref())
                ),
            },
            None,
        ),
    }
}

async fn probe_telegram(
    client: &reqwest::Client,
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> (Vec<Check>, Option<ClockSample>) {
    match runtime.telegram_token(env) {
        Ok(None) => (
            vec![Check {
                name: "telegram",
                status: Status::Warn,
                detail: format!(
                    "skipped: no bot token in ${} and [telegram].token_file is empty",
                    runtime.telegram.token_env
                ),
            }],
            None,
        ),
        Err(error) => (
            vec![Check {
                name: "telegram",
                status: Status::Fail,
                detail: error,
            }],
            None,
        ),
        Ok(Some(token)) => {
            let base = runtime.telegram.api_base.trim_end_matches('/');
            let url = format!("{base}/bot{token}/getMe");
            let answer = post_json(client, &url, &json!({}), &[]).await;
            match answer {
                Ok(answer) => {
                    let date = answer.date;
                    if telegram_ok(&answer)
                        && answer
                            .body
                            .pointer("/result/id")
                            .and_then(Value::as_i64)
                            .is_some()
                    {
                        let username = answer
                            .body
                            .pointer("/result/username")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        (
                            vec![Check {
                                name: "telegram",
                                status: Status::Ok,
                                detail: format!("getMe answered as @{username}"),
                            }],
                            date,
                        )
                    } else {
                        let code = answer
                            .body
                            .get("error_code")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let description = answer
                            .body
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("HTTP {}", answer.status));
                        (
                            vec![Check {
                                name: "telegram",
                                status: Status::Fail,
                                detail: format!(
                                    "getMe failed ({code}): {}",
                                    redact(&description, Some(&token))
                                ),
                            }],
                            date,
                        )
                    }
                }
                Err(error) => (
                    vec![Check {
                        name: "telegram",
                        status: Status::Fail,
                        detail: format!(
                            "{base} could not be reached: {}",
                            redact(&error, Some(&token))
                        ),
                    }],
                    None,
                ),
            }
        }
    }
}

async fn probe_admin_chat(
    client: &reqwest::Client,
    runtime: &config::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> (Vec<Check>, Option<ClockSample>) {
    let chat_id = runtime.telegram.admin_chat_id;
    if chat_id == 0 {
        return (
            vec![Check {
                name: "admin_chat",
                status: Status::Warn,
                detail: "skipped: [telegram].admin_chat_id is 0, so alerts have nowhere to go"
                    .into(),
            }],
            None,
        );
    }
    let token = match runtime.telegram_token(env) {
        Ok(Some(token)) => token,
        _ => {
            return (
                vec![Check {
                    name: "admin_chat",
                    status: Status::Warn,
                    detail: "skipped: no bot token".into(),
                }],
                None,
            )
        }
    };

    let base = runtime.telegram.api_base.trim_end_matches('/');
    let url = format!("{base}/bot{token}/sendMessage");
    let body = json!({
        "chat_id": chat_id,
        "text": "Matchwise doctor: this chat will receive operational alerts.",
        "disable_web_page_preview": true
    });
    match post_json(client, &url, &body, &[]).await {
        Ok(answer) => {
            let date = answer.date;
            if telegram_ok(&answer)
                && answer
                    .body
                    .pointer("/result/message_id")
                    .and_then(Value::as_i64)
                    .is_some()
            {
                (
                    vec![Check {
                        name: "admin_chat",
                        status: Status::Ok,
                        detail: format!("a message reached chat {chat_id}"),
                    }],
                    date,
                )
            } else {
                let description = answer
                    .body
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                (
                    vec![Check {
                        name: "admin_chat",
                        status: Status::Fail,
                        detail: format!(
                            "chat {chat_id} refused the message: {}",
                            redact(description, Some(&token))
                        ),
                    }],
                    date,
                )
            }
        }
        Err(error) => (
            vec![Check {
                name: "admin_chat",
                status: Status::Fail,
                detail: format!(
                    "{} could not be reached: {}",
                    runtime.telegram.api_base,
                    redact(&error, Some(&token))
                ),
            }],
            None,
        ),
    }
}

fn check_clock(remote: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Check {
    match remote {
        Some(remote) => {
            let skew = (now - remote).num_seconds().abs();
            Check {
                name: "clock",
                status: if skew < CLOCK_SKEW_LIMIT_SECS {
                    Status::Ok
                } else {
                    Status::Fail
                },
                detail: if skew < CLOCK_SKEW_LIMIT_SECS {
                    format!("{skew}s from the provider's Date header")
                } else {
                    format!(
                        "{skew}s from the provider's Date header; the limit is {CLOCK_SKEW_LIMIT_SECS}s (check NTP)"
                    )
                },
            }
        }
        None => Check {
            name: "clock",
            status: Status::Warn,
            detail: "could not verify: no provider answered with a Date header".into(),
        },
    }
}

/// The text the provider produced. A reasoning model that spent the whole probe budget thinking still proves the
/// endpoint, key and model work, so its `reasoning_content` counts as an answer.
fn completion_text<'a>(provider: &str, body: &'a Value) -> Option<&'a str> {
    let pointer = match provider {
        "ollama" => "/message/content",
        "anthropic" => "/content/0/text",
        _ => "/choices/0/message/content",
    };
    body.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| body.pointer("/choices/0/message/reasoning_content").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
}

fn telegram_ok(answer: &Answer) -> bool {
    (200..300).contains(&answer.status)
        && answer.body.get("ok").and_then(Value::as_bool) == Some(true)
}

fn redact(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "<redacted>"),
        _ => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds_off: i64) -> Check {
        check_clock(
            Some(Utc::now() - chrono::Duration::seconds(seconds_off)),
            Utc::now(),
        )
    }

    #[test]
    fn a_small_clock_difference_passes_and_a_large_one_fails() {
        assert_eq!(at(5).status, Status::Ok);
        assert_eq!(at(-30).status, Status::Ok);
        assert_eq!(at(CLOCK_SKEW_LIMIT_SECS + 1).status, Status::Fail);
        assert_eq!(at(-600).status, Status::Fail);
        assert_eq!(check_clock(None, Utc::now()).status, Status::Warn);
    }

    #[test]
    fn bytes_are_rendered_for_people() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(DEFAULT_DISK_MIN_BYTES), "2.0 GiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn the_nearest_existing_ancestor_is_used_for_a_missing_data_dir() {
        let ancestor = nearest_existing_ancestor(Path::new("/definitely/not/here/matchwise"));
        assert!(ancestor.exists(), "{}", ancestor.display());
        assert!(Path::new("/definitely/not/here/matchwise").starts_with(&ancestor));
    }

    #[test]
    fn a_report_names_every_check_and_sums_them() {
        let report = Report {
            checks: vec![
                Check {
                    name: "config",
                    status: Status::Ok,
                    detail: "fine".into(),
                },
                Check {
                    name: "disk",
                    status: Status::Warn,
                    detail: "tight".into(),
                },
                Check {
                    name: "model",
                    status: Status::Fail,
                    detail: "down".into(),
                },
            ],
        };
        assert!(report.has_failures());
        let text = report.render();
        assert!(text.contains("[ok  ] config"), "{text}");
        assert!(text.contains("[warn] disk"), "{text}");
        assert!(text.contains("[fail] model"), "{text}");
        assert!(text.contains("Result: 1 ok, 1 warning, 1 failed"), "{text}");
    }

    #[test]
    fn secrets_never_survive_a_failure_message() {
        assert_eq!(
            redact("POST bot123:secret failed", Some("123:secret")),
            "POST bot<redacted> failed"
        );
        assert_eq!(redact("plain", None), "plain");
    }
}
