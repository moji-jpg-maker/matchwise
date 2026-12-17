use super::protocol::Action;
use crate::ai::{
    repo as ai_repo,
    service::{self, Session},
};
use crate::mm::{
    autonomy_repo::AutonomyRepo,
    match_commands::{
        add_match_note_as, check_transition_as, create_match_as,
        transition_match_as,
    },
    match_repo::MatchRepo,
    repository::MmRepository,
};
use matchmaking_core::{
    autonomy::{
        acceptance_check, decide, Action as PolicyAction, Actor, AutonomyPolicy, Decision,
        DecisionContext, Step,
    },
    can_record_outcome, MatchStatus, Outcome, Provenance, TransitionRequest, Value,
};
use serde_json::{json, Value as Json};
use sqlx::SqlitePool;

pub async fn acceptance_decision(
    pool: &SqlitePool,
    target: &str,
    action: &Action,
    context: &DecisionContext,
    policy: &AutonomyPolicy,
) -> Result<Decision, String> {
    let id = action.args["suggestion_id"]
        .as_i64()
        .ok_or("Invalid suggestion")?;
    let suggestion = ai_repo::get_suggestion(pool, id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Suggestion not found")?;
    if suggestion.profile_id != target || suggestion.status != "pending" {
        return Err("Suggestion is not pending for target".into());
    }
    if matchmaking_core::ai::never_for_ai(&suggestion.field) {
        return Err("Field is not available to the agent".into());
    }
    let result: String = sqlx::query_scalar("SELECT r.result FROM mm_ai_runs r JOIN mm_ai_suggestions s ON s.run_id = r.id WHERE s.id = ?").bind(id).fetch_one(pool).await.map_err(|error| error.to_string())?;
    let result: Json = serde_json::from_str(&result).map_err(|error| error.to_string())?;
    let ambiguous = result["ambiguous"].as_array().is_some_and(|fields| {
        fields
            .iter()
            .any(|field| field.as_str() == Some(&suggestion.field))
    });
    let stored = MmRepository::get_profile(pool, target)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Profile not found")?;
    let value: Value =
        serde_json::from_value(suggestion.payload).map_err(|error| error.to_string())?;
    let existing = stored.profile.fields.get(&suggestion.field);
    acceptance_check(
        suggestion.kind == "field",
        suggestion.confidence,
        suggestion.conflict,
        ambiguous,
        existing.is_some_and(|entry| entry.value == value),
        existing.map(|entry| entry.source.rank()),
        policy.min_confidence,
    )
    .map_err(|error| format!("{error:?}"))?;
    let provenance = if suggestion.source == "rule" {
        Provenance::RuleExtracted
    } else {
        Provenance::AiInferred
    };
    Ok(decide(
        &PolicyAction::ApplyField {
            step: Step::AcceptExtraction,
            field: suggestion.field,
            provenance,
        },
        context,
        policy,
    ))
}

async fn redacted_profile(
    pool: &SqlitePool,
    id: &str,
    session: &Session<'_>,
) -> Result<Json, String> {
    let stored = MmRepository::get_profile(pool, id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Profile not found")?;
    if stored.status != "active" {
        return Err("Profile inactive".into());
    }
    let registry = MmRepository::registry(pool)
        .await
        .map_err(|error| error.to_string())?;
    let _ = session;
    let mut fields = serde_json::Map::new();
    for (key, entry) in &stored.profile.fields {
        if registry.get(key).is_none() {
            continue;
        }
        if matchmaking_core::ai::never_for_ai(key) {
            continue;
        }
        let value = match &entry.value {
            Value::Text(text) => json!(text.chars().take(2000).collect::<String>()),
            Value::List(items) => json!(items
                .iter()
                .take(50)
                .map(|text| text.chars().take(300).collect::<String>())
                .collect::<Vec<_>>()),
            other => serde_json::to_value(other).map_err(|error| error.to_string())?,
        };
        fields.insert(key.clone(), value);
    }
    let requestable_fields: Vec<_> = registry.defs().filter(|definition| {
        !stored.profile.fields.contains_key(&definition.key)
            && !matchmaking_core::ai::never_for_ai(&definition.key)
            && !matchmaking_core::NEVER_SHARED.contains(&definition.key.as_str())
            && !matches!(definition.kind, matchmaking_core::FieldKind::Records(_))
    }).map(|definition| definition.key.clone()).collect();
    Ok(json!({"profile_id":id,"fields":fields,"requestable_fields":requestable_fields}))
}

pub(crate) async fn outcome_evidence(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
    outcome: Outcome,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mm_matches m WHERE m.id=? AND (
            m.status='feedback' OR EXISTS(
                SELECT 1 FROM mm_telegram_messages t
                 WHERE t.profile_id IN (m.profile_a,m.profile_b) AND t.direction='in'
                   AND (t.match_id IS NULL OR t.match_id=m.id)
                   AND t.created_at > COALESCE((SELECT e.at FROM mm_match_events e WHERE e.match_id=m.id AND e.to_status IS NOT NULL ORDER BY e.id DESC LIMIT 1),m.created_at)
            ) OR EXISTS(
                SELECT 1 FROM mm_match_events b WHERE b.match_id=m.id AND b.kind='outcome_button'
                  AND b.at > COALESCE((SELECT e.at FROM mm_match_events e WHERE e.match_id=m.id AND e.to_status IS NOT NULL ORDER BY e.id DESC LIMIT 1),m.created_at)
            ) OR (? AND EXISTS(
                SELECT 1 FROM mm_agent_steps s JOIN mm_agent_runs r ON r.id=s.run_id
                 WHERE r.org_id=m.org_id AND r.profile_id IN (m.profile_a,m.profile_b)
                   AND s.kind='checkpoint' AND s.status='executing' AND s.due_at<=?
                   AND json_extract(s.observation,'$.kind')='close' AND json_extract(s.observation,'$.match_id')=m.id
            ))
        ))",
    ).bind(id).bind(outcome == Outcome::Unknown).bind(chrono::Utc::now().timestamp())
        .fetch_one(conn).await.map_err(|error| error.to_string())
}

pub(crate) async fn can_close_with_outcome(pool: &SqlitePool, id: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT outcome IS NOT NULL AND (COALESCE(outcome_by,'') NOT LIKE 'agent:%' OR agent_outcome_evidenced=1) FROM mm_matches WHERE id=?")
        .bind(id).fetch_one(pool).await.map_err(|error| error.to_string())
}

/// Validate scope and lifecycle before a proposal is recorded, and before a tool executes.
pub async fn check_match_action(
    pool: &SqlitePool,
    target: &str,
    action: &Action,
    locale: matchmaking_core::Locale,
) -> Result<(), String> {
    let id = action.string("match_id");
    let pair = MatchRepo::get(pool, id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Match not found")?;
    if pair.profile_a != target && pair.profile_b != target {
        return Err("Match is outside target".into());
    }
    if action.tool == "record_outcome" {
        let outcome: Outcome = action.string("outcome").parse()?;
        let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
        if !outcome_evidence(&mut conn, id, outcome).await? {
            return Err("No evidence for an outcome".into());
        }
        if !can_record_outcome(pair.status) {
            return Err("An outcome can be recorded once contact has been exchanged, or when a person declined".into());
        }
    }
    if matches!(action.tool.as_str(), "propose_introduction" | "resend_interest_buttons") {
        crate::telegram::notify::check_agent_introduction(pool, id,
            (action.tool == "resend_interest_buttons").then(|| action.string("profile_id")), locale).await?;
    }
    if action.tool == "schedule_checkpoint" {
        let checkpoint = action.string("checkpoint");
        if checkpoint == "follow_up" && pair.status != MatchStatus::IntroductionProposed {
            return Err("A follow-up checkpoint needs an introduction in progress".into());
        }
        if checkpoint == "close" && pair.status.is_terminal() {
            return Err("Match is already finished".into());
        }
    }
    if action.tool == "transition_match" {
        let to: MatchStatus = action.string("to_status").parse()?;
        if to == MatchStatus::Closed && !can_close_with_outcome(pool, id).await? {
            return Err("No evidence for an outcome".into());
        }
        check_transition_as(
            pool,
            Actor::agent_deterministic(),
            id,
            to,
            &TransitionRequest {
                reason: action.reason(),
                override_reason: action.override_reason(),
                outcome: None,
            },
            locale,
        )
        .await?;
    }
    Ok(())
}

pub async fn check_follow_up_action(pool: &SqlitePool, target: &str, action: &Action) -> Result<(), String> {
    action.validate()?;
    crate::telegram::follow_up::check(pool, target, action.string("profile_id"),
        action.args.get("match_id").and_then(Json::as_str)).await
}

pub async fn execute(
    pool: &SqlitePool,
    session: &Session<'_>,
    target: &str,
    actor: Actor,
    action: &Action,
) -> Result<Json, String> {
    super::ensure_open(pool, session).await?;
    match action.tool.as_str() {
        "finish" => {
            if let Some((next, reason)) = super::executable_next(pool, session, target).await? {
                Ok(json!({"finished":false,"reason":reason,"next":next}))
            } else {
                Ok(json!({"finished":true}))
            }
        }
        "list_work" => {
            let suggestions = ai_repo::pending_suggestions(pool, target)
                .await
                .map_err(|error| error.to_string())?;
            let intake_note = crate::mm::intake_repo::IntakeRepo::note_for_profile(pool, target)
                .await
                .map_err(|error| error.to_string())?;
            let extraction_attempted = ai_repo::latest_profile_run(pool, target)
                .await
                .map_err(|error| error.to_string())?
                .is_some();
            let matches = MatchRepo::list(pool)
                .await
                .map_err(|error| error.to_string())?;
            let rules = MmRepository::list_rule_sets(pool, false)
                .await
                .map_err(|error| error.to_string())?;
            let target_matches: Vec<_> = matches
                .iter()
                .filter(|(pair, _)| pair.profile_a == target || pair.profile_b == target)
                .collect();
            let next = super::next_action(pool, target).await?.unwrap_or(Json::Null);
            Ok(
                json!({"intake":{"note_present":intake_note.is_some(),"extraction_attempted":extraction_attempted},
                "suggestions":suggestions.iter().take(100).map(|suggestion| json!({"suggestion_id":suggestion.id,"field":suggestion.field,"source":suggestion.source,"confidence":suggestion.confidence,"conflict":suggestion.conflict})).collect::<Vec<_>>(),
                "matches":target_matches.iter().take(100).map(|(pair, card)| json!({"match_id":pair.id,"profile_a":pair.profile_a,"profile_b":pair.profile_b,"a_response":pair.a_response,"b_response":pair.b_response,"status":pair.status,"outcome":pair.outcome.map(|outcome| outcome.as_str()),"awaiting_outcome":pair.outcome.is_none() && pair.status == MatchStatus::Feedback,"eligible":card.as_ref().and_then(|c| c["eligible"].as_bool()).unwrap_or(false)})).collect::<Vec<_>>(),
                "follow_ups":crate::telegram::follow_up::due_for_target(pool, target).await?,
                "rule_sets":rules.iter().map(|(rule, _)| json!({"rule_set_id":rule.id})).collect::<Vec<_>>(),
                "next":next}),
            )
        }
        "get_profile_redacted" => {
            redacted_profile(pool, action.string("profile_id"), session).await
        }
        "run_extraction" => {
            let view =
                service::extract_profile_as(pool, Some(session), target, None, None, false, actor)
                    .await?;
            Ok(
                json!({"extraction_run_id":view.run_id,"suggestion_ids":view.suggestions.iter().map(|suggestion| suggestion.id).collect::<Vec<_>>()}),
            )
        }
        "accept_suggestion" => {
            let id = action.args["suggestion_id"]
                .as_i64()
                .ok_or("Invalid suggestion")?;
            let suggestion = ai_repo::get_suggestion(pool, id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or("Suggestion not found")?;
            let prior = MmRepository::get_profile(pool, target)
                .await
                .map_err(|error| error.to_string())?
                .and_then(|stored| stored.profile.fields.get(&suggestion.field).cloned());
            service::decide_suggestion_as(
                pool,
                actor,
                id,
                service::Decision::Accept,
                session.locale,
            )
            .await?;
            let applied = MmRepository::get_profile(pool, target)
                .await
                .map_err(|error| error.to_string())?
                .and_then(|stored| stored.profile.fields.get(&suggestion.field).cloned())
                .ok_or("Field was not applied")?;
            let prior = prior
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| error.to_string())?;
            let applied = serde_json::to_value(applied).map_err(|error| error.to_string())?;
            let run_id = match actor {
                Actor::Agent { run_id } => Some(run_id),
                _ => None,
            };
            AutonomyRepo::insert_action(
                pool,
                target,
                &suggestion.field,
                &suggestion.kind,
                prior.as_ref(),
                &applied,
                Some(id),
                &actor.as_text(),
                run_id,
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(json!({"suggestion_id":id,"accepted":true}))
        }
        "find_matches" => {
            let profile = MmRepository::get_profile(pool, target).await.map_err(|error| error.to_string())?.ok_or("Profile not found")?;
            if matchmaking_core::gender_of(&profile.profile).is_none() {
                return Ok(json!({"candidates":[],"blocked":"gender_missing"}));
            }
            let rule_id = action.string("rule_set_id");
            let scored = crate::mm::rules_commands::score_candidates(pool, target, rule_id).await?;
            let mut matches: Vec<(String, Option<f64>)> = scored
                .candidates
                .into_iter()
                .filter(|candidate| candidate.eligible)
                .map(|candidate| (candidate.summary.id, candidate.overall))
                .collect();
            matches.sort_by(|left, right| {
                right
                    .1
                    .partial_cmp(&left.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.0.cmp(&right.0))
            });
            let candidates: Vec<_> = matches
                .into_iter()
                .take(20)
                .map(|(id, score)| json!({"profile_id":id,"score":score}))
                .collect();
            let next = candidates
                .first()
                .map(|top| json!({"tool":"create_match","args":{"profile_id":top["profile_id"],"rule_set_id":rule_id}}))
                .unwrap_or(Json::Null);
            Ok(json!({"target":target,"rule_set_id":rule_id,"candidates":candidates,"next":next}))
        }
        "create_match" => {
            let id = create_match_as(
                pool,
                target,
                action.string("profile_id"),
                action.string("rule_set_id"),
                Some(target),
                session.locale,
                actor,
            )
            .await?;
            Ok(json!({"match_id":id}))
        }
        "transition_match" | "add_note" => {
            action.validate()?;
            check_match_action(pool, target, action, session.locale).await?;
            let id = action.string("match_id");
            if action.tool == "transition_match" {
                let to: MatchStatus = action.string("to_status").parse()?;
                transition_match_as(
                    pool,
                    actor,
                    id,
                    to,
                    action.reason(),
                    action.override_reason(),
                    None,
                    session.locale,
                )
                .await?;
                Ok(json!({"match_id":id,"status":to}))
            } else {
                add_match_note_as(pool, actor, id, action.string("text"), session.locale).await?;
                Ok(json!({"match_id":id,"note_added":true}))
            }
        }
        "record_outcome" => {
            action.validate()?;
            check_match_action(pool, target, action, session.locale).await?;
            let id = action.string("match_id");
            let outcome: Outcome = action.string("outcome").parse()?;
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(|error| error.to_string())?;
            if !outcome_evidence(&mut tx, id, outcome).await? {
                return Err("No evidence for an outcome".into());
            }
            MatchRepo::set_outcome_on(&mut tx, actor, id, outcome, true)
                .await.map_err(|error| error.to_string())?;
            tx.commit().await.map_err(|error| error.to_string())?;
            MmRepository::audit_as(pool, actor, "match_outcome", "match", id, Some(outcome.as_str())).await;
            Ok(json!({"match_id":id,"outcome":outcome.as_str()}))
        }
        "propose_introduction" | "resend_interest_buttons" => {
            action.validate()?;
            check_match_action(pool, target, action, session.locale).await?;
            let id = action.string("match_id");
            let queued = crate::telegram::notify::queue_agent_introduction(pool, actor, id,
                (action.tool == "resend_interest_buttons").then(|| action.string("profile_id")), session.locale).await?;
            Ok(json!({"match_id":id,"queued":queued}))
        }
        "request_info" => {
            action.validate()?;
            crate::telegram::agent_message::queue_info(pool, actor, target, action.string("field"), action.string("text")).await?;
            Ok(json!({"profile_id":target,"field":action.string("field"),"queued":1}))
        }
        "send_message" => {
            action.validate()?;
            crate::telegram::agent_message::queue(pool, actor, target, action.string("profile_id"), action.string("match_id"), action.string("text")).await?;
            Ok(json!({"profile_id":action.string("profile_id"),"queued":1}))
        }
        "send_follow_up" => {
            check_follow_up_action(pool, target, action).await?;
            crate::telegram::follow_up::queue(pool, actor, target, action.string("profile_id"),
                action.args.get("match_id").and_then(Json::as_str)).await?;
            Ok(json!({"profile_id":action.string("profile_id"),"queued":1}))
        }
        "schedule_checkpoint" => {
            action.validate()?;
            check_match_action(pool, target, action, session.locale).await?;
            let id = action.string("match_id");
            let count = crate::telegram::notify::schedule_checkpoint(
                pool,
                actor,
                id,
                action.string("checkpoint"),
                session.locale,
            )
            .await?;
            Ok(json!({"match_id":id,"checkpoint":action.string("checkpoint"),"scheduled":count}))
        }
        "analyse_pair" => {
            let id = action.string("match_id");
            let pair = MatchRepo::get(pool, id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or("Match not found")?;
            if pair.profile_a != target && pair.profile_b != target {
                return Err("Match is outside target".into());
            }
            let view = service::analyse_pair_as(pool, session, id, actor).await?;
            Ok(json!({"match_id":id,"analysis_run_id":view.run_id}))
        }
        _ => Err("Unknown tool".into()),
    }
}
