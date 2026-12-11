use super::repository::{MmRepository, StoredProfile};
use crate::state::AppState;
use matchmaking_core::{
    conditions_to_expr, evaluate_preferences as core_evaluate_preferences, preferences_to_ruleset, search,
    validate_preference_for, CompletionContext, CompletionReport, Condition, FieldDef, FieldKind, Locale, MatchOutcome,
    Preference, Profile, Provenance, ValidationIssue, Value,
};
use serde::Serialize;
use std::collections::BTreeMap;
use tauri::{Manager, State};

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn locale_of(raw: &Option<String>) -> Locale {
    Locale::parse_or_default(raw.as_deref().unwrap_or_default())
}

fn profile_not_found(locale: Locale) -> String {
    locale.pick("Profile not found", "پروفایل پیدا نشد").to_string()
}

fn validate_field_def(def: &FieldDef, locale: Locale) -> Result<(), String> {
    let ok_key = !def.key.is_empty()
        && def.key.len() <= 64
        && def.key.chars().next().map_or(false, |c| c.is_ascii_lowercase())
        && def.key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok_key {
        return Err(locale
            .pick(
                "Field key must start with a lowercase letter and contain only a-z, 0-9 and _ (max 64 characters)",
                "کلید فیلد باید با یک حرف کوچک انگلیسی شروع شود و فقط شامل a-z، ارقام 0-9 و _ باشد (حداکثر ۶۴ نویسه)",
            )
            .into());
    }
    if def.label.trim().is_empty() {
        return Err(locale.pick("Field label is required", "برچسب فیلد الزامی است").into());
    }
    if let FieldKind::Choice(o) | FieldKind::MultiChoice(o) = &def.kind {
        if o.is_empty() || o.iter().any(|s| s.trim().is_empty()) {
            return Err(locale
                .pick(
                    "Choice fields need at least one non-empty option",
                    "فیلدهای انتخابی دست‌کم به یک گزینهٔ غیرخالی نیاز دارند",
                )
                .into());
        }
    }
    Ok(())
}

/// The field-definition validator, shared with the staff bot's advanced-config upload.
pub(crate) fn validate_field_def_for_staff(def: &FieldDef, locale: Locale) -> Result<(), String> {
    validate_field_def(def, locale)
}

fn parse_source(s: Option<&str>, locale: Locale) -> Result<Provenance, String> {
    match s.unwrap_or("matchmaker") {
        "matchmaker" => Ok(Provenance::Matchmaker),
        "user" => Ok(Provenance::User),
        "questionnaire" => Ok(Provenance::Questionnaire),
        "ai_inferred" => Ok(Provenance::AiInferred),
        "rule_extracted" => Ok(Provenance::RuleExtracted),
        other => Err(match locale {
            Locale::En => format!("unknown source '{other}'"),
            Locale::Fa => format!("منبع «{other}» ناشناخته است"),
        }),
    }
}

#[derive(Serialize)]
pub struct ProfileView {
    pub id: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub fields: BTreeMap<String, matchmaking_core::profile::Entry>,
    pub completeness: Option<f64>,
    pub missing_required: Vec<String>,
    pub completion: CompletionReport,
    pub issues: Vec<ValidationIssue>,
}

#[derive(Serialize, serde::Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub status: String,
    pub updated_at: String,
    /// The matchmaker's own list shows the full name; it is never used in candidate-facing cards or messages.
    pub name: Option<String>,
    pub age: Option<f64>,
    pub city: Option<String>,
    pub completeness: Option<f64>,
}

#[derive(Serialize)]
pub struct SearchResultRow {
    #[serde(flatten)]
    pub summary: ProfileSummary,
    /// "true" = matches; "unknown" = a filtered field is missing.
    pub match_result: String,
}

fn view(sp: StoredProfile, reg: &matchmaking_core::FieldRegistry, ctx: &CompletionContext) -> ProfileView {
    let report = sp.profile.completion_report(reg, ctx);
    ProfileView {
        completeness: report.completeness,
        missing_required: sp.profile.missing_required(reg),
        completion: report,
        issues: sp.profile.validate(reg),
        id: sp.profile.id,
        status: sp.status,
        created_at: sp.created_at,
        updated_at: sp.updated_at,
        fields: sp.profile.fields,
    }
}

pub(crate) fn summary(sp: &StoredProfile, reg: &matchmaking_core::FieldRegistry, ctx: &CompletionContext) -> ProfileSummary {
    // The display name is a sensitive field by default; show it in the matchmaker's own list but never
    // use sensitive fields anywhere that could leave the device.
    let text = |k: &str| match sp.profile.get(k) {
        Some(Value::Text(t)) => Some(t.clone()),
        _ => None,
    };
    ProfileSummary {
        id: sp.profile.id.clone(),
        status: sp.status.clone(),
        updated_at: sp.updated_at.clone(),
        name: text("full_name"),
        age: match sp.profile.get("age") {
            Some(Value::Num(n)) => Some(*n),
            _ => None,
        },
        city: text("city"),
        completeness: sp.profile.completion_report(reg, ctx).completeness,
    }
}

/// Big Five applicability for one profile, from any questionnaire response whose instrument targets a Big Five field.
async fn completion_ctx(pool: &sqlx::SqlitePool, profile_id: &str) -> Result<CompletionContext, String> {
    let ids = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    Ok(CompletionContext {
        big5_applies: ids.contains(profile_id),
        photo_count: photos.get(profile_id).copied().unwrap_or(0),
    })
}

#[tauri::command]
pub async fn mm_list_fields(state: State<'_, AppState>) -> Result<Vec<FieldDef>, String> {
    list_fields(state.db_manager.pool()).await
}

/// The body of [`mm_list_fields`], over a pool.
pub(crate) async fn list_fields(pool: &sqlx::SqlitePool) -> Result<Vec<FieldDef>, String> {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    Ok(reg.defs().cloned().collect())
}

#[tauri::command]
pub async fn mm_save_field(state: State<'_, AppState>, def: FieldDef, locale: Option<String>) -> Result<(), String> {
    save_field(state.db_manager.pool(), def, locale).await
}

/// The body of [`mm_save_field`], over a pool.
pub(crate) async fn save_field(pool: &sqlx::SqlitePool, def: FieldDef, locale: Option<String>) -> Result<(), String> {
    validate_field_def(&def, locale_of(&locale))?;
    let order = MmRepository::next_field_order(pool).await.map_err(err)?;
    MmRepository::save_field(pool, &def, order).await.map_err(err)?;
    MmRepository::audit(pool, "save_field", "field", &def.key, None).await;
    Ok(())
}

#[tauri::command]
pub async fn mm_create_profile(
    state: State<'_, AppState>,
    values: Option<BTreeMap<String, Value>>,
    locale: Option<String>,
) -> Result<ProfileView, String> {
    create_profile(state.db_manager.pool(), values, locale).await
}

/// The body of [`mm_create_profile`], over a pool.
pub(crate) async fn create_profile(
    pool: &sqlx::SqlitePool,
    values: Option<BTreeMap<String, Value>>,
    locale: Option<String>,
) -> Result<ProfileView, String> {
    let locale = locale_of(&locale);
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut profile = Profile::new(uuid::Uuid::new_v4().to_string());
    let mut keys = vec![];
    for (k, v) in values.unwrap_or_default() {
        reg.validate_value_for(&k, &v, locale).map_err(|e| format!("{k}: {e}"))?;
        profile.set(&k, v, Provenance::Matchmaker);
        keys.push(k);
    }
    MmRepository::insert_profile(pool, &profile).await.map_err(err)?;
    MmRepository::audit(pool, "create", "profile", &profile.id, Some(&keys.join(","))).await;
    let sp = MmRepository::get_profile(pool, &profile.id).await.map_err(err)?.ok_or(locale.pick("Profile not found", "پروفایل پیدا نشد"))?;
    let ctx = completion_ctx(pool, &profile.id).await?;
    Ok(view(sp, &reg, &ctx))
}

/// Set or clear fields. A `null` value clears the field. Returns the updated profile plus the keys
/// that were refused because a higher-trust source already owns them (e.g. AI cannot overwrite a human).
#[derive(Serialize)]
pub struct UpdateResult {
    pub profile: ProfileView,
    pub rejected: Vec<String>,
}

#[tauri::command]
pub async fn mm_update_profile_fields(
    state: State<'_, AppState>,
    id: String,
    values: BTreeMap<String, Option<Value>>,
    source: Option<String>,
    locale: Option<String>,
) -> Result<UpdateResult, String> {
    update_profile_fields(state.db_manager.pool(), id, values, source, locale).await
}

/// The body of [`mm_update_profile_fields`], over a pool.
pub(crate) async fn update_profile_fields(
    pool: &sqlx::SqlitePool,
    id: String,
    values: BTreeMap<String, Option<Value>>,
    source: Option<String>,
    locale: Option<String>,
) -> Result<UpdateResult, String> {
    let locale = locale_of(&locale);
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let source = parse_source(source.as_deref(), locale)?;
    let mut sp = MmRepository::get_profile(pool, &id).await.map_err(err)?.ok_or_else(|| profile_not_found(locale))?;
    let (mut changed, mut rejected) = (vec![], vec![]);
    for (k, v) in values {
        match v {
            Some(v) => {
                reg.validate_value_for(&k, &v, locale).map_err(|e| format!("{k}: {e}"))?;
                if sp.profile.set(&k, v, source) { changed.push(k) } else { rejected.push(k) }
            }
            None => {
                // Clearing is a human action; AI-inferred sources may not erase human-entered data.
                let owner_rank = sp.profile.fields.get(&k).map(|e| e.source.rank());
                if owner_rank.map_or(true, |r| source.rank() >= r) {
                    if sp.profile.fields.remove(&k).is_some() { changed.push(k) }
                } else {
                    rejected.push(k)
                }
            }
        }
    }
    if !changed.is_empty() {
        MmRepository::update_profile_data(pool, &sp.profile).await.map_err(err)?;
        MmRepository::audit(pool, "update", "profile", &id, Some(&changed.join(","))).await;
    }
    let sp = MmRepository::get_profile(pool, &id).await.map_err(err)?.ok_or_else(|| profile_not_found(locale))?;
    let ctx = completion_ctx(pool, &id).await?;
    Ok(UpdateResult { profile: view(sp, &reg, &ctx), rejected })
}

#[tauri::command]
pub async fn mm_get_profile(state: State<'_, AppState>, id: String, locale: Option<String>) -> Result<ProfileView, String> {
    get_profile(state.db_manager.pool(), id, locale).await
}

/// The body of [`mm_get_profile`], over a pool.
pub(crate) async fn get_profile(pool: &sqlx::SqlitePool, id: String, locale: Option<String>) -> Result<ProfileView, String> {
    let locale = locale_of(&locale);
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let sp = MmRepository::get_profile(pool, &id).await.map_err(err)?.ok_or_else(|| profile_not_found(locale))?;
    let ctx = completion_ctx(pool, &id).await?;
    Ok(view(sp, &reg, &ctx))
}

#[tauri::command]
pub async fn mm_list_profiles(
    state: State<'_, AppState>,
    include_deactivated: Option<bool>,
) -> Result<Vec<ProfileSummary>, String> {
    list_profiles(state.db_manager.pool(), include_deactivated).await
}

/// The body of [`mm_list_profiles`], over a pool.
pub(crate) async fn list_profiles(
    pool: &sqlx::SqlitePool,
    include_deactivated: Option<bool>,
) -> Result<Vec<ProfileSummary>, String> {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let all = MmRepository::list_profiles(pool, include_deactivated.unwrap_or(false)).await.map_err(err)?;
    let big5 = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    Ok(all
        .iter()
        .map(|sp| summary(sp, &reg, &CompletionContext {
            big5_applies: big5.contains(&sp.profile.id),
            photo_count: photos.get(&sp.profile.id).copied().unwrap_or(0),
        }))
        .collect())
}

#[tauri::command]
pub async fn mm_search_profiles(
    state: State<'_, AppState>,
    conditions: Vec<Condition>,
    include_unknown: Option<bool>,
    include_deactivated: Option<bool>,
    locale: Option<String>,
) -> Result<Vec<SearchResultRow>, String> {
    search_profiles(state.db_manager.pool(), conditions, include_unknown, include_deactivated, locale).await
}

/// The body of [`mm_search_profiles`], over a pool.
pub(crate) async fn search_profiles(
    pool: &sqlx::SqlitePool,
    conditions: Vec<Condition>,
    include_unknown: Option<bool>,
    include_deactivated: Option<bool>,
    locale: Option<String>,
) -> Result<Vec<SearchResultRow>, String> {
    let locale = locale_of(&locale);
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    for c in &conditions {
        match reg.get(&c.field) {
            None => {
                return Err(match locale {
                    Locale::En => format!("unknown field '{}'", c.field),
                    Locale::Fa => format!("فیلد «{}» ناشناخته است", c.field),
                })
            }
            Some(d) if matches!(d.kind, FieldKind::Records(_)) => {
                return Err(match locale {
                    Locale::En => format!("'{}' cannot be used as a search condition", d.label),
                    Locale::Fa => format!("«{}» را نمی‌توان به‌عنوان شرط جست‌وجو به کار برد", d.label),
                })
            }
            Some(_) => {}
        }
    }
    let filter = conditions_to_expr(&conditions)?;
    let stored = MmRepository::list_profiles(pool, include_deactivated.unwrap_or(false)).await.map_err(err)?;
    let profiles: Vec<Profile> = stored.iter().map(|s| s.profile.clone()).collect();
    let hits = search(&profiles, &filter, include_unknown.unwrap_or(false));
    let by_id: BTreeMap<&str, &StoredProfile> = stored.iter().map(|s| (s.profile.id.as_str(), s)).collect();
    let big5 = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    Ok(hits
        .into_iter()
        .filter_map(|h| {
            by_id.get(h.profile_id.as_str()).map(|sp| SearchResultRow {
                summary: summary(sp, &reg, &CompletionContext {
                    big5_applies: big5.contains(&sp.profile.id),
                    photo_count: photos.get(&sp.profile.id).copied().unwrap_or(0),
                }),
                match_result: format!("{:?}", h.result).to_lowercase(),
            })
        })
        .collect())
}

/// Deactivate (hide from search/matching, keep data) or reactivate a profile.
#[tauri::command]
pub async fn mm_set_profile_active(
    state: State<'_, AppState>,
    id: String,
    active: bool,
    locale: Option<String>,
) -> Result<(), String> {
    set_profile_active(state.db_manager.pool(), id, active, locale).await
}

/// The body of [`mm_set_profile_active`], over a pool.
pub(crate) async fn set_profile_active(
    pool: &sqlx::SqlitePool,
    id: String,
    active: bool,
    locale: Option<String>,
) -> Result<(), String> {
    let n = MmRepository::set_status(pool, &id, if active { "active" } else { "deactivated" }).await.map_err(err)?;
    if n == 0 {
        return Err(profile_not_found(locale_of(&locale)));
    }
    MmRepository::audit(pool, if active { "reactivate" } else { "deactivate" }, "profile", &id, None).await;
    Ok(())
}

/// Permanently delete a profile.
#[tauri::command]
pub async fn mm_delete_profile(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    id: String,
    locale: Option<String>,
) -> Result<(), String> {
    delete_profile(state.db_manager.pool(), &app, id, locale).await
}

/// The body of [`mm_delete_profile`], over a pool.
pub(crate) async fn delete_profile(
    pool: &sqlx::SqlitePool,
    app: &tauri::AppHandle,
    id: String,
    locale: Option<String>,
) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let store = super::photo_repo::PhotoStore::new(super::photo_repo::photos_dir(&dir));
    let n = super::erase::erase_profile(pool, &store, &id).await?;
    if n == 0 {
        return Err(profile_not_found(locale_of(&locale)));
    }
    MmRepository::audit(pool, "delete", "profile", &id, None).await;
    Ok(())
}

const MAX_PREFERENCES: usize = 100;

#[tauri::command]
pub async fn mm_get_preferences(state: State<'_, AppState>, profile_id: String) -> Result<Vec<Preference>, String> {
    get_preferences(state.db_manager.pool(), profile_id).await
}

/// The body of [`mm_get_preferences`], over a pool.
pub(crate) async fn get_preferences(pool: &sqlx::SqlitePool, profile_id: String) -> Result<Vec<Preference>, String> {
    MmRepository::get_preferences(pool, &profile_id).await.map_err(err)
}

/// Replace a person's partner preferences. Every preference is validated against the field registry;
/// nothing is saved if any is invalid. Returns the saved list (ids are assigned to new items).
#[tauri::command]
pub async fn mm_save_preferences(
    state: State<'_, AppState>,
    profile_id: String,
    items: Vec<Preference>,
    locale: Option<String>,
) -> Result<Vec<Preference>, String> {
    save_preferences(state.db_manager.pool(), profile_id, items, locale).await
}

/// The body of [`mm_save_preferences`], over a pool.
pub(crate) async fn save_preferences(
    pool: &sqlx::SqlitePool,
    profile_id: String,
    items: Vec<Preference>,
    locale: Option<String>,
) -> Result<Vec<Preference>, String> {
    let locale = locale_of(&locale);
    if items.len() > MAX_PREFERENCES {
        return Err(match locale {
            Locale::En => format!("At most {MAX_PREFERENCES} preferences per profile"),
            Locale::Fa => format!("حداکثر {} ترجیح برای هر پروفایل مجاز است", matchmaking_core::localize_digits(locale, &MAX_PREFERENCES.to_string())),
        });
    }
    MmRepository::get_profile(pool, &profile_id).await.map_err(err)?.ok_or_else(|| profile_not_found(locale))?;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let mut items = items;
    let mut seen = std::collections::BTreeSet::new();
    for p in items.iter_mut() {
        if p.id.trim().is_empty() {
            p.id = uuid::Uuid::new_v4().to_string();
        }
        if !seen.insert(p.id.clone()) {
            return Err(locale.pick("Duplicate preference id", "شناسهٔ ترجیح تکراری است").into());
        }
        validate_preference_for(p, &reg, locale)?;
    }
    preferences_to_ruleset(&items, 1)?; // must compile into rules
    MmRepository::save_preferences(pool, &profile_id, &items).await.map_err(err)?;
    // Count only: preferences can reveal sensitive information.
    MmRepository::audit(pool, "update_preferences", "profile", &profile_id, Some(&format!("{} items", items.len()))).await;
    Ok(items)
}

/// Dry run: how well does `candidate_id` fit `profile_id`'s preferences? (One direction only; mutual
/// matching and ranking arrive with the rule engine milestone.)
#[tauri::command]
pub async fn mm_evaluate_preferences(
    state: State<'_, AppState>,
    profile_id: String,
    candidate_id: String,
    locale: Option<String>,
) -> Result<MatchOutcome, String> {
    evaluate_preferences(state.db_manager.pool(), profile_id, candidate_id, locale).await
}

/// The body of [`mm_evaluate_preferences`], over a pool.
pub(crate) async fn evaluate_preferences(
    pool: &sqlx::SqlitePool,
    profile_id: String,
    candidate_id: String,
    locale: Option<String>,
) -> Result<MatchOutcome, String> {
    let locale = locale_of(&locale);
    let owner = MmRepository::get_profile(pool, &profile_id).await.map_err(err)?.ok_or_else(|| profile_not_found(locale))?;
    let cand = MmRepository::get_profile(pool, &candidate_id)
        .await
        .map_err(err)?
        .ok_or_else(|| locale.pick("Candidate not found", "نامزد پیدا نشد").to_string())?;
    let prefs = MmRepository::get_preferences(pool, &profile_id).await.map_err(err)?;
    core_evaluate_preferences(&prefs, &owner.profile, &cand.profile)
}
