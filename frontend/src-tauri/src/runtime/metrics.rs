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
    histograms: BTreeMap<(String, Labels), Histogram>,
}

#[derive(Default, Clone)]
struct Histogram {
    /// Non-cumulative counts for the finite buckets. The `+Inf` count is the histogram's total `count`.
    buckets: Vec<u64>,
    sum: f64,
    count: u64,
}

/// Upper bounds in seconds shared by every histogram. They span a fast reply (tens of milliseconds) through the
/// longest model timeout (1600 s), so one table serves both latency and job-duration series.
const HISTOGRAM_BUCKETS: [f64; 15] = [0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 1600.0];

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

/// Record one observation in a histogram. Values are seconds; negative samples are clamped to zero.
pub fn observe(name: &str, labels_in: &[(&str, &str)], value: f64) {
    let value = value.max(0.0);
    let key = (name.to_string(), labels(labels_in));
    if let Ok(mut registry) = registry().lock() {
        let histogram = registry
            .histograms
            .entry(key)
            .or_insert_with(|| Histogram { buckets: vec![0; HISTOGRAM_BUCKETS.len()], ..Default::default() });
        histogram.count += 1;
        histogram.sum += value;
        if let Some(index) = HISTOGRAM_BUCKETS.iter().position(|bound| value <= *bound) {
            histogram.buckets[index] += 1;
        }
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

/// Time from receiving an update to its first successful Telegram call.
pub fn observe_telegram_first_response(bot: &str, seconds: f64) {
    observe("matchwise_telegram_first_response_seconds", &[("bot", bot)], seconds);
}

/// Time from receiving a button press to its successful answer.
pub fn observe_telegram_button_answer(bot: &str, seconds: f64) {
    observe("matchwise_telegram_button_answer_seconds", &[("bot", bot)], seconds);
}

/// An update from a person that ended without a single successful reply.
pub fn inc_telegram_silent_update(bot: &str) {
    inc("matchwise_telegram_silent_updates_total", &[("bot", bot)]);
}

/// The same callback data from the same chat within ten seconds of an earlier press.
pub fn inc_telegram_repeat_press(bot: &str) {
    inc("matchwise_telegram_repeat_presses_total", &[("bot", bot)]);
}

pub fn inc_telegram_menu_tap(bot: &str, blocked_relay: bool) {
    inc("matchwise_telegram_bottom_menu_taps_total", &[("bot", bot)]);
    if blocked_relay {
        inc("matchwise_telegram_menu_relay_blocks_total", &[("bot", bot)]);
    }
}

pub fn inc_telegram_menu_icon_fallback(bot: &str) {
    inc("matchwise_telegram_menu_icon_fallbacks_total", &[("bot", bot)]);
}

pub fn inc_telegram_person_update(bot: &str) {
    inc("matchwise_telegram_person_updates_total", &[("bot", bot)]);
}

pub fn inc_telegram_stale_callback(kind: &'static str) {
    inc("matchwise_telegram_stale_callback_total", &[("kind", kind)]);
}

pub fn inc_telegram_user_error(kind: &'static str) {
    inc("matchwise_telegram_user_error_total", &[("kind", kind)]);
}

pub fn inc_telegram_outcome_unknown() {
    inc("matchwise_telegram_outcome_unknown_total", &[]);
}

/// How long a staff job took, by kind. Wired in when the job runner ships; the series exists now so a dashboard
/// can be built against it.
pub fn observe_telegram_job_duration(bot: &str, kind: &str, seconds: f64) {
    observe("matchwise_telegram_job_duration_seconds", &[("bot", bot), ("kind", kind)], seconds);
}

/// A staff job reaching a terminal state, by kind and outcome.
pub fn inc_telegram_job_outcome(bot: &str, kind: &str, outcome: &str) {
    inc("matchwise_telegram_job_outcomes_total", &[("bot", bot), ("kind", kind), ("outcome", outcome)]);
}

/// One attempt to edit a status message: `sent`, `coalesced`, `unchanged` or `rate_limited`.
pub fn inc_telegram_status_edit(bot: &str, outcome: &str) {
    inc("matchwise_telegram_status_edits_total", &[("bot", bot), ("outcome", outcome)]);
}

/// A registration abandoned or declined, labelled by the step the person had reached.
pub fn inc_registration_exit(bot: &str, step: &str) {
    inc("matchwise_registration_exits_total", &[("bot", bot), ("step", step)]);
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
        registry.histograms.clear();
    }
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn series(name: &str, labels: &Labels) -> String {
    if labels.is_empty() {
        return name.to_string();
    }
    format!("{name}{}", label_series(labels))
}

fn label_series(labels: &Labels) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let inner = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{inner}}}")
}

fn bucket_series(labels: &Labels, le: f64) -> String {
    let mut all = labels.clone();
    all.push(("le".to_string(), format_bound(le)));
    all.sort();
    label_series(&all)
}

fn format_bound(bound: f64) -> String {
    if bound.is_infinite() {
        "+Inf".to_string()
    } else {
        // `{}` never uses scientific notation for these bounds, so the label stays stable across scrapes.
        format!("{bound}")
    }
}

/// The counter portion of the exposition. Every named series is emitted whether or not it has fired yet, so a
/// dashboard never sees a missing series.
fn counter_text() -> String {
    const COUNTERS: [(&str, &str); 15] = [
        ("matchwise_agent_runs_total", "Agent runs finished, by status and stop reason"),
        ("matchwise_model_calls_total", "Model calls, by outcome"),
        ("matchwise_registrations_total", "Self-registrations, by event"),
        ("matchwise_invariant_violations_total", "Invariant violations detected, by kind"),
        ("matchwise_auto_pauses_total", "Automatic pauses, by reason"),
        ("matchwise_alerts_total", "Operator alerts sent, by key class"),
        ("matchwise_telegram_silent_updates_total", "Updates from a person that produced no successful reply, by bot"),
        ("matchwise_telegram_repeat_presses_total", "Repeated button presses within ten seconds, by bot"),
        ("matchwise_telegram_person_updates_total", "Claimed updates from a person, by bot"),
        ("matchwise_telegram_stale_callback_total", "Stale callback recoveries, by kind"),
        ("matchwise_telegram_user_error_total", "Final Telegram handler errors, by kind"),
        ("matchwise_telegram_outcome_unknown_total", "Telegram writes whose outcome could not be confirmed"),
        ("matchwise_telegram_job_outcomes_total", "Staff jobs finished, by bot, kind and outcome"),
        ("matchwise_telegram_status_edits_total", "Status-message edits, by bot and outcome"),
        ("matchwise_registration_exits_total", "Registrations abandoned or declined, by bot and step"),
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
                "matchwise_telegram_silent_updates_total" | "matchwise_telegram_repeat_presses_total" | "matchwise_telegram_person_updates_total" => vec![("bot", "none")],
                "matchwise_telegram_stale_callback_total" | "matchwise_telegram_user_error_total" => vec![("kind", "none")],
                "matchwise_telegram_outcome_unknown_total" => vec![],
                "matchwise_telegram_job_outcomes_total" => vec![("bot", "none"), ("kind", "none"), ("outcome", "none")],
                "matchwise_telegram_status_edits_total" => vec![("bot", "none"), ("outcome", "none")],
                "matchwise_registration_exits_total" => vec![("bot", "none"), ("step", "none")],
                _ => vec![("key", "none")],
            };
            text.push_str(&format!("{} 0\n", series(name, &labels(&zero))));
        }
    }
    text
}

fn histogram_body(name: &str, labels: &Labels, histogram: &Histogram) -> String {
    let mut text = String::new();
    let mut cumulative = 0u64;
    for (index, bound) in HISTOGRAM_BUCKETS.iter().enumerate() {
        cumulative += histogram.buckets.get(index).copied().unwrap_or(0);
        text.push_str(&format!("{name}_bucket{} {cumulative}\n", bucket_series(labels, *bound)));
    }
    text.push_str(&format!("{name}_bucket{} {}\n", bucket_series(labels, f64::INFINITY), histogram.count));
    text.push_str(&format!("{name}_sum{} {}\n", label_series(labels), histogram.sum));
    text.push_str(&format!("{name}_count{} {}\n", label_series(labels), histogram.count));
    text
}

/// The histogram portion of the exposition. Every named histogram is emitted even before its first observation.
fn histogram_text() -> String {
    const HISTOGRAMS: [(&str, &str); 3] = [
        ("matchwise_telegram_first_response_seconds", "Seconds from an update to its first successful Telegram call, by bot"),
        ("matchwise_telegram_button_answer_seconds", "Seconds from a button press to its successful answer, by bot"),
        ("matchwise_telegram_job_duration_seconds", "Staff job duration in seconds, by bot and kind"),
    ];
    let snapshot = registry()
        .lock()
        .map(|registry| registry.histograms.clone())
        .unwrap_or_default();
    let mut text = String::new();
    for (name, help) in HISTOGRAMS {
        text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
        let mut emitted = false;
        for ((series_name, labels), histogram) in &snapshot {
            if series_name == name {
                text.push_str(&histogram_body(name, labels, histogram));
                emitted = true;
            }
        }
        if !emitted {
            let empty = Histogram { buckets: vec![0; HISTOGRAM_BUCKETS.len()], ..Default::default() };
            let placeholder = match name {
                "matchwise_telegram_job_duration_seconds" => labels(&[("bot", "none"), ("kind", "none")]),
                _ => labels(&[("bot", "none")]),
            };
            text.push_str(&histogram_body(name, &placeholder, &empty));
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
    text.push_str(&histogram_text());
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
            "matchwise_telegram_silent_updates_total",
            "matchwise_telegram_repeat_presses_total",
            "matchwise_telegram_job_outcomes_total",
            "matchwise_telegram_status_edits_total",
            "matchwise_registration_exits_total",
            "matchwise_telegram_first_response_seconds",
            "matchwise_telegram_button_answer_seconds",
            "matchwise_telegram_job_duration_seconds",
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
    fn telegram_series_carry_the_bot_label_and_histograms_are_cumulative() {
        observe_telegram_first_response("test-bot", 0.42);
        observe_telegram_first_response("test-bot", 2.5);
        observe_telegram_button_answer("test-bot", 0.08);
        observe_telegram_job_duration("test-bot", "ai_analysis", 95.0);
        inc_telegram_silent_update("test-bot");
        inc_telegram_repeat_press("test-bot");
        inc_telegram_job_outcome("test-bot", "ai_analysis", "succeeded");
        inc_telegram_status_edit("test-bot", "sent");
        inc_registration_exit("test-bot", "collecting");

        let counters = counter_text();
        assert!(counters.contains("matchwise_telegram_silent_updates_total{bot=\"test-bot\"} 1"), "{counters}");
        assert!(counters.contains("matchwise_telegram_repeat_presses_total{bot=\"test-bot\"} 1"), "{counters}");
        assert!(
            counters.contains("matchwise_telegram_job_outcomes_total{bot=\"test-bot\",kind=\"ai_analysis\",outcome=\"succeeded\"} 1"),
            "{counters}"
        );
        assert!(counters.contains("matchwise_telegram_status_edits_total{bot=\"test-bot\",outcome=\"sent\"} 1"), "{counters}");
        assert!(counters.contains("matchwise_registration_exits_total{bot=\"test-bot\",step=\"collecting\"} 1"), "{counters}");

        let histograms = histogram_text();
        // Two samples: one at or below 0.5 s, both at or below 3 s, so the buckets are cumulative.
        assert!(
            histograms.contains("matchwise_telegram_first_response_seconds_bucket{bot=\"test-bot\",le=\"0.5\"} 1"),
            "{histograms}"
        );
        assert!(
            histograms.contains("matchwise_telegram_first_response_seconds_bucket{bot=\"test-bot\",le=\"3\"} 2"),
            "{histograms}"
        );
        assert!(
            histograms.contains("matchwise_telegram_first_response_seconds_bucket{bot=\"test-bot\",le=\"+Inf\"} 2"),
            "{histograms}"
        );
        assert!(histograms.contains("matchwise_telegram_first_response_seconds_count{bot=\"test-bot\"} 2"), "{histograms}");
        assert!(histograms.contains("matchwise_telegram_button_answer_seconds_count{bot=\"test-bot\"} 1"), "{histograms}");
        assert!(
            histograms.contains("matchwise_telegram_job_duration_seconds_count{bot=\"test-bot\",kind=\"ai_analysis\"} 1"),
            "{histograms}"
        );
        // Every non-comment line still parses as `series value`.
        for line in histograms.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let (series, value) = line.rsplit_once(' ').unwrap();
            assert!(!series.is_empty());
            assert!(value.parse::<f64>().is_ok(), "bad value in {line:?}");
        }
    }

    #[test]
    fn alert_class_drops_only_a_date_suffix() {
        assert_eq!(alert_class("digest:2026-12-09"), "digest");
        assert_eq!(alert_class("auto_pause:spend"), "auto_pause:spend");
        assert_eq!(alert_class("circuit_open"), "circuit_open");
    }
}
