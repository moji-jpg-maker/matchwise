//! A small Prometheus registry for the headless daemon.
//!
//! Counters live in process memory and reset on restart; gauges are read from the database on every scrape, so a
//! restart never invents a queue depth or a spend figure. Labels are always fixed words or values the schema
//! constrains: no profile ids, no free text.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use sqlx::SqlitePool;

use super::{circuit, spend};
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::ORG;
use crate::telegram::repo;

type Labels = Vec<(String, String)>;

#[derive(Default)]
struct Registry {
    counters: BTreeMap<(String, Labels), u64>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn labels(pairs: &[(&str, &str)]) -> Labels {
    let mut pairs: Labels = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    pairs.sort();
    pairs
}

/// Add one to a counter. `labels` are sorted so the same series always maps to one entry.
pub fn inc(name: &str, labels_in: &[(&str, &str)]) {
    let key = (name.to_string(), labels(labels_in));
    if let Ok(mut registry) = registry().lock() {
        *registry.counters.entry(key).or_insert(0) += 1;
    }
}

pub fn inc_agent_run(status: &str, reason: &str) {
    inc("matchwise_agent_runs_total", &[("status", status), ("reason", reason)]);
}

pub fn inc_model_call(outcome: &str) {
    inc("matchwise_model_calls_total", &[("outcome", outcome)]);
}

pub fn inc_registration(event: &str) {
    inc("matchwise_registrations_total", &[("event", event)]);
}

pub fn inc_invariant(kind: &str) {
    inc("matchwise_invariant_violations_total", &[("kind", kind)]);
}

pub fn inc_auto_pause(reason: &str) {
    inc("matchwise_auto_pauses_total", &[("reason", reason)]);
}

/// Record an alert. The label drops a trailing `:YYYY-MM-DD` so a daily digest is one series, not one per day.
pub fn inc_alert(key: &str) {
    inc("matchwise_alerts_total", &[("key", alert_class(key))]);
}

pub fn alert_class(key: &str) -> &str {
    if let Some((head, tail)) = key.rsplit_once(':') {
        if tail.len() == 10 && tail.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return head;
        }
    }
    key
}

/// Reset every counter. Only tests use this; production resets by restarting.
#[cfg(test)]
pub fn reset() {
    if let Ok(mut registry) = registry().lock() {
        registry.counters.clear();
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn series(name: &str, labels: &Labels) -> String {
    if labels.is_empty() {
        return name.to_string();
    }
    let inner = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{name}{{{inner}}}")
}

/// The counter portion of the exposition. Every named series is emitted whether or not it has fired yet, so a
/// dashboard never sees a missing series.
fn counter_text() -> String {
    const COUNTERS: [(&str, &str); 6] = [
        ("matchwise_agent_runs_total", "Agent runs finished, by status and stop reason"),
        ("matchwise_model_calls_total", "Model calls, by outcome"),
        ("matchwise_registrations_total", "Self-registrations, by event"),
        ("matchwise_invariant_violations_total", "Invariant violations detected, by kind"),
        ("matchwise_auto_pauses_total", "Automatic pauses, by reason"),
        ("matchwise_alerts_total", "Operator alerts sent, by key class"),
    ];
    let snapshot = registry()
        .lock()
        .map(|registry| registry.counters.clone())
        .unwrap_or_default();
    let mut text = String::new();
    for (name, help) in COUNTERS {
        text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} counter\n"));
        let mut emitted = false;
        for ((series_name, labels), value) in &snapshot {
            if series_name == name {
                text.push_str(&format!("{} {value}\n", series(name, labels)));
                emitted = true;
            }
        }
        if !emitted {
            // A zero sample keeps the series present before the first event.
            let zero = match name {
                "matchwise_agent_runs_total" => vec![("reason", "none"), ("status", "none")],
                "matchwise_model_calls_total" => vec![("outcome", "none")],
                "matchwise_registrations_total" => vec![("event", "none")],
                "matchwise_invariant_violations_total" => vec![("kind", "none")],
                "matchwise_auto_pauses_total" => vec![("reason", "none")],
                _ => vec![("key", "none")],
            };
            text.push_str(&format!("{} 0\n", series(name, &labels(&zero))));
        }
    }
    text
}

fn gauge(text: &mut String, name: &str, help: &str, value: f64) {
    text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"));
}

/// The whole exposition except the Telegram series, which the listener appends from the supervisor status.
pub async fn render(pool: &SqlitePool) -> String {
    let mut text = counter_text();
    let now = chrono::Utc::now().timestamp();

    let queue_depth: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE org_id = ?")
        .bind(ORG)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let paused = AutonomyRepo::load_policy(pool).await.map(|p| p.paused).unwrap_or(false);
    let spend = spend::spend_usd_24h(pool, now).await.unwrap_or(0.0);
    let circuit_open = circuit::is_open(pool, now).await;
    let suspended = repo::get_meta(pool, "registration_suspended_until")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|until| until > now);

    gauge(&mut text, "matchwise_queue_depth", "Profiles waiting in the agent work queue", queue_depth as f64);
    gauge(&mut text, "matchwise_spend_usd_estimate", "Estimated model spend over the rolling 24 hours, USD", spend);
    gauge(&mut text, "matchwise_agent_paused", "1 when the agent is paused", u8::from(paused) as f64);
    gauge(&mut text, "matchwise_circuit_open", "1 when the model circuit breaker is open", u8::from(circuit_open) as f64);
    gauge(&mut text, "matchwise_registration_suspended", "1 when self-registration is suspended", u8::from(suspended) as f64);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exposition_has_every_named_series() {
        reset();
        inc_agent_run("idle", "idle");
        inc_model_call("ok");
        inc_registration("started");
        inc_invariant("duplicate_outbound");
        inc_auto_pause("spend");
        inc_alert("digest:2026-12-09");
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let text = render(&pool).await;
        for name in [
            "matchwise_agent_runs_total",
            "matchwise_model_calls_total",
            "matchwise_registrations_total",
            "matchwise_invariant_violations_total",
            "matchwise_auto_pauses_total",
            "matchwise_alerts_total",
            "matchwise_queue_depth",
            "matchwise_spend_usd_estimate",
            "matchwise_agent_paused",
            "matchwise_circuit_open",
            "matchwise_registration_suspended",
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "missing help for {name}");
            assert!(text.contains(&format!("# TYPE {name} ")), "missing type for {name}");
        }
        assert!(text.contains("matchwise_alerts_total{key=\"digest\"} 1"), "{text}");
        assert!(text.contains("matchwise_agent_runs_total{reason=\"idle\",status=\"idle\"} 1"), "{text}");
        // An empty usage table must report a plain zero, never `-0`.
        assert!(text.contains("matchwise_spend_usd_estimate 0\n"), "{text}");
        // Every non-comment line is `name{labels} value` or `name value`.
        for line in text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let (series, value) = line.rsplit_once(' ').unwrap();
            assert!(!series.is_empty());
            assert!(value.parse::<f64>().is_ok(), "bad value in {line:?}");
        }
        reset();
    }

    #[test]
    fn alert_class_drops_only_a_date_suffix() {
        assert_eq!(alert_class("digest:2026-12-09"), "digest");
        assert_eq!(alert_class("auto_pause:spend"), "auto_pause:spend");
        assert_eq!(alert_class("circuit_open"), "circuit_open");
    }
}
