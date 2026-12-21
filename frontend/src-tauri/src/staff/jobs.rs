//! Durable staff jobs: the slow actions (AI analysis, agent runs, find matches, exports, document parsing and the
//! ops doctor) run here instead of inside the update loop, so one slow action never freezes the whole staff bot.
//!
//! A handler enqueues a row in `mm_staff_jobs` and returns a [`Reply::JobStatus`] at once; the runner claims the row,
//! reports stages through the bot's [`StatusPump`] (one message edited in place), and finishes it. Cancellation drops
//! the in-flight future at a safe point, transient errors retry a bounded number of times, and a hard deadline ends a
//! stuck job as `timed_out`. On restart, running jobs are re-queued, except an interrupted agent run, which is failed
//! so its actions are never applied twice.
//!
//! Nothing here stores profile text: a job payload holds only ids and the operator's locale, and error details go to
//! the row and the log, never to the chat.

use matchmaking_core::Locale;
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::render::{self, failure, Failure};
use crate::telegram::api::{perform, TelegramApi};
use crate::telegram::status::{StatusKey, StatusPump};
use crate::telegram::types::{button, Keyboard, Reply};

/// The kinds of work that run as a durable job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    AiAnalysis,
    AgentRun,
    FindMatches,
    Export,
    OpsDoctor,
    BatchParse,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::AiAnalysis => "ai_analysis",
            JobKind::AgentRun => "agent_run",
            JobKind::FindMatches => "find_matches",
            JobKind::Export => "export",
            JobKind::OpsDoctor => "ops_doctor",
            JobKind::BatchParse => "batch_parse",
        }
    }

    pub fn parse(s: &str) -> Option<JobKind> {
        Some(match s {
            "ai_analysis" => JobKind::AiAnalysis,
            "agent_run" => JobKind::AgentRun,
            "find_matches" => JobKind::FindMatches,
            "export" => JobKind::Export,
            "ops_doctor" => JobKind::OpsDoctor,
            "batch_parse" => JobKind::BatchParse,
            _ => return None,
        })
    }

    /// A job that calls the model. At most one of these runs at a time.
    pub fn is_ai(self) -> bool {
        matches!(self, JobKind::AiAnalysis | JobKind::AgentRun)
    }

    /// Whether the chat may stop this job. The ops doctor is quick and read-only, so it is not offered a Cancel.
    pub fn cancelable(self) -> bool {
        !matches!(self, JobKind::OpsDoctor)
    }

    fn hard_deadline(self, config: &JobRunnerConfig) -> Duration {
        if self.is_ai() {
            config.ai_deadline
        } else {
            config.other_deadline
        }
    }

    /// After this long the heartbeat adds "taking longer than usual". Model calls and agent runs get more room
    /// than the quick actions.
    fn soft_threshold(self, config: &JobRunnerConfig) -> Duration {
        match self {
            JobKind::AiAnalysis => config.soft_ai,
            JobKind::AgentRun => config.soft_agent,
            _ => config.soft_other,
        }
    }
}

/// What a handler asks the runner to do.
#[derive(Debug, Clone)]
pub struct JobSpec {
    pub kind: JobKind,
    pub chat_id: i64,
    pub locale: Locale,
    pub payload: Value,
    /// `kind`, the target and the chat. A second press while the job is active re-shows it instead of starting one.
    pub dedupe_key: String,
    /// The first line the status message shows, e.g. "Step 1 of 2: Asking the AI model…".
    pub initial_text: String,
}

/// One job row.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub chat_id: i64,
    pub kind: JobKind,
    pub status: String,
    pub payload: Value,
    pub stage: Option<String>,
    message_keyboard: Option<String>,
    pub message_id: Option<i64>,
    pub attempts: i64,
    pub cancel_requested: bool,
    pub dedupe_key: Option<String>,
}

/// Runner tuning. The defaults are the plan's starting values; tests shrink the delays.
#[derive(Debug, Clone)]
pub struct JobRunnerConfig {
    pub max_concurrent: usize,
    /// Delays before each automatic retry. Length + 1 is the total attempt budget.
    pub retry_delays: Vec<Duration>,
    pub ai_deadline: Duration,
    pub other_deadline: Duration,
    /// Per-kind "taking longer than usual" thresholds.
    pub soft_ai: Duration,
    pub soft_agent: Duration,
    pub soft_other: Duration,
    pub tick: Duration,
    /// After this long a job shows a "still working" heartbeat.
    pub long_wait_after: Duration,
    /// How often the heartbeat is refreshed (never more often than this).
    pub long_wait_every: Duration,
}

impl Default for JobRunnerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            retry_delays: vec![Duration::from_secs(10), Duration::from_secs(30)],
            ai_deadline: Duration::from_secs(1600),
            other_deadline: Duration::from_secs(120),
            soft_ai: Duration::from_secs(120),
            soft_agent: Duration::from_secs(300),
            soft_other: Duration::from_secs(30),
            tick: Duration::from_millis(500),
            long_wait_after: Duration::from_secs(30),
            long_wait_every: Duration::from_secs(15),
        }
    }
}

/// The runner. Shared by the staff bot's update loop (to enqueue and control jobs) and its background task.
pub struct JobRunner {
    pool: SqlitePool,
    api: Arc<dyn TelegramApi>,
    pump: Option<StatusPump>,
    config: JobRunnerConfig,
    running: Mutex<HashMap<i64, JobKind>>,
    cancels: Mutex<HashMap<i64, CancellationToken>>,
    notify: tokio::sync::Notify,
    lifetime: CancellationToken,
}

impl JobRunner {
    /// Build a runner without a background task. Tests drive it with [`JobRunner::run_pending`].
    pub fn manual(
        pool: SqlitePool,
        api: Arc<dyn TelegramApi>,
        pump: Option<StatusPump>,
        config: JobRunnerConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            api,
            pump,
            config,
            running: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            notify: tokio::sync::Notify::new(),
            lifetime: CancellationToken::new(),
        })
    }

    /// Build a runner and spawn its background task. Running jobs are recovered first.
    pub fn spawn(
        pool: SqlitePool,
        api: Arc<dyn TelegramApi>,
        pump: Option<StatusPump>,
        config: JobRunnerConfig,
        lifetime: CancellationToken,
    ) -> Arc<Self> {
        let runner = Arc::new(Self {
            pool,
            api,
            pump,
            config,
            running: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            notify: tokio::sync::Notify::new(),
            lifetime,
        });
        let task = runner.clone();
        tokio::spawn(async move { task.run_loop().await });
        runner
    }

    async fn run_loop(self: Arc<Self>) {
        let _ = recover(&self.pool).await;
        self.restore_messages().await;
        loop {
            tokio::select! {
                _ = self.lifetime.cancelled() => break,
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(self.config.tick) => {}
            }
            self.pump_once().await;
        }
    }

    pub(crate) async fn restore_messages(&self) {
        let Some(pump) = &self.pump else { return };
        let rows = match sqlx::query("SELECT * FROM mm_staff_jobs WHERE message_dirty=1 AND (batch_prefix IS NULL OR message_id IS NULL) ORDER BY id")
            .fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(error) => {
                log::warn!("could not restore staff job messages: {error}");
                return;
            }
        };
        for job in rows.iter().filter_map(row_to_job) {
            publish(pump, &job);
        }
    }

    fn ai_running(&self) -> bool {
        self.running
            .lock()
            .map(|r| r.values().any(|k| k.is_ai()))
            .unwrap_or(false)
    }

    /// Fill the free slots with queued jobs.
    async fn pump_once(self: &Arc<Self>) {
        loop {
            let running_count = self.running.lock().map(|r| r.len()).unwrap_or(0);
            if running_count >= self.config.max_concurrent {
                break;
            }
            let ai_running = self.ai_running();
            let Some(job) = claim_next(&self.pool, ai_running).await else {
                break;
            };
            self.start_job(job).await;
        }
    }

    async fn start_job(self: &Arc<Self>, job: Job) {
        let cancel = CancellationToken::new();
        if let Ok(mut r) = self.running.lock() {
            r.insert(job.id, job.kind);
        }
        if let Ok(mut c) = self.cancels.lock() {
            c.insert(job.id, cancel.clone());
        }
        let runner = self.clone();
        let id = job.id;
        tokio::spawn(async move {
            runner.execute(job, cancel).await;
            if let Ok(mut r) = runner.running.lock() {
                r.remove(&id);
            }
            if let Ok(mut c) = runner.cancels.lock() {
                c.remove(&id);
            }
            runner.notify.notify_one();
        });
    }

    /// Run every currently queued job to completion, one at a time, and return how many ran. Tests use this.
    pub async fn run_pending(self: &Arc<Self>) -> usize {
        let mut ran = 0;
        loop {
            let Some(job) = claim_next(&self.pool, false).await else {
                break;
            };
            let cancel = CancellationToken::new();
            if let Ok(mut c) = self.cancels.lock() {
                c.insert(job.id, cancel.clone());
            }
            self.execute(job.clone(), cancel).await;
            if let Ok(mut c) = self.cancels.lock() {
                c.remove(&job.id);
            }
            ran += 1;
        }
        ran
    }

    /// Enqueue a job, or re-show the active one with the same dedupe key.
    pub async fn enqueue(&self, mut spec: JobSpec) -> Result<Reply, String> {
        if let Value::Object(map) = &mut spec.payload {
            map.insert("locale".into(), json!(spec.locale.code()));
        }
        if let Some(existing) = active_by_dedupe(&self.pool, &spec.dedupe_key).await? {
            let text = existing
                .stage
                .clone()
                .unwrap_or_else(|| spec.initial_text.clone());
            let keyboard = control_keyboard(spec.locale, existing.id, existing.kind.cancelable());
            return Ok(Reply::JobStatus {
                chat_id: existing.chat_id,
                job_id: existing.id,
                text,
                keyboard,
            });
        }
        let id = insert_job(&self.pool, &spec).await?;
        self.notify.notify_one();
        let keyboard = control_keyboard(spec.locale, id, spec.kind.cancelable());
        Ok(Reply::JobStatus {
            chat_id: spec.chat_id,
            job_id: id,
            text: spec.initial_text,
            keyboard,
        })
    }

    /// Ask a job to stop. A queued job is cancelled outright; a running one is signalled and stops at its next safe
    /// point. Only the owning chat may cancel.
    pub async fn cancel(&self, chat_id: i64, job_id: i64) -> Result<(), String> {
        let job = get(&self.pool, job_id)
            .await?
            .ok_or_else(|| "no such job".to_string())?;
        if job.chat_id != chat_id {
            return Err("not your job".into());
        }
        if job.status == "queued" {
            let loc = locale_of(&job);
            let text = if job.kind == JobKind::AgentRun {
                render::job_cancelled_agent(loc)
            } else {
                render::job_cancelled(loc)
            };
            mark(&self.pool, job_id, "cancelled", Some(&text), None, None).await?;
            if let Some(pump) = &self.pump {
                pump.set(
                    StatusKey::Job(job_id),
                    chat_id,
                    job.message_id,
                    text,
                    None,
                    true,
                );
            }
            return Ok(());
        }
        request_cancel(&self.pool, job_id).await?;
        if let Some(token) = self
            .cancels
            .lock()
            .ok()
            .and_then(|m| m.get(&job_id).cloned())
        {
            token.cancel();
        }
        self.notify.notify_one();
        Ok(())
    }

    /// Put a failed or timed-out job back in the queue, keeping its status message. Returns the re-shown reply.
    pub async fn retry(&self, chat_id: i64, job_id: i64) -> Result<Option<Reply>, String> {
        let Some(job) = get(&self.pool, job_id).await? else {
            return Ok(None);
        };
        if job.chat_id != chat_id {
            return Err("not your job".into());
        }
        if !matches!(job.status.as_str(), "failed" | "timed_out" | "cancelled") {
            return Ok(None);
        }
        requeue(&self.pool, job_id, &render::job_restarted(locale_of(&job))).await?;
        self.notify.notify_one();
        let loc = locale_of(&job);
        let keyboard = control_keyboard(loc, job_id, job.kind.cancelable());
        let text = render::job_restarted(loc);
        Ok(Some(Reply::JobStatus {
            chat_id,
            job_id,
            text,
            keyboard,
        }))
    }

    async fn execute(self: &Arc<Self>, job: Job, cancel: CancellationToken) {
        let loc = locale_of(&job);
        let stages = Stages {
            pool: self.pool.clone(),
            pump: self.pump.clone(),
            job_id: job.id,
            chat_id: job.chat_id,
            message_id: job.message_id,
            loc,
        };
        if job.cancel_requested {
            self.finish_cancelled(&job, &stages).await;
            return;
        }
        let deadline = job.kind.hard_deadline(&self.config);
        let mut attempt = job.attempts.max(1);
        let max_attempts = self.config.retry_delays.len() as i64 + 1;
        loop {
            let mut work = Box::pin(execute_inner(&self.pool, self.api.as_ref(), &job, &stages));
            let started = tokio::time::Instant::now();
            let mut beat = tokio::time::interval(self.config.long_wait_every);
            let outcome = loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.finish_cancelled(&job, &stages).await;
                        return;
                    }
                    r = &mut work => break r,
                    _ = beat.tick() => {
                        let elapsed = started.elapsed();
                        if elapsed >= deadline {
                            self.finish_timeout(&job, &stages).await;
                            return;
                        }
                        if elapsed >= self.config.long_wait_after {
                            let taking_long = elapsed >= job.kind.soft_threshold(&self.config);
                            stages.show(render::job_still_working(loc, elapsed.as_secs(), taking_long), control_keyboard(loc, job.id, job.kind.cancelable())).await;
                        }
                    }
                }
            };
            match outcome {
                Ok(result) => {
                    self.finish_success(&job, &stages, result).await;
                    return;
                }
                Err(JobError::Permanent(category, detail)) => {
                    self.finish_failed(&job, &stages, category, detail, false)
                        .await;
                    return;
                }
                Err(JobError::Transient(detail)) => {
                    if attempt < max_attempts {
                        let delay = self.config.retry_delays[(attempt - 1).max(0) as usize];
                        attempt += 1;
                        let _ = bump_attempt(&self.pool, job.id).await;
                        stages.show(
                            render::job_retrying(loc, attempt, max_attempts),
                            control_keyboard(loc, job.id, job.kind.cancelable()),
                        ).await;
                        if tokio::time::timeout(delay, cancel.cancelled())
                            .await
                            .is_ok()
                        {
                            self.finish_cancelled(&job, &stages).await;
                            return;
                        }
                        continue;
                    }
                    self.finish_failed(&job, &stages, Failure::classify(&detail), detail, true)
                        .await;
                    return;
                }
            }
        }
    }

    async fn finish_success(&self, job: &Job, stages: &Stages, outcome: JobOutcome) {
        let keyboard_json = outcome.keyboard.as_ref().and_then(|keyboard| serde_json::to_string(keyboard).ok());
        let timestamp = now();
        if let Err(error) = sqlx::query(
            "UPDATE mm_staff_jobs SET status='succeeded', stage=?, message_keyboard=?, batch_prefix=?, finished_at=?, updated_at=? WHERE id=?"
        ).bind(&outcome.final_text).bind(keyboard_json).bind(&outcome.batch_prefix).bind(&timestamp).bind(&timestamp).bind(job.id).execute(&self.pool).await {
            log::warn!("could not record completion of staff job {}: {error}", job.id);
            return;
        }
        stages.finish(outcome.final_text.clone(), outcome.keyboard.clone());
        if let Some(prefix) = &outcome.batch_prefix {
            if let Some(message_id) = get(&self.pool, job.id).await.ok().flatten().and_then(|job| job.message_id) {
                let _ = crate::intake::repo::set_receipt_for_prefix(&self.pool, prefix, message_id)
                    .await;
            }
        }
        for reply in &outcome.extra {
            let _ = perform(self.api.as_ref(), reply).await;
        }
    }

    async fn finish_failed(
        &self,
        job: &Job,
        stages: &Stages,
        category: Failure,
        detail: String,
        retryable: bool,
    ) {
        let reference = crate::telegram::user_error::reference_id(job.id);
        let text = render::with_reference(stages.loc, failure(stages.loc, category), &reference);
        log::warn!("Staff job failed (ref {reference}, {})", category.as_str());
        let _ = mark(
            &self.pool,
            job.id,
            "failed",
            Some(&text),
            Some(category.as_str()),
            Some(&detail),
        )
        .await;
        let keyboard = retry_keyboard(stages.loc, job.id, retryable);
        stages.finish(text, keyboard);
    }

    async fn finish_timeout(&self, job: &Job, stages: &Stages) {
        let reference = crate::telegram::user_error::reference_id(job.id);
        let text = render::with_reference(stages.loc, failure(stages.loc, Failure::TimedOut), &reference);
        log::warn!("Staff job timed out (ref {reference})");
        let _ = mark(
            &self.pool,
            job.id,
            "timed_out",
            Some(&text),
            Some(Failure::TimedOut.as_str()),
            Some("hard deadline reached"),
        )
        .await;
        stages.finish(
            text,
            retry_keyboard(stages.loc, job.id, true),
        );
    }

    async fn finish_cancelled(&self, job: &Job, stages: &Stages) {
        let text = if job.kind == JobKind::AgentRun {
            render::job_cancelled_agent(stages.loc)
        } else {
            render::job_cancelled(stages.loc)
        };
        let _ = mark(&self.pool, job.id, "cancelled", Some(&text), None, None).await;
        stages.finish(text, None);
    }
}

/// Stage reporting for one job. With a pump, edits are paced and coalesced; without one (tests) they are skipped.
struct Stages {
    pool: SqlitePool,
    pump: Option<StatusPump>,
    job_id: i64,
    chat_id: i64,
    message_id: Option<i64>,
    loc: Locale,
}

impl Stages {
    async fn show(&self, text: String, keyboard: Option<Keyboard>) {
        if let Err(error) = sqlx::query("UPDATE mm_staff_jobs SET stage=?, updated_at=? WHERE id=? AND status='running'")
            .bind(&text).bind(now()).bind(self.job_id).execute(&self.pool).await {
            log::warn!("could not record stage for staff job {}: {error}", self.job_id);
        }
        if let Some(pump) = &self.pump {
            pump.set(
                StatusKey::Job(self.job_id),
                self.chat_id,
                self.message_id,
                text,
                keyboard,
                false,
            );
        }
    }

    fn finish(&self, text: String, keyboard: Option<Keyboard>) {
        if let Some(pump) = &self.pump {
            pump.set(
                StatusKey::Job(self.job_id),
                self.chat_id,
                self.message_id,
                text,
                keyboard,
                true,
            );
        }
    }
}

/// A finished job's result: the final status text, its buttons, extra replies to deliver, and the batch prefix whose
/// summary message this status message becomes.
struct JobOutcome {
    final_text: String,
    keyboard: Option<Keyboard>,
    extra: Vec<Reply>,
    batch_prefix: Option<String>,
}

impl JobOutcome {
    fn text(final_text: String) -> Self {
        Self {
            final_text,
            keyboard: None,
            extra: Vec::new(),
            batch_prefix: None,
        }
    }
}

enum JobError {
    /// Worth retrying: a network blip, a provider 5xx or 429, a Telegram network error.
    Transient(String),
    /// Not retried: validation, a closed gate, a pause, a budget limit, cancellation.
    Permanent(Failure, String),
}

impl From<String> for JobError {
    fn from(error: String) -> Self {
        classify_error(&error)
    }
}

/// Map a raw error to a retry decision and a plain-language category. The raw text is kept only for the row and log.
fn classify_error(error: &str) -> JobError {
    let e = error.to_ascii_lowercase();
    let permanent = e.contains("paused")
        || (e.contains("gate") && e.contains("closed"))
        || e.contains("budget")
        || e.contains("model_call_limit")
        || e.contains("turned off")
        || e.contains("no provider")
        || e.contains("api key")
        || e.contains("not configured");
    let transient = e.contains("429")
        || e.contains("500")
        || e.contains("502")
        || e.contains("503")
        || e.contains("504")
        || e.contains("network")
        || e.contains("connect")
        || e.contains("timed out")
        || e.contains("timeout")
        || e.contains("unavailable");
    if permanent {
        JobError::Permanent(Failure::classify(error), error.to_string())
    } else if transient {
        JobError::Transient(error.to_string())
    } else {
        JobError::Permanent(Failure::classify(error), error.to_string())
    }
}

async fn execute_inner(
    pool: &SqlitePool,
    api: &dyn TelegramApi,
    job: &Job,
    stages: &Stages,
) -> Result<JobOutcome, JobError> {
    let loc = stages.loc;
    match job.kind {
        JobKind::AiAnalysis => {
            let match_id = job
                .payload
                .get("match_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            stages.show(
                render::job_stage(loc, 1, 2, render::StageName::GatheringFacts),
                None,
            ).await;
            let view = crate::ai::commands::analyse_match(pool, &match_id, loc).await?;
            stages.show(
                render::job_stage(loc, 2, 2, render::StageName::Writing),
                None,
            ).await;
            let text = super::matches::analysis_text(&view, loc);
            Ok(JobOutcome::text(text))
        }
        JobKind::AgentRun => {
            let profile_id = job
                .payload
                .get("profile_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            stages.show(
                render::job_stage(loc, 1, 1, render::StageName::RunningAgent),
                None,
            ).await;
            let runs = crate::agent::commands::run_now(
                pool,
                Some(profile_id),
                None,
                Some(loc.code().to_string()),
            )
            .await
            .map_err(|e| classify_error(&e))?;
            Ok(JobOutcome::text(render::agent_started(loc, runs.len())))
        }
        JobKind::FindMatches => {
            let profile_id = job
                .payload
                .get("profile_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let rule_set_id = job
                .payload
                .get("rule_set_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            stages.show(
                render::job_stage(loc, 1, 2, render::StageName::Scoring),
                None,
            ).await;
            let replies =
                super::find_matches::run(pool, &profile_id, &rule_set_id, job.chat_id, loc).await;
            stages.show(
                render::job_stage(loc, 2, 2, render::StageName::Ranking),
                None,
            ).await;
            Ok(outcome_from_replies(loc, replies))
        }
        JobKind::Export => {
            let which = job
                .payload
                .get("which")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            stages.show(
                render::job_stage(loc, 1, 1, render::StageName::BuildingFile),
                None,
            ).await;
            let replies = super::export::send(pool, job.chat_id, &which, loc).await;
            let mut extra = Vec::new();
            let mut failed = None;
            for reply in replies {
                if let Reply::Document { .. } = reply {
                    extra.push(reply);
                } else if let Reply::Send { text, .. } = reply {
                    failed = Some(text);
                }
            }
            if let Some(text) = failed {
                return Err(JobError::Permanent(Failure::classify(&text), text));
            }
            Ok(JobOutcome {
                final_text: render::job_done(loc),
                keyboard: None,
                extra,
                batch_prefix: None,
            })
        }
        JobKind::OpsDoctor => {
            stages.show(
                render::job_stage(loc, 1, 1, render::StageName::RunningChecks),
                None,
            ).await;
            let text = super::ops::doctor_text(loc)
                .await
                .map_err(|e| JobError::Permanent(Failure::Internal, e))?;
            Ok(JobOutcome::text(text))
        }
        JobKind::BatchParse => batch_parse(pool, api, job, stages).await,
    }
}

/// Turn a handler's replies into one final status message when they carry a single message, else deliver them.
fn outcome_from_replies(loc: Locale, replies: Vec<Reply>) -> JobOutcome {
    let mut extra = Vec::new();
    let mut final_text = render::job_done(loc);
    let mut keyboard = None;
    for reply in replies {
        match reply {
            Reply::Send {
                text, keyboard: kb, ..
            } if keyboard.is_none() && extra.is_empty() => {
                final_text = text;
                keyboard = kb;
            }
            other => extra.push(other),
        }
    }
    JobOutcome {
        final_text,
        keyboard,
        extra,
        batch_prefix: None,
    }
}

async fn batch_parse(
    pool: &SqlitePool,
    api: &dyn TelegramApi,
    job: &Job,
    stages: &Stages,
) -> Result<JobOutcome, JobError> {
    use crate::intake::document::{self, DocError, MAX_DOCUMENT_BYTES};
    let loc = stages.loc;
    let file_id = job
        .payload
        .get("file_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let uid = job
        .payload
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let date = job.payload.get("date").and_then(Value::as_i64).unwrap_or(0);
    let kind_code = job
        .payload
        .get("doc_kind")
        .and_then(Value::as_str)
        .unwrap_or("txt");
    let kind = if kind_code == "json" {
        document::DocKind::Json
    } else {
        document::DocKind::Txt
    };

    stages.show(
        render::job_stage(loc, 1, 3, render::StageName::CheckingFile),
        None,
    ).await;
    let info = api
        .get_file(&file_id)
        .await
        .map_err(|e| JobError::Permanent(Failure::classify(&e.to_string()), e.to_string()))?;
    if info
        .file_size
        .is_some_and(|n| n > MAX_DOCUMENT_BYTES as i64)
    {
        return Err(JobError::Permanent(
            Failure::FileUnreadable,
            "the file is larger than 2 MB".into(),
        ));
    }
    let bytes = api
        .download_file(&info)
        .await
        .map_err(|e| classify_error(&e.to_string()))?;

    stages.show(
        render::job_stage(loc, 2, 3, render::StageName::ReadingEntries),
        None,
    ).await;
    let parsed = document::parse_document(kind, &bytes).map_err(|e| match e {
        DocError::TooLarge | DocError::NotUtf8 => {
            JobError::Permanent(Failure::FileUnreadable, e.to_string())
        }
        DocError::Invalid(message) => JobError::Permanent(Failure::FileUnreadable, message),
    })?;

    stages.show(
        render::job_stage(loc, 3, 3, render::StageName::BuildingProfiles),
        None,
    ).await;
    let report = document::enqueue_document(pool, job.chat_id, &uid, date, parsed)
        .await
        .map_err(|e| JobError::Permanent(Failure::Internal, e))?;
    let counts = crate::intake::repo::batch_counts(pool, &report.prefix)
        .await
        .unwrap_or_default();
    let handles = super::batch::batch_handles(pool, job.chat_id, &report.prefix, &counts).await;
    let text = crate::intake::receipt::batch_text(
        loc,
        crate::intake::receipt::BatchView::Report(&report),
        false,
    );
    let keyboard = crate::intake::receipt::batch_keyboard(loc, &handles);
    Ok(JobOutcome {
        final_text: text,
        keyboard,
        extra: Vec::new(),
        batch_prefix: Some(report.prefix),
    })
}

// ------------------------------------------------------------------ repo

pub(crate) fn publish(pump: &StatusPump, job: &Job) {
    let Some(text) = &job.stage else { return };
    let loc = locale_of(job);
    let final_ = !matches!(job.status.as_str(), "queued" | "running");
    let keyboard = status_keyboard(job, loc);
    pump.set(StatusKey::Job(job.id), job.chat_id, job.message_id, text.clone(), keyboard, final_);
}

fn status_keyboard(job: &Job, loc: Locale) -> Option<Keyboard> {
    match job.status.as_str() {
        "queued" | "running" => control_keyboard(loc, job.id, job.kind.cancelable()),
        "failed" | "timed_out" => retry_keyboard(loc, job.id, true),
        _ => job.message_keyboard.as_ref().and_then(|value| serde_json::from_str(value).ok()),
    }
}

fn locale_of(job: &Job) -> Locale {
    job.payload
        .get("locale")
        .and_then(Value::as_str)
        .map(Locale::parse_or_default)
        .unwrap_or(Locale::Fa)
}

fn control_keyboard(loc: Locale, job_id: i64, cancelable: bool) -> Option<Keyboard> {
    let mut row = vec![check_status_button(loc, job_id)];
    if cancelable {
        row.push(button(render::cancel_label(loc), format!("jb:c:{job_id}")));
    }
    Some(vec![row])
}

fn retry_keyboard(loc: Locale, job_id: i64, retryable: bool) -> Option<Keyboard> {
    let mut row = vec![check_status_button(loc, job_id)];
    if retryable {
        row.push(button(render::retry_label(loc), format!("jb:r:{job_id}")));
    }
    Some(vec![row])
}

fn check_status_button(loc: Locale, job_id: i64) -> crate::telegram::types::InlineButton {
    button(loc.pick("Check status", "بررسی وضعیت"), format!("jb:s:{job_id}"))
}

impl JobRunner {
    pub(super) async fn check_status(&self, chat_id: i64, id: i64) -> Result<Option<Reply>, String> {
        let Some(job) = get(&self.pool, id).await?.filter(|job| job.chat_id == chat_id) else { return Ok(None) };
        let keyboard = status_keyboard(&job, locale_of(&job));
        Ok(job.stage.map(|text| Reply::JobStatus { chat_id, job_id: id, text, keyboard }))
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn row_to_job(row: &sqlx::sqlite::SqliteRow) -> Option<Job> {
    let kind = JobKind::parse(&row.get::<String, _>("kind"))?;
    let payload: Option<String> = row.get("payload");
    Some(Job {
        id: row.get("id"),
        chat_id: row.get("chat_id"),
        kind,
        status: row.get("status"),
        payload: payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or(Value::Null),
        stage: row.get("stage"),
        message_keyboard: row.get("message_keyboard"),
        message_id: row.get("message_id"),
        attempts: row.get::<Option<i64>, _>("attempts").unwrap_or(0),
        cancel_requested: row.get::<Option<i64>, _>("cancel_requested").unwrap_or(0) != 0,
        dedupe_key: row.get("dedupe_key"),
    })
}

pub async fn get(pool: &SqlitePool, id: i64) -> Result<Option<Job>, String> {
    let row = sqlx::query("SELECT * FROM mm_staff_jobs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.as_ref().and_then(row_to_job))
}

async fn active_by_dedupe(pool: &SqlitePool, dedupe_key: &str) -> Result<Option<Job>, String> {
    let row = sqlx::query("SELECT * FROM mm_staff_jobs WHERE dedupe_key = ? AND status IN ('queued','running') ORDER BY id DESC LIMIT 1")
        .bind(dedupe_key)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.as_ref().and_then(row_to_job))
}

async fn insert_job(pool: &SqlitePool, spec: &JobSpec) -> Result<i64, String> {
    let now = now();
    sqlx::query_scalar(
        "INSERT INTO mm_staff_jobs (chat_id, kind, status, payload, dedupe_key, stage, attempts, cancel_requested, created_at, updated_at)
         VALUES (?, ?, 'queued', ?, ?, ?, 0, 0, ?, ?) RETURNING id",
    )
    .bind(spec.chat_id)
    .bind(spec.kind.as_str())
    .bind(spec.payload.to_string())
    .bind(&spec.dedupe_key)
    .bind(&spec.initial_text)
    .bind(&now)
    .bind(&now)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

/// Claim the next queued job not blocked by the AI rule. `ai_running` skips AI kinds when one already runs.
async fn claim_next(pool: &SqlitePool, ai_running: bool) -> Option<Job> {
    let rows =
        sqlx::query("SELECT * FROM mm_staff_jobs WHERE status = 'queued' ORDER BY id LIMIT 20")
            .fetch_all(pool)
            .await
            .ok()?;
    for row in rows {
        let Some(job) = row_to_job(&row) else {
            continue;
        };
        if ai_running && job.kind.is_ai() {
            continue;
        }
        let now = now();
        let updated = sqlx::query(
            "UPDATE mm_staff_jobs SET status='running', started_at=?, attempts=attempts+1, updated_at=? WHERE id=? AND status='queued'",
        )
        .bind(&now)
        .bind(&now)
        .bind(job.id)
        .execute(pool)
        .await
        .ok()?;
        if updated.rows_affected() == 1 {
            return get(pool, job.id).await.ok().flatten();
        }
    }
    None
}

async fn bump_attempt(pool: &SqlitePool, id: i64) -> Result<(), String> {
    sqlx::query("UPDATE mm_staff_jobs SET attempts = attempts + 1, updated_at = ? WHERE id = ?")
        .bind(now()).bind(id).execute(pool).await.map(|_| ()).map_err(|error| error.to_string())
}

async fn mark(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    stage: Option<&str>,
    category: Option<&str>,
    detail: Option<&str>,
) -> Result<(), String> {
    let now = now();
    sqlx::query(
        "UPDATE mm_staff_jobs SET status=?, stage=?, error_category=?, error_detail=?, finished_at=?, updated_at=? WHERE id=?",
    )
    .bind(status)
    .bind(stage)
    .bind(category)
    .bind(detail)
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub async fn set_message_id(pool: &SqlitePool, id: i64, message_id: i64) -> Result<(), String> {
    let prefix: Option<String> = sqlx::query_scalar(
        "UPDATE mm_staff_jobs SET message_id=?, updated_at=? WHERE id=? RETURNING batch_prefix"
    ).bind(message_id).bind(now()).bind(id).fetch_optional(pool).await.map_err(|error| error.to_string())?.flatten();
    if let Some(prefix) = prefix {
        crate::intake::repo::set_receipt_for_prefix(pool, &prefix, message_id).await?;
    }
    Ok(())
}

async fn request_cancel(pool: &SqlitePool, id: i64) -> Result<(), String> {
    sqlx::query("UPDATE mm_staff_jobs SET cancel_requested = 1, updated_at = ? WHERE id = ? AND status IN ('queued','running')")
        .bind(now())
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn requeue(pool: &SqlitePool, id: i64, stage: &str) -> Result<(), String> {
    sqlx::query(
        "UPDATE mm_staff_jobs SET status='queued', stage=?, attempts=0, cancel_requested=0, error_category=NULL, error_detail=NULL, \
         finished_at=NULL, started_at=NULL, updated_at=? WHERE id=?",
    )
    .bind(stage)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// On startup, re-queue jobs a crash left `running`. An interrupted agent run is failed instead, so its actions are
/// never applied twice.
pub async fn recover(pool: &SqlitePool) -> Result<usize, String> {
    let rows = sqlx::query("SELECT id, kind FROM mm_staff_jobs WHERE status = 'running'")
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    let mut count = 0;
    for row in rows {
        let id: i64 = row.get("id");
        let kind: String = row.get("kind");
        if kind == JobKind::AgentRun.as_str() {
            let _ = mark(
                pool,
                id,
                "failed",
                Some("Interrupted by a restart"),
                Some(Failure::Internal.as_str()),
                Some("interrupted by a restart"),
            )
            .await;
        } else {
            sqlx::query("UPDATE mm_staff_jobs SET status='queued', stage=?, cancel_requested=0, started_at=NULL, updated_at=? WHERE id=?")
                .bind("Restarted — resuming…")
                .bind(now())
                .bind(id)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        count += 1;
    }
    Ok(count)
}
