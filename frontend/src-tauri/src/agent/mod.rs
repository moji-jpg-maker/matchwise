pub(crate) mod budgets;
pub mod commands;
pub mod protocol;
pub mod repo;
pub mod scheduler;
mod tools;

use crate::ai::{models::TaskProfile, service::Session, settings};
use crate::mm::{autonomy::ai_gate, autonomy_repo::AutonomyRepo, repository::MmRepository};
use matchmaking_core::autonomy::{
    decide, Action as PolicyAction, Actor, AiGate, Decision, DecisionContext, Step, StepMode,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::OnceLock;

fn runtime_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) async fn ensure_open(pool: &SqlitePool, session: &Session<'_>) -> Result<(), String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|error| error.to_string())?;
    let config = settings::load_config(pool).await?;
    let consent = settings::load_consent(pool).await?;
    let mode = settings::check_gate_for(
        &config,
        consent.as_ref(),
        settings::resolve_key(pool).await.ok().flatten().is_some(),
        session.locale,
    )?;
    if policy.paused
        || session.agent_config.as_ref() != Some(&config)
        || config.provider != session.provider
        || config.model != session.model
        || mode.is_cloud != session.mode.is_cloud
        || mode.include_sensitive != session.mode.include_sensitive
    {
        return Err("Agent paused or AI configuration changed".into());
    }
    Ok(())
}

/// A linked candidate sent free text. Queue it for interpretation only when the reply step is on, the policy is not
/// paused and the AI gate is open; the scheduler then runs the subject like any other work item. The text stays in
/// `mm_agent_inbound` (never the audit log) until a run shows it to the model through the redactor.
pub(crate) async fn note_inbound(
    pool: &SqlitePool,
    profile_id: &str,
    text: &str,
) -> Result<bool, String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|error| error.to_string())?;
    if policy.paused || policy.mode_of(Step::InterpretReply) == StepMode::Off {
        return Ok(false);
    }
    if crate::mm::autonomy::ai_gate(pool).await? != AiGate::Open {
        return Ok(false);
    }
    let active: bool = sqlx::query_scalar(
        "SELECT status='active' FROM mm_profiles WHERE id = ? AND org_id = ?",
    )
    .bind(profile_id)
    .bind(crate::mm::repository::ORG)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?
    .unwrap_or(false);
    if !active {
        return Ok(false);
    }
    sqlx::query("INSERT INTO mm_agent_inbound (org_id, profile_id, text, created_at) VALUES (?, ?, ?, ?)")
        .bind(crate::mm::repository::ORG)
        .bind(profile_id)
        .bind(text)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|error| error.to_string())?;
    scheduler::enqueue(pool, profile_id, scheduler::Trigger::Inbound).await?;
    Ok(true)
}

/// Show the target's waiting candidate replies to the model as quoted, untrusted data, one time each. Values pass
/// through the same redactor as every other observation.
async fn seed_inbound(
    pool: &SqlitePool,
    target: &str,
    history: &mut Vec<Value>,
) -> Result<(), String> {
    let policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|error| error.to_string())?;
    if policy.mode_of(Step::InterpretReply) == StepMode::Off {
        return Ok(());
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, text FROM mm_agent_inbound WHERE org_id = ? AND profile_id = ? ORDER BY id LIMIT 20",
    )
    .bind(crate::mm::repository::ORG)
    .bind(target)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    for (id, text) in rows {
        let text: String = text.chars().take(2000).collect();
        history.push(json!({
            "tool": "candidate_message",
            "observation": {
                "kind": "inbound_reply",
                "untrusted": true,
                "text": text,
            }
        }));
        sqlx::query("DELETE FROM mm_agent_inbound WHERE id = ? AND org_id = ?")
            .bind(id)
            .bind(crate::mm::repository::ORG)
            .execute(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn policy_decision(
    pool: &SqlitePool,
    action: &protocol::Action,
    target: &str,
    session: &Session<'_>,
) -> Result<Decision, String> {
    policy_decision_review(pool, action, target, session, None).await
}

async fn policy_decision_review(
    pool: &SqlitePool,
    action: &protocol::Action,
    target: &str,
    session: &Session<'_>,
    review: Option<(i64, i64)>,
) -> Result<Decision, String> {
    ensure_open(pool, session).await?;
    let stored = MmRepository::get_profile(pool, target)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Target not found")?;
    if stored.status != "active" {
        return Err("Target is inactive".into());
    }
    let step = action.step()?;
    let mut policy = AutonomyRepo::load_policy(pool)
        .await
        .map_err(|error| error.to_string())?;
    let now = chrono::Utc::now().timestamp();
    if let Some((anchor, due)) = review {
        // Only elapsed windows become Auto for this evaluation. Suggest/Off and
        // every invariant still apply, including the independent override step.
        for mode in policy.steps.values_mut() {
            if let matchmaking_core::autonomy::StepMode::ReviewWindow { minutes } = *mode {
                if now >= due.max(anchor + i64::from(minutes) * 60) {
                    *mode = matchmaking_core::autonomy::StepMode::Auto;
                }
            }
        }
    }
    let context = DecisionContext {
        gate: ai_gate(pool).await?,
        now: review.map_or(now, |(anchor, _)| anchor),
    };
    if context.gate != AiGate::Open {
        return Err("AI gate is closed".into());
    }
    if matches!(action.tool.as_str(), "transition_match" | "add_note" | "record_outcome" | "propose_introduction" | "resend_interest_buttons" | "schedule_checkpoint") {
        tools::check_match_action(pool, target, action, session.locale).await?;
    }
    if action.tool == "send_follow_up" {
        tools::check_follow_up_action(pool, target, action).await?;
    }
    if action.tool == "send_message" {
        crate::telegram::agent_message::check(pool, target, action.string("profile_id"), action.string("match_id"), action.string("text")).await?;
    }
    if action.tool == "request_info" {
        crate::telegram::agent_message::check_info(pool, target, action.string("field"), action.string("text")).await?;
    }
    if step == Some(Step::AcceptExtraction) {
        return tools::acceptance_decision(pool, target, action, &context, &policy).await;
    }
    let decision = step.map_or(Decision::Execute, |step| {
        decide(&PolicyAction::Step(step), &context, &policy)
    });
    if action.tool == "transition_match" && action.override_reason().is_some() {
        // Neither permission can bypass the other, including edited proposal approvals.
        let override_decision = decide(&PolicyAction::Step(Step::RuleOverride), &context, &policy);
        Ok(decision.requiring(override_decision))
    } else {
        Ok(decision)
    }
}

async fn perform(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    run_id: i64,
    trace_id: i64,
    action: &protocol::Action,
    approved: bool,
    review: Option<(i64, i64)>,
) -> Result<Value, String> {
    let result = match policy_decision_review(pool, action, target, session, review).await {
        Ok(Decision::Execute) => {
            tools::execute(pool, session, target, Actor::Agent { run_id }, action).await
        }
        Ok(Decision::Propose) if approved => {
            tools::execute(pool, session, target, Actor::Agent { run_id }, action).await
        }
        _ => Err("Policy changed".into()),
    };
    let (status, observation) = match result {
        Ok(observation) => ("executed", observation),
        Err(error) if budgets::is_model_call_limit(&error) => (
            budgets::MODEL_CALL_LIMIT,
            json!({"budget":budgets::budget_name(&error)}),
        ),
        Err(error) if matches!(error.as_str(), "introduction_limit" | "message_limit") => {
            let budget = if error == "introduction_limit" { "open_introductions_per_profile" } else { "messages_per_candidate_per_day" };
            (if error == "introduction_limit" { "introduction_limit" } else { "message_limit" }, json!({"budget":budget}))
        }
        Err(_) => ("failed", json!({"error":"tool_failed"})),
    };
    repo::update(pool, trace_id, status, &observation).await?;
    if matches!(status, budgets::MODEL_CALL_LIMIT | "introduction_limit" | "message_limit") {
        repo::finish(pool, run_id, status, Some(status)).await?;
    }
    MmRepository::audit_as(
        pool,
        Actor::Agent { run_id },
        "agent_tool",
        "agent_run",
        &run_id.to_string(),
        Some(&format!("{}:{status}", action.tool)),
    )
    .await;
    Ok(json!({"status":status,"result":observation}))
}

/// The one next-action decision shared by `list_work` and `finish`. A profile
/// that already ran `find_matches` is not asked to search again, so an
/// unmatched profile can become idle.
pub(crate) async fn next_action(
    pool: &SqlitePool,
    target: &str,
) -> Result<Option<Value>, String> {
    use matchmaking_core::MatchStatus;
    let suggestions = crate::ai::repo::pending_suggestions(pool, target)
        .await
        .map_err(|error| error.to_string())?;
    let intake_note = crate::mm::intake_repo::IntakeRepo::note_for_profile(pool, target)
        .await
        .map_err(|error| error.to_string())?;
    let extraction_attempted = crate::ai::repo::latest_profile_run(pool, target)
        .await
        .map_err(|error| error.to_string())?
        .is_some();
    let matches = crate::mm::match_repo::MatchRepo::list(pool)
        .await
        .map_err(|error| error.to_string())?;
    let rules = MmRepository::list_rule_sets(pool, false)
        .await
        .map_err(|error| error.to_string())?;
    let target_matches: Vec<_> = matches
        .iter()
        .filter(|(pair, _)| pair.profile_a == target || pair.profile_b == target)
        .collect();
    let searched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mm_agent_steps s JOIN mm_agent_runs r ON r.id=s.run_id
         WHERE r.org_id=? AND r.profile_id=? AND s.kind='review' AND s.status='executed'
           AND s.action LIKE '%\"tool\":\"find_matches\"%')",
    )
    .bind(crate::mm::repository::ORG)
    .bind(target)
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?;
    if intake_note.is_some() && !extraction_attempted {
        return Ok(Some(json!({"tool":"run_extraction","args":{}})));
    }
    if let Some(suggestion) = suggestions.first() {
        return Ok(Some(
            json!({"tool":"accept_suggestion","args":{"suggestion_id":suggestion.id}}),
        ));
    }
    if target_matches.is_empty() && !rules.is_empty() && !searched {
        return Ok(Some(
            json!({"tool":"find_matches","args":{"rule_set_id":rules[0].0.id}}),
        ));
    }
    if target_matches.is_empty() && searched {
        if let Some((candidate, rule_set_id)) = last_find_candidate(pool, target).await? {
            return Ok(Some(json!({"tool":"create_match","args":{
                "profile_id":candidate,"rule_set_id":rule_set_id
            }})));
        }
    }
    for (pair, card) in &target_matches {
        let eligible = card
            .as_ref()
            .and_then(|card| card["eligible"].as_bool())
            .unwrap_or(false);
        if pair.status == MatchStatus::Identified
            && eligible
            && crate::ai::repo::latest_match_run(pool, &pair.id)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Ok(Some(
                json!({"tool":"analyse_pair","args":{"match_id":pair.id}}),
            ));
        }
    }
    for (pair, card) in &target_matches {
        let eligible = card
            .as_ref()
            .and_then(|card| card["eligible"].as_bool())
            .unwrap_or(false);
        if pair.status == MatchStatus::Identified && eligible {
            return Ok(Some(json!({"tool":"transition_match","args":{
                "match_id":pair.id,"to_status":"recommended"
            }})));
        }
    }
    for (pair, card) in &target_matches {
        let eligible = card
            .as_ref()
            .and_then(|card| card["eligible"].as_bool())
            .unwrap_or(false);
        if pair.status == MatchStatus::Recommended && eligible {
            return Ok(Some(json!({"tool":"transition_match","args":{
                "match_id":pair.id,"to_status":"reviewed"
            }})));
        }
    }
    for (pair, card) in &target_matches {
        let eligible = card
            .as_ref()
            .and_then(|card| card["eligible"].as_bool())
            .unwrap_or(false);
        if pair.status == MatchStatus::Reviewed && eligible {
            return Ok(Some(json!({"tool":"transition_match","args":{
                "match_id":pair.id,"to_status":"approved"
            }})));
        }
    }
    for (pair, _) in &target_matches {
        if pair.status == MatchStatus::Approved {
            match crate::telegram::notify::check_agent_introduction(
                pool,
                &pair.id,
                None,
                matchmaking_core::Locale::En,
            )
            .await
            {
                Ok(_) => {
                    return Ok(Some(
                        json!({"tool":"propose_introduction","args":{"match_id":pair.id}}),
                    ));
                }
                Err(_) if !pair.hidden && pair.hold_reason.is_none() => {
                    // A side with no bot link cannot be introduced to. Hold the pair and raise an invite-needed
                    // item; once they link and consent, consent releases it and the agent tries again.
                    let mut all_active = true;
                    for side in [&pair.profile_a, &pair.profile_b] {
                        let active = MmRepository::get_profile(pool, side)
                            .await
                            .map_err(|error| error.to_string())?
                            .is_some_and(|profile| profile.status == "active");
                        all_active &= active;
                    }
                    if all_active {
                        let unlinked = crate::mm::invite::unlinked_sides(pool, pair).await?;
                        if !unlinked.is_empty() {
                            crate::mm::invite::hold_for_invite(pool, pair).await?;
                        }
                    }
                }
                Err(_) => {}
            }
        }
    }
    for (pair, _) in &target_matches {
        if pair.status == MatchStatus::Feedback && pair.outcome.is_none() {
            return Ok(Some(json!({"tool":"record_outcome","args":{
                "match_id":pair.id,"outcome":"unknown"
            }})));
        }
    }
    for (pair, _) in &target_matches {
        if pair.outcome.is_some()
            && tools::can_close_with_outcome(pool, &pair.id).await?
            && matches!(
                pair.status,
                MatchStatus::ContactExchanged
                    | MatchStatus::Conversation
                    | MatchStatus::Meeting
                    | MatchStatus::Feedback
            )
        {
            return Ok(Some(json!({"tool":"transition_match","args":{
                "match_id":pair.id,"to_status":"closed"
            }})));
        }
    }
    Ok(checkpoint_action(pool, target).await?)
}

async fn last_find_candidate(
    pool: &SqlitePool,
    target: &str,
) -> Result<Option<(String, String)>, String> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT s.action, s.observation FROM mm_agent_steps s JOIN mm_agent_runs r ON r.id=s.run_id
         WHERE r.org_id=? AND r.profile_id=? AND s.kind='review' AND s.status='executed'
           AND s.action LIKE '%\"tool\":\"find_matches\"%'
         ORDER BY s.id DESC LIMIT 1",
    )
    .bind(crate::mm::repository::ORG)
    .bind(target)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    let Some((action, observation)) = row else {
        return Ok(None);
    };
    let action: Value = serde_json::from_str(&action).map_err(|error| error.to_string())?;
    let observation: Value =
        serde_json::from_str(&observation).map_err(|error| error.to_string())?;
    let Some(candidate) = observation["candidates"][0]["profile_id"].as_str() else {
        return Ok(None);
    };
    let rule_set_id = action["args"]["rule_set_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let active: bool = sqlx::query_scalar(
        "SELECT status='active' FROM mm_profiles WHERE id=? AND org_id=?",
    )
    .bind(candidate)
    .bind(crate::mm::repository::ORG)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?
    .unwrap_or(false);
    if !active || candidate == target || rule_set_id.is_empty() {
        return Ok(None);
    }
    Ok(Some((candidate.to_string(), rule_set_id)))
}

async fn checkpoint_action(pool: &SqlitePool, target: &str) -> Result<Option<Value>, String> {
    use matchmaking_core::{can_record_outcome, MatchStatus};
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT s.observation, s.subject_key FROM mm_agent_steps s
         JOIN mm_agent_runs r ON r.id=s.run_id
         WHERE r.org_id=? AND s.kind='checkpoint' AND s.status='executing' AND s.due_at<=?
         ORDER BY s.due_at, s.id",
    )
    .bind(crate::mm::repository::ORG)
    .bind(chrono::Utc::now().timestamp())
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    for (observation, subject_key) in rows {
        let observation: Value =
            serde_json::from_str(&observation).map_err(|error| error.to_string())?;
        let checkpoint = observation["kind"].as_str().unwrap_or_default();
        let match_id = observation["match_id"].as_str().unwrap_or_default();
        if match_id.is_empty() {
            continue;
        }
        if checkpoint == "follow_up" {
            let recipient = subject_key
                .as_deref()
                .and_then(|key| key.rsplit(':').next())
                .unwrap_or_default();
            if recipient != target {
                continue;
            }
            return Ok(Some(json!({"tool":"send_follow_up","args":{
                "profile_id":recipient,"match_id":match_id
            }})));
        }
        let Some(pair) = crate::mm::match_repo::MatchRepo::get(pool, match_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        if pair.profile_a != target && pair.profile_b != target {
            continue;
        }
        if pair.status.is_terminal() {
            continue;
        }
        if pair.outcome.is_some()
            && tools::can_close_with_outcome(pool, &pair.id).await?
            && matches!(
                pair.status,
                MatchStatus::ContactExchanged
                    | MatchStatus::Conversation
                    | MatchStatus::Meeting
                    | MatchStatus::Feedback
            )
        {
            return Ok(Some(json!({"tool":"transition_match","args":{
                "match_id":match_id,"to_status":"closed"
            }})));
        }
        if checkpoint == "close" && can_record_outcome(pair.status) {
            return Ok(Some(json!({"tool":"record_outcome","args":{
                "match_id":match_id,"outcome":"unknown"
            }})));
        }
    }
    Ok(None)
}

/// Would the current policy execute the next action right now? A proposed
/// action still lets the run finish and wait for a person.
async fn executable_next(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
) -> Result<Option<(Value, &'static str)>, String> {
    let Some(next) = next_action(pool, target).await? else {
        return Ok(None);
    };
    let action = protocol::Action {
        tool: next["tool"].as_str().unwrap_or_default().to_string(),
        args: next["args"].clone(),
    };
    if action.validate().is_err() {
        return Ok(None);
    }
    if matches!(
        policy_decision(pool, &action, target, session).await,
        Ok(Decision::Execute)
    ) {
        let reason = if matches!(action.tool.as_str(), "run_extraction" | "accept_suggestion") {
            "intake_pending"
        } else {
            "work_pending"
        };
        Ok(Some((next, reason)))
    } else {
        Ok(None)
    }
}

async fn classify_stop(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    status: &'static str,
) -> &'static str {
    match status {
        "finished" => "idle",
        "step_limit" | "failed" => match executable_next(pool, session, target).await {
            Ok(Some((_, reason))) => reason,
            _ => status,
        },
        other => other,
    }
}

pub async fn run(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    batch_id: Option<&str>,
) -> Result<i64, String> {
    let _guard = runtime_lock()
        .try_lock()
        .map_err(|_| "An agent operation is already running")?;
    run_subject(pool, session, target, batch_id)
        .await
        .map(|(run_id, _)| run_id)
}

async fn run_subject(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    batch_id: Option<&str>,
) -> Result<(i64, &'static str), String> {
    run_subject_cancellable(
        pool,
        session,
        target,
        batch_id,
        None,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
}

async fn run_subject_cancellable(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    batch_id: Option<&str>,
    trigger: Option<&str>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(i64, &'static str), String> {
    ensure_open(pool, session).await?;
    let stored = MmRepository::get_profile(pool, target)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Target not found")?;
    if stored.status != "active" {
        return Err("Target is inactive".into());
    }
    let run_id = repo::start(pool, target, batch_id, trigger).await?;
    let outcome = run_loop(pool, session, target, run_id, cancel).await;
    let status = outcome.unwrap_or("failed");
    let stop_reason = classify_stop(pool, session, target, status).await;
    repo::finish(pool, run_id, status, Some(stop_reason)).await?;
    repo::finish_checkpoints(pool, target).await?;
    MmRepository::audit_as(
        pool,
        Actor::Agent { run_id },
        "agent_run_finished",
        "agent_run",
        &run_id.to_string(),
        Some(status),
    )
    .await;
    Ok((run_id, status))
}

pub async fn run_batch(
    pool: &SqlitePool,
    session: &Session<'_>,
    batch_id: &str,
) -> Result<Vec<i64>, String> {
    let _guard = runtime_lock()
        .try_lock()
        .map_err(|_| "An agent operation is already running")?;
    let notes = crate::mm::intake_repo::IntakeRepo::notes_for_batch(pool, batch_id)
        .await
        .map_err(|error| error.to_string())?;
    if notes.is_empty() {
        return Err("Intake batch not found".into());
    }
    let mut runs = Vec::new();
    for note in notes {
        runs.push(
            run_subject(pool, session, &note.profile_id, Some(batch_id))
                .await?
                .0,
        );
    }
    Ok(runs)
}

async fn run_loop(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    run_id: i64,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<&'static str, String> {
    let mut history = Vec::new();
    seed_inbound(pool, target, &mut history).await?;
    let constraint = protocol::constraint();
    for turn in 0usize.. {
        if cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
            return Ok("stopped");
        }
        let policy = AutonomyRepo::load_policy(pool)
            .await
            .map_err(|e| e.to_string())?;
        if !policy.budgets.step_allowed(turn as u64) {
            return Ok("step_limit");
        }
        let user = json!({"target_profile_id":target,"untrusted_observations":history}).to_string();
        let completion = async {
            let _model = crate::ai::service::lock().lock().await;
            if ensure_open(pool, session).await.is_err() {
                return None;
            }
            let policy = match AutonomyRepo::load_policy(pool).await {
                Ok(policy) => policy,
                Err(error) => return Some(Err(error.to_string())),
            };
            if !policy.budgets.step_allowed(turn as u64) {
                return Some(Err("step_limit".into()));
            }
            if crate::runtime::circuit::is_open(pool, chrono::Utc::now().timestamp()).await {
                return Some(Err("circuit_open".into()));
            }
            if let Err(error) = budgets::reserve_model_call(pool, run_id, "agent").await {
                return Some(Err(error));
            }
            Some(Ok(tokio::time::timeout(
                std::time::Duration::from_secs(TaskProfile::Agent.timeout_secs()),
                session.backend.complete_structured(
                    TaskProfile::Agent,
                    &protocol::system_prompt(),
                    &user,
                    &constraint,
                ),
            )
            .await))
        };
        tokio::pin!(completion);
        let mut policy_tick = tokio::time::interval(scheduler::TICK);
        let policy_closed = async {
            loop {
                policy_tick.tick().await;
                if ensure_open(pool, session).await.is_err() {
                    break;
                }
            }
        };
        let reply = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok("stopped"),
            _ = policy_closed => return Ok("stopped"),
            reply = &mut completion => match reply {
                Some(Ok(reply)) => reply,
                Some(Err(error)) if budgets::is_model_call_limit(&error) => return Ok(budgets::MODEL_CALL_LIMIT),
                Some(Err(error)) if error == "step_limit" => return Ok("step_limit"),
                Some(Err(error)) if error == "circuit_open" => return Ok("circuit_open"),
                Some(Err(error)) => return Err(error),
                None => return Ok("stopped"),
            }
        };
        if cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
            return Ok("stopped");
        }
        let full = format!("{}\n\n{user}", protocol::system_prompt());
        let _ = crate::ai::repo::log_call(
            pool,
            "agent",
            &session.provider,
            &session.model,
            session.mode,
            Some(target),
            None,
            full.chars().count(),
            reply
                .as_ref()
                .ok()
                .and_then(|result| result.as_ref().ok())
                .map_or(0, |raw| raw.chars().count()),
            matches!(&reply, Ok(Ok(_))),
            None,
            Some(&full),
        )
        .await;
        let parsed = match &reply {
            Ok(Ok(raw)) => serde_json::from_str::<protocol::Action>(&raw)
                .ok()
                .filter(|action| action.validate().is_ok()),
            _ => None,
        };
        let outcome = match &reply {
            Ok(Ok(_)) if parsed.is_some() => "ok",
            Ok(Ok(_)) => "invalid_action",
            Ok(Err(error)) => crate::ai::repo::outcome_of_error(error),
            Err(_) => "unreachable",
        };
        let output_chars = match &reply {
            Ok(Ok(raw)) => raw.chars().count(),
            _ => 0,
        };
        let _ = crate::ai::repo::record_usage(pool, "agent", outcome, full.chars().count(), output_chars).await;
        crate::runtime::metrics::inc_model_call(outcome);
        let action = parsed;
        let Some(action) = action else {
            repo::record(
                pool,
                run_id,
                turn,
                &protocol::Action {
                    tool: "finish".into(),
                    args: json!({}),
                },
                "failed",
                &json!({"error":"invalid_action_or_model_failure"}),
            )
            .await?;
            return Ok("failed");
        };
        let decision = policy_decision(pool, &action, target, session).await;
        let (status, observation) = match decision {
            Ok(Decision::Execute) => ("executing", json!({})),
            Ok(Decision::Propose) => ("proposed", json!({"approval_required":true})),
            Ok(Decision::Schedule { at }) => (
                "scheduled",
                json!({"scheduled_at":chrono::Utc::now().timestamp(),"due_at":at}),
            ),
            _ => ("denied", json!({"error":"policy_or_invariant_denied"})),
        };
        let trace_id = repo::record(pool, run_id, turn, &action, status, &observation).await?;
        if status == "scheduled" {
            MmRepository::audit_as(
                pool,
                Actor::Agent { run_id },
                "agent_action_scheduled",
                "agent_step",
                &trace_id.to_string(),
                None,
            )
            .await;
        }
        let observation = if status == "executing" {
            perform(
                pool, session, target, run_id, trace_id, &action, false, None,
            )
            .await?
        } else {
            json!({"status":status,"result":observation})
        };
        if let Some(status @ ("model_call_limit" | "introduction_limit" | "message_limit")) = observation["status"].as_str() {
            return Ok(match status { "introduction_limit" => "introduction_limit", "message_limit" => "message_limit", _ => budgets::MODEL_CALL_LIMIT });
        }
        if action.tool == "finish"
            && status == "executing"
            && observation["result"]["finished"].as_bool() == Some(true)
        {
            return Ok("finished");
        }
        history.push(json!({"tool":action.tool,"observation":observation}));
        if status == "denied" && ensure_open(pool, session).await.is_err() {
            return Ok("stopped");
        }
    }
    unreachable!("unbounded turn iterator")
}

pub async fn decide_proposal(
    pool: &SqlitePool,
    session: Option<&Session<'_>>,
    id: i64,
    approve: bool,
    args: Option<Value>,
) -> Result<(), String> {
    let _guard = runtime_lock()
        .try_lock()
        .map_err(|_| "An agent operation is already running")?;
    let proposal = repo::traces(pool, None, true)
        .await?
        .into_iter()
        .find(|trace| trace.id == id && trace.status == "proposed")
        .ok_or("Proposal not found")?;
    let mut action = proposal.action;
    if let Some(args) = args {
        action.args = args;
    }
    action.validate()?;
    if !approve {
        repo::claim(pool, id, &action, true).await?;
    } else {
        let session = session.ok_or("AI session required")?;
        let target = repo::target(pool, proposal.run_id).await?;
        match policy_decision(pool, &action, &target, session).await? {
            Decision::Execute | Decision::Propose => {}
            _ => return Err("Current policy denies this proposal".into()),
        }
        repo::claim(pool, id, &action, false).await?;
        perform(
            pool,
            session,
            &target,
            proposal.run_id,
            id,
            &action,
            true,
            None,
        )
        .await?;
    }
    MmRepository::audit_as(
        pool,
        Actor::Matchmaker,
        "agent_proposal_decided",
        "agent_step",
        &id.to_string(),
        Some(if approve { "approved" } else { "rejected" }),
    )
    .await;
    Ok(())
}

/// Veto does not need an AI session. A conditional update is the linearization
/// point shared with due-action claims; a successful veto can never execute.
pub async fn veto(pool: &SqlitePool, id: i64) -> Result<(), String> {
    let changed = sqlx::query("UPDATE mm_agent_steps SET status='vetoed', decided_by='matchmaker' WHERE id=? AND status='scheduled' AND run_id IN (SELECT id FROM mm_agent_runs WHERE org_id=?)")
        .bind(id).bind(crate::mm::repository::ORG).execute(pool).await.map_err(|e| e.to_string())?.rows_affected();
    if changed != 1 {
        return Err("Scheduled action already claimed or not found".into());
    }
    MmRepository::audit_as(
        pool,
        Actor::Matchmaker,
        "agent_action_vetoed",
        "agent_step",
        &id.to_string(),
        None,
    )
    .await;
    Ok(())
}

/// Caller holds runtime_lock. Pending receipts survive restart and closed gates.
/// Claim before execution prevents duplicate writes; an interrupted claimed
/// action is never automatically retried, since its side effects may have run.
async fn process_due(
    pool: &SqlitePool,
    session: &Session<'_>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<bool, String> {
    if cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
        return Ok(false);
    }
    let now = chrono::Utc::now().timestamp();
    let pending = repo::next_due(pool, now).await?;
    let Some(trace) = pending else {
        return Ok(false);
    };
    if trace.kind == "checkpoint" {
        let changed = sqlx::query(
            "UPDATE mm_agent_steps SET status='executing' WHERE id=? AND status='scheduled'",
        )
        .bind(trace.id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        if changed != 1 {
            return Ok(true);
        }
        let checkpoint = trace.observation["kind"].as_str().unwrap_or_default();
        let match_id = trace.observation["match_id"].as_str().unwrap_or_default();
        let target = if checkpoint == "follow_up" {
            trace
                .subject_key
                .as_deref()
                .and_then(|key| key.rsplit(':').next())
                .unwrap_or_default()
                .to_string()
        } else {
            repo::target(pool, trace.run_id).await.unwrap_or_default()
        };
        if target.is_empty() {
            return Ok(true);
        }
        scheduler::enqueue(pool, &target, scheduler::Trigger::DueStep).await?;
        MmRepository::audit_as(
            pool,
            Actor::Agent {
                run_id: trace.run_id,
            },
            "checkpoint_run",
            "match",
            match_id,
            Some(checkpoint),
        )
        .await;
        return Ok(false);
    }
    let anchor = trace.scheduled_at.ok_or("Missing review anchor")?;
    let due = trace.due_at.ok_or("Missing review deadline")?;
    let target = repo::target(pool, trace.run_id).await?;
    let decision =
        policy_decision_review(pool, &trace.action, &target, session, Some((anchor, due))).await;
    if cancel.is_cancelled() || ensure_open(pool, session).await.is_err() {
        return Ok(false);
    }
    let status = match decision {
        Ok(Decision::Execute) => "executing",
        Ok(Decision::Propose) => "proposed",
        Ok(Decision::Schedule { at }) => {
            sqlx::query(
                "UPDATE mm_agent_steps SET due_at=MAX(due_at, ?) WHERE id=? AND status='scheduled'",
            )
            .bind(at)
            .bind(trace.id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            return Ok(true);
        }
        _ => "denied",
    };
    let changed =
        sqlx::query("UPDATE mm_agent_steps SET status=? WHERE id=? AND status='scheduled'")
            .bind(status)
            .bind(trace.id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
    if changed != 1 {
        return Ok(true);
    } // A veto won the race.
    if status == "executing" {
        perform(
            pool,
            session,
            &target,
            trace.run_id,
            trace.id,
            &trace.action,
            false,
            Some((anchor, due)),
        )
        .await?;
    } else {
        repo::update(
            pool,
            trace.id,
            status,
            &json!({"review_finished":true,"approval_required":status == "proposed"}),
        )
        .await?;
        MmRepository::audit_as(
            pool,
            Actor::Agent {
                run_id: trace.run_id,
            },
            "agent_review_finished",
            "agent_step",
            &trace.id.to_string(),
            Some(status),
        )
        .await;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
