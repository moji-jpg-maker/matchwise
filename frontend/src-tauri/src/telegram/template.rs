//! Candidate profile-template intake: a pasted template fills the fields the local rules can read, then the
//! registration wizard asks only what is still missing.

use super::engine::{derive_after_save, editable, typed_phone};
use super::registration::system_field;
use super::render;
use super::repo::Link;
use super::types::Reply;
use crate::mm::repository::MmRepository;
use matchmaking_core::{extract_with_rules, field_issue, labelled_raw, template_intake_note, FieldKind, Provenance, RuleExtraction, Value};
use sha2::{Digest, Sha256};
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
    let normalized = text.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    let hash = format!("{:x}", Sha256::digest(normalized.as_bytes()));
    let now = super::repo::now_str();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let (status, data): (String, String) = sqlx::query_as("SELECT status, data FROM mm_profiles WHERE id = ? AND org_id = ?")
        .bind(&link.profile_id).bind(crate::mm::repository::ORG)
        .fetch_one(&mut *tx).await.map_err(err)?;
    let inserted = sqlx::query("INSERT INTO mm_template_applications (profile_id, template_hash, created_at) VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
        .bind(&link.profile_id).bind(&hash).bind(&now).execute(&mut *tx).await.map_err(err)?;
    if inserted.rows_affected() == 0 {
        tx.rollback().await.map_err(err)?;
        return Ok(vec![Reply::text(chat_id, loc.pick("This template was already saved.", "این قالب قبلاً ذخیره شده است."))]);
    }
    let mut profile = matchmaking_core::Profile {
        id: link.profile_id.clone(),
        fields: serde_json::from_str(&data).map_err(err)?,
    };
    let initial_field_count = profile.fields.len();
    let RuleExtraction { suggestions, ambiguous } = extract_with_rules(&reg, text, None, &profile);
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
        if profile.set_with_raw(&def.key, suggestion.value, Provenance::User, Some(suggestion.evidence)) {
            derive_after_save(&mut profile, &def.key);
            saved.push(def.key.clone());
        }
    }
    if let Some(raw) = labelled_raw(&reg, text, "phone") {
        if let Some(phone) = typed_phone(&raw) {
            let value = Value::Text(phone);
            if reg.validate_value_for("phone", &value, loc).is_ok()
                && field_issue(&reg, "phone", &value).is_none()
                && profile.set_with_raw("phone", value, Provenance::User, Some(raw))
            {
                derive_after_save(&mut profile, "phone");
                saved.push("phone".to_string());
            }
        }
    }
    if matches!(profile.get("marital_status"), Some(Value::Text(status)) if status == "never_married")
        && profile.get("has_children").is_none()
        && profile.set("has_children", Value::Bool(false), Provenance::RuleExtracted)
    {
        saved.push("has_children".into());
    }
    if matches!(profile.get("has_children"), Some(Value::Bool(false)))
        && profile.get("children_count").is_none()
    {
        derive_after_save(&mut profile, "has_children");
        saved.push("children_count".into());
    }
    if !saved.is_empty() {
        sqlx::query("UPDATE mm_profiles SET data = ?, updated_at = ? WHERE id = ? AND org_id = ?")
            .bind(serde_json::to_string(&profile.fields).map_err(err)?).bind(&now)
            .bind(&link.profile_id).bind(crate::mm::repository::ORG).execute(&mut *tx).await.map_err(err)?;
        sqlx::query("INSERT INTO mm_audit_log (org_id, actor, action, entity, entity_id, detail, at) VALUES (?, 'candidate', 'update', 'profile', ?, 'template', ?)")
            .bind(crate::mm::repository::ORG).bind(&link.profile_id).bind(&now).execute(&mut *tx).await.map_err(err)?;
        sqlx::query("INSERT INTO mm_activity (audience, profile_id, kind, dedupe_key, created_at, updated_at) VALUES ('candidate', ?, 'template_saved', ?, ?, ?)")
            .bind(&link.profile_id).bind(format!("template:{}:{hash}", link.profile_id))
            .bind(&now).bind(&now).execute(&mut *tx).await.map_err(err)?;
    }
    super::candidate_jobs::store_note(&mut *tx, &link.profile_id, &template_intake_note(&reg, text)).await?;
    tx.commit().await.map_err(err)?;
    let mut out = vec![Reply::text(chat_id, render::template_received_text(loc, saved.len()))];
    if status == "draft" && super::registration::collecting(pool, chat_id).await.map_err(err)? {
        if !super::registration::template_targets(&profile, &reg).is_empty()
            && matches!(crate::mm::autonomy::ai_gate(pool).await, Ok(matchmaking_core::autonomy::AiGate::Open))
        {
            let job_id = super::candidate_jobs::enqueue(pool, link, saved.len(), initial_field_count).await?;
            return Ok(vec![Reply::CandidateJobStatus { chat_id, job_id, text: render::template_progress(loc, 15, saved.len(), None) }]);
        }
        out.extend(super::registration::continue_after_template(pool, link).await?);
    } else {
        let context = super::engine::completion_ctx(pool, &link.profile_id).await?;
        out.push(Reply::text(chat_id, render::profile_summary(loc, &profile, &reg, &context)));
        out.extend(super::home::open(pool, link, None).await?);
    }
    Ok(out)
}
