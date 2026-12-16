//! Candidate profile-template intake: a pasted template fills the fields the local rules can read, then the
//! registration wizard asks only what is still missing.

use super::engine::{derive_after_save, editable, typed_phone};
use super::registration::system_field;
use super::render;
use super::repo::Link;
use super::types::Reply;
use crate::mm::repository::MmRepository;
use matchmaking_core::{extract_with_rules, field_issue, labelled_raw, template_intake_note, Actor, FieldKind, Provenance, RuleExtraction, Value};
use sqlx::SqlitePool;

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Apply a pasted candidate template. Values the rules cannot read, find ambiguous, or that belong to system or
/// non-editable fields are left for the wizard; a matchmaker's value outranks the candidate's and is never replaced.
pub(super) async fn apply(pool: &SqlitePool, link: &Link, text: &str) -> R {
    let chat_id = link.chat_id;
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    if matchmaking_core::template_filled_lines(&reg, text) == 0 {
        let mut replies = vec![Reply::text(chat_id, loc.pick(
            "The template was empty. Write your answers after each colon and send it again, or answer the questions.",
            "قالب خالی رسید؛ پاسخ‌ها را بعد از هر دونقطه بنویسید و دوباره بفرستید، یا به پرسش‌ها پاسخ دهید.",
        ))];
        if super::registration::active(pool, chat_id).await.map_err(err)? {
            replies.extend(super::registration::resume(pool, link).await?);
        }
        return Ok(replies);
    }
    let mut stored = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
    let initial_field_count = stored.profile.fields.len();
    let RuleExtraction { suggestions, ambiguous } = extract_with_rules(&reg, text, None, &stored.profile);
    let mut saved: Vec<String> = vec![];
    for suggestion in suggestions {
        if ambiguous.contains(&suggestion.field) {
            continue;
        }
        let Some(def) = reg.get(&suggestion.field) else { continue };
        if def.derived
            || system_field(&def.key)
            || !editable(def)
            || matches!(def.kind, FieldKind::Records(_))
            || def.key == "telegram_username"
        {
            continue;
        }
        if reg.validate_value_for(&def.key, &suggestion.value, loc).is_err()
            || field_issue(&reg, &def.key, &suggestion.value).is_some()
        {
            continue;
        }
        if stored.profile.set_with_raw(&def.key, suggestion.value, Provenance::User, Some(suggestion.evidence)) {
            derive_after_save(&mut stored.profile, &def.key);
            saved.push(def.key.clone());
        }
    }
    if let Some(raw) = labelled_raw(&reg, text, "phone") {
        if let Some(phone) = typed_phone(&raw) {
            let value = Value::Text(phone);
            if reg.validate_value_for("phone", &value, loc).is_ok()
                && field_issue(&reg, "phone", &value).is_none()
                && stored.profile.set_with_raw("phone", value, Provenance::User, Some(raw))
            {
                derive_after_save(&mut stored.profile, "phone");
                saved.push("phone".to_string());
            }
        }
    }
    if matches!(stored.profile.get("marital_status"), Some(Value::Text(status)) if status == "never_married")
        && stored.profile.get("has_children").is_none()
        && stored.profile.set("has_children", Value::Bool(false), Provenance::RuleExtracted)
    {
        saved.push("has_children".into());
    }
    if !saved.is_empty() {
        MmRepository::update_profile_data(pool, &stored.profile).await.map_err(err)?;
        for key in &saved {
            MmRepository::audit_as(pool, Actor::Candidate, "update", "profile", &link.profile_id, Some(key)).await;
        }
    }
    super::candidate_jobs::store_note(pool, &link.profile_id, &template_intake_note(&reg, text)).await?;
    let mut out = vec![Reply::text(chat_id, render::template_received_text(loc, saved.len()))];
    if stored.status == "draft" && super::registration::collecting(pool, chat_id).await.map_err(err)? {
        if !super::registration::template_targets(&stored.profile, &reg).is_empty()
            && matches!(crate::mm::autonomy::ai_gate(pool).await, Ok(matchmaking_core::autonomy::AiGate::Open))
        {
            let job_id = super::candidate_jobs::enqueue(pool, link, saved.len(), initial_field_count).await?;
            return Ok(vec![Reply::CandidateJobStatus { chat_id, job_id, text: render::template_progress(loc, 15, saved.len(), None) }]);
        }
        out.extend(super::registration::continue_after_template(pool, link).await?);
    } else {
        out.push(Reply::text(chat_id, render::profile_summary(loc, &stored.profile, &reg)));
        out.extend(super::home::open(pool, link, None).await?);
    }
    Ok(out)
}
