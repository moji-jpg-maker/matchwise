//! `matchwise ctl`: a small blocking client for the loopback admin API.
//!
//! Reads `admin_addr` and the token file from the same configuration the daemon uses. Exit codes: 0 ok, 1 a
//! connection or HTTP error, 2 a usage error, 3 the token was missing or rejected.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use super::config;

pub enum Command {
    Status,
    Pause { reason: String },
    Resume,
    Reload,
    Spend,
    Intake,
    Runs { limit: u32 },
    Veto { run_id: i64 },
}

pub struct Options {
    pub config: Option<PathBuf>,
    pub json: bool,
    pub command: Command,
}

const EXIT_OK: i32 = 0;
const EXIT_ERROR: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_UNAUTHORIZED: i32 = 3;

pub fn run(options: Options) -> i32 {
    let env = config::env_from_process();
    let loaded = config::load(options.config.as_deref(), &env);
    if let Some(issue) = loaded.errors().next() {
        eprintln!("matchwise ctl: {}", issue.message);
        return EXIT_ERROR;
    }
    let config = loaded.config;
    let token = match std::fs::read_to_string(&config.server.admin_token_file) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => {
            eprintln!("matchwise ctl: the admin token file is missing or empty; the admin API is disabled");
            return EXIT_UNAUTHORIZED;
        }
    };
    let base = format!("http://{}", config.server.admin_addr);
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("matchwise ctl: {error}");
            return EXIT_ERROR;
        }
    };

    let (method, path, body) = match &options.command {
        Command::Status => (reqwest::Method::GET, "/v1/status".to_string(), None),
        Command::Pause { reason } => {
            if !super::ops::valid_reason(reason) {
                eprintln!("matchwise ctl: --reason must match ^[a-z0-9_]{{1,40}}$");
                return EXIT_USAGE;
            }
            (reqwest::Method::POST, "/v1/pause".to_string(), Some(serde_json::json!({"reason": reason})))
        }
        Command::Resume => (reqwest::Method::POST, "/v1/resume".to_string(), None),
        Command::Reload => (reqwest::Method::POST, "/v1/reload".to_string(), None),
        Command::Spend => (reqwest::Method::GET, "/v1/spend".to_string(), None),
        Command::Intake => (reqwest::Method::GET, "/v1/intake".to_string(), None),
        Command::Runs { limit } => {
            if *limit == 0 || *limit > 200 {
                eprintln!("matchwise ctl: --limit must be between 1 and 200");
                return EXIT_USAGE;
            }
            (reqwest::Method::GET, format!("/v1/runs?limit={limit}"), None)
        }
        Command::Veto { run_id } => (reqwest::Method::POST, format!("/v1/veto/{run_id}"), None),
    };

    let mut request = client.request(method, format!("{base}{path}")).bearer_auth(&token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            eprintln!("matchwise ctl: could not reach the daemon at {}: {error}", config.server.admin_addr);
            return EXIT_ERROR;
        }
    };
    let status = response.status();
    let text = response.text().unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        eprintln!("matchwise ctl: the admin token was rejected");
        return EXIT_UNAUTHORIZED;
    }
    if !status.is_success() {
        eprintln!("matchwise ctl: {} {}", status.as_u16(), text.trim());
        return EXIT_ERROR;
    }
    if options.json {
        println!("{text}");
    } else {
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => print_readable(&value),
            Err(_) => println!("{text}"),
        }
    }
    EXIT_OK
}

fn print_readable(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let rendered = match value {
                    Value::String(text) => text.clone(),
                    Value::Null => "none".to_string(),
                    other => other.to_string(),
                };
                println!("{key}: {rendered}");
            }
        }
        Value::Array(items) => {
            for item in items {
                println!("{item}");
            }
        }
        other => println!("{other}"),
    }
}
