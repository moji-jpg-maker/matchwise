//! Candidate profile-template intake: a pasted template fills the fields the local rules can read, then the
//! registration wizard asks only what is still missing.

use super::engine::{derive_after_save, editable, typed_phone};
use super::registration::system_field;
use super::render;
use super::repo::Link;
use super::types::Reply;
use crate::mm::repository::MmRepository;
use matchmaking_core::{extract_with_rules, labelled_raw, Actor, FieldKind, Provenance, RuleExtraction, Value};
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
    let mut stored = MmRepository::get_profile(pool, &link.profile_id).await.map_err(err)?.ok_or("Profile not found")?;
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
        if reg.validate_value_for(&def.key, &suggestion.value, loc).is_err() {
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
                && stored.profile.set_with_raw("phone", value, Provenance::User, Some(raw))
            {
                derive_after_save(&mut stored.profile, "phone");
                saved.push("phone".to_string());
            }
        }
    }
    if !saved.is_empty() {
        MmRepository::update_profile_data(pool, &stored.profile).await.map_err(err)?;
        for key in &saved {
            MmRepository::audit_as(pool, Actor::Candidate, "update", "profile", &link.profile_id, Some(key)).await;
        }
    }
    let mut out = vec![Reply::text(chat_id, render::template_received_text(loc, saved.len()))];
    if stored.status == "draft" && super::registration::collecting(pool, chat_id).await.map_err(err)? {
        out.extend(super::registration::continue_after_template(pool, link).await?);
    } else {
        out.push(Reply::text(chat_id, render::profile_summary(loc, &stored.profile, &reg)));
        out.extend(super::home::open(pool, link, None).await?);
    }
    Ok(out)
}
