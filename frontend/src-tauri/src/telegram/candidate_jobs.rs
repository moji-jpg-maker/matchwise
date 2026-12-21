//! Durable, serial background extraction for candidate templates.

use super::{
    api::{perform, TelegramApi},
    registration, render,
    repo::{self, Link},
    status::{StatusKey, StatusPump},
};
use crate::{
    ai::{
        commands::prepare_for,
        service::{extract_profile_in_mode, ExtractionMode, Session},
    },
    mm::{autonomy, repository::MmRepository},
};
use matchmaking_core::autonomy::Actor;
use serde_json::json;
use sqlx::SqlitePool;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(120);

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(super) async fn store_note<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    profile_id: &str,
    text: &str,
) -> Result<(), String> {
    sqlx::query("INSERT INTO mm_intake_notes (profile_id, batch_id, note_text, label, created_at)
        VALUES (?, ?, ?, 'Template', datetime('now'))
        ON CONFLICT(profile_id) DO UPDATE SET batch_id=excluded.batch_id, note_text=excluded.note_text,
        label=excluded.label, created_at=excluded.created_at")
        .bind(profile_id).bind(format!("template:{profile_id}")).bind(text).execute(pool).await.map_err(err)?;
    Ok(())
}

pub(super) async fn used_template(pool: &SqlitePool, profile_id: &str) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mm_intake_notes WHERE profile_id=? AND label='Template')",
    )
    .bind(profile_id)
    .fetch_one(pool)
    .await
    .map_err(err)
}

pub(super) async fn enqueue(pool: &SqlitePool, link: &Link, read_count: usize, initial_field_count: usize) -> Result<i64, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO mm_candidate_jobs (chat_id, profile_id, status, read_count, created_at, updated_at)
        VALUES (?, ?, 'starting', ?, datetime('now'), datetime('now')) RETURNING id",
    )
    .bind(link.chat_id)
    .bind(&link.profile_id)
    .bind(read_count as i64)
    .fetch_one(&mut *tx)
    .await
    .map_err(err)?;
    sqlx::query(
        "INSERT INTO mm_telegram_state (chat_id, state, updated_at) VALUES (?, ?, datetime('now'))
        ON CONFLICT(chat_id) DO UPDATE SET state=excluded.state, updated_at=excluded.updated_at",
    )
    .bind(link.chat_id)
    .bind(json!({"flow":"template_ai","job":id,"initial_field_count":initial_field_count}).to_string())
    .execute(&mut *tx)
    .await
    .map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(id)
}

pub(super) async fn start(
    pool: &SqlitePool,
    id: i64,
    message_id: Option<i64>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE mm_candidate_jobs SET status='queued', message_id=?, updated_at=datetime('now')
        WHERE id=? AND status='starting'",
    )
    .bind(message_id)
    .bind(id)
    .execute(pool)
    .await
    .map_err(err)?;
    Ok(())
}

pub(super) async fn interrupt(pool: &SqlitePool, id: i64, outcome: &str) -> Result<bool, String> {
    let changed = sqlx::query("UPDATE mm_candidate_jobs SET status='done', outcome=?, progress=100, updated_at=datetime('now')
        WHERE id=? AND status!='done' AND (?='cancelled' OR updated_at < datetime('now', '-180 seconds'))")
        .bind(outcome).bind(id).bind(outcome).execute(pool).await.map_err(err)?;
    Ok(changed.rows_affected() == 1)
}

pub(super) async fn finished_outcome(pool: &SqlitePool, id: i64) -> Result<Option<String>, String> {
    sqlx::query_scalar("SELECT COALESCE(outcome, 'failed') FROM mm_candidate_jobs WHERE id=? AND status='done'")
        .bind(id).fetch_optional(pool).await.map_err(err)
}

pub(super) async fn recover(pool: &SqlitePool) -> Result<(), String> {
    sqlx::query(
        "UPDATE mm_candidate_jobs SET status='queued', progress=15, updated_at=datetime('now')
        WHERE status IN ('starting', 'running')",
    )
    .execute(pool)
    .await
    .map_err(err)?;
    Ok(())
}

async fn current(pool: &SqlitePool, link: &Link, id: i64) -> Result<bool, String> {
    Ok(repo::get_state(pool, link.chat_id)
        .await
        .map_err(err)?
        .is_some_and(|state| state["flow"] == "template_ai" && state["job"].as_i64() == Some(id)))
}

pub(super) async fn extract(
    pool: &SqlitePool,
    link: &Link,
    id: i64,
    session: &Session<'_>,
    progress: crate::ai::service::ProgressSink<'_>,
    applying: &(dyn Fn() + Sync),
) -> Result<(), String> {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let stored = super::engine::load_profile(pool, &link.profile_id).await?;
    let targets = registration::template_targets(&stored.profile, &reg);
    if targets.is_empty() || !current(pool, link, id).await? {
        return Ok(());
    }
    let view = extract_profile_in_mode(
        pool,
        Some(session),
        ExtractionMode::RulesAi,
        &link.profile_id,
        None,
        Some(targets),
        true,
        Actor::System,
        progress,
    )
    .await?;
    if view.llm_status != "ok" {
        return Err(format!("Model extraction: {}", view.llm_status));
    }
    if current(pool, link, id).await? {
        applying();
        autonomy::settle_intake(pool, &link.profile_id, view.run_id).await?;
        let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(pool).await.map_err(err)?;
        if policy.paused || policy.mode_of(matchmaking_core::autonomy::Step::AcceptExtraction) != matchmaking_core::autonomy::StepMode::Auto {
            return Err("Automatic acceptance is disabled".into());
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Job {
    id: i64,
    chat_id: i64,
    profile_id: String,
    message_id: Option<i64>,
    attempts: i64,
    read_count: i64,
}

pub(super) async fn run_next(
    pool: &SqlitePool,
    api: &dyn TelegramApi,
    pump: &StatusPump,
    session: Option<&Session<'_>>,
    deadline: Duration,
) -> Result<bool, String> {
    let job = sqlx::query_as::<_, Job>("UPDATE mm_candidate_jobs SET status='running', attempts=attempts+1,
        updated_at=datetime('now') WHERE id=(SELECT id FROM mm_candidate_jobs WHERE status='queued' ORDER BY id LIMIT 1)
        RETURNING id, chat_id, profile_id, message_id, attempts, read_count").fetch_optional(pool).await.map_err(err)?;
    let Some(job) = job else { return Ok(false) };
    if let Some(link) = repo::link_by_chat(pool, job.chat_id).await.map_err(err)? {
        if link.profile_id == job.profile_id
            && link.consented
            && current(pool, &link, job.id).await?
        {
            run_job(pool, api, pump, &job, &link, session, deadline).await?;
            return Ok(true);
        }
    }
    sqlx::query("UPDATE mm_candidate_jobs SET status='done', outcome='cancelled', progress=100, updated_at=datetime('now') WHERE id=? AND status='running'")
        .bind(job.id).execute(pool).await.map_err(err)?;
    Ok(true)
}

async fn run_job(
    pool: &SqlitePool,
    api: &dyn TelegramApi,
    pump: &StatusPump,
    job: &Job,
    link: &Link,
    session: Option<&Session<'_>>,
    deadline: Duration,
) -> Result<(), String> {
    let key = StatusKey::Chat(job.chat_id);
    let before = match repo::get_state(pool, job.chat_id).await.map_err(err)?
        .and_then(|state| state["initial_field_count"].as_u64())
    {
        Some(count) => count as usize,
        None => super::engine::load_profile(pool, &link.profile_id).await?.profile.fields.len()
            .saturating_sub(job.read_count as usize),
    };
    let show = |percent, count, outcome: Option<&str>| {
        pump.set(
            key.clone(),
            job.chat_id,
            job.message_id,
            render::template_progress(link.locale, percent, count, outcome),
            None,
            outcome.is_some(),
        );
    };
    if let Some(message_id) = job.message_id {
        pump.replace_chat(
            job.chat_id,
            message_id,
            render::template_progress(link.locale, 15, job.read_count as usize, None),
        );
    } else {
        pump.reset_chat(job.chat_id);
        show(15, job.read_count as usize, None);
    }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let started = Instant::now();
    let work = async move {
        if job.attempts > 2 {
            return "exhausted";
        }
        let outcome = tokio::time::timeout(deadline, async {
            let (config, mode, backend);
            let prepared;
            let session = if let Some(session) = session {
                session
            } else {
                (config, mode, backend) = prepare_for(pool, link.locale).await?;
                prepared = Session {
                    backend: backend.as_ref(),
                    provider: config.provider,
                    model: config.model,
                    mode,
                    locale: link.locale,
                    agent_config: None,
                };
                &prepared
            };
            let _ = sender.send(Stage::Model(session.mode.is_cloud));
            extract(
                pool,
                link,
                job.id,
                session,
                &|progress| {
                    if let Some((done, total)) = progress.chunk {
                        let _ = sender.send(Stage::Percent(15 + (75 * done / total.max(1)) as u8));
                    }
                },
                &|| {
                    let _ = sender.send(Stage::Applying);
                },
            )
            .await
        })
        .await;
        match outcome {
            Ok(Ok(())) => "ok",
            Ok(Err(error)) => {
                log::debug!("candidate template extraction did not finish: {error}");
                "failed"
            }
            Err(_) => "timeout",
        }
    };
    let track = async {
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        let mut percent = 15;
        let mut cloud = false;
        let mut model_done = false;
        loop {
            let next = tokio::select! {
                stage = receiver.recv() => match stage {
                    Some(Stage::Model(is_cloud)) => { cloud = is_cloud; percent }
                    Some(Stage::Percent(value)) => { model_done |= value >= 90; value }
                    Some(Stage::Applying) => 95,
                    None => break,
                },
                _ = interval.tick(), if cloud && !model_done => 15 + (started.elapsed().as_secs() * 2).min(75) as u8,
            };
            if next > percent {
                percent = next;
                let updated = sqlx::query("UPDATE mm_candidate_jobs SET progress=?, updated_at=datetime('now') WHERE id=? AND status='running'")
                    .bind(i64::from(percent))
                    .bind(job.id)
                    .execute(pool)
                    .await
                    .map_err(err)?;
                if updated.rows_affected() != 0 {
                    show(percent, job.read_count as usize, None);
                }
            }
        }
        Ok::<(), String>(())
    };
    let (outcome, tracked) = tokio::join!(work, track);
    tracked?;
    let count = super::engine::load_profile(pool, &link.profile_id).await?.profile.fields.len();
    let finished = sqlx::query("UPDATE mm_candidate_jobs SET status='done', outcome=?, progress=100, updated_at=datetime('now') WHERE id=? AND status='running'")
        .bind(outcome).bind(job.id).execute(pool).await.map_err(err)?;
    if finished.rows_affected() != 0 && current(pool, link, job.id).await? {
        show(100, count.saturating_sub(before), Some(outcome));
        let replies = registration::continue_after_template(pool, link).await?;
        deliver_continuation(pool, api, job.id, &replies).await?;
    }
    Ok(())
}

pub(super) async fn deliver_continuation(pool: &SqlitePool, api: &dyn TelegramApi, job_id: i64, replies: &[super::types::Reply]) -> Result<(), String> {
    for (index, reply) in replies.iter().enumerate() {
        if let Err(error) = perform(api, reply).await {
            if let super::types::Reply::Send { chat_id, text, keyboard } = reply {
                super::repo::enqueue_notice_retry(pool, super::repo::Bot::Candidate,
                    format!("template:{job_id}:{index}"), *chat_id, text, keyboard.as_ref()).await.map_err(err)?;
            }
            log::warn!("could not deliver candidate template continuation: {error}");
        }
    }
    Ok(())
}

enum Stage {
    Model(bool),
    Percent(u8),
    Applying,
}

pub(crate) fn spawn(
    pool: SqlitePool,
    api: Arc<dyn TelegramApi>,
    pump: StatusPump,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        while let Err(error) = recover(&pool).await {
            log::warn!("could not recover candidate template jobs: {error}");
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
        loop {
            let outcome = tokio::select! {
                _ = cancel.cancelled() => return,
                outcome = run_next(&pool, api.as_ref(), &pump, None, DEADLINE) => outcome,
            };
            match outcome {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    log::warn!("candidate template worker failed: {error}");
                    let _ = recover(&pool).await;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    });
}
