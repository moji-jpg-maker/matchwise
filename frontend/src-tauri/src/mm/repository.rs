use chrono::Utc;
use matchmaking_core::{FieldDef, FieldKind, FieldRegistry, Preference, Profile, RuleSet};
use sqlx::{Row, SqlitePool};

pub const ORG: &str = "default";

/// Version of the default field set. v1 = first M1 release (no `children`), v2 = adds `children`, curated order, v3 = adds the Big Five score fields written by the Mini-IPIP questionnaire, v4 = backfills Persian labels (`label_fa`) on stored default fields, v5 = reclassifies sensitivity (only full_name/telegram_username/phone) and required flags, and appends `not_applicable` options, v6 = canonical Persian labels, `partner_preferences`/`telegram_phone`/`profile_completed_at`, and four never-shared fields.
const FIELD_SEED_VERSION: i64 = 6;

const NOT_APPLICABLE: &str = "not_applicable";

/// The previously shipped Persian label of a default field, and the canonical label that replaces it. A stored
/// label is only renamed when it still equals the old value, so a matchmaker's customization is preserved.
const PERSIAN_LABEL_RENAMES: &[(&str, &str, &str)] = &[
    ("date_of_birth", "تاریخ تولد (سال-ماه-روز)", "تاریخ تولد"),
    ("education", "سطح تحصیلات", "تحصیلات"),
    ("occupation", "شغل", "وضعیت و نوع شغل"),
    ("height_cm", "قد (سانتی‌متر)", "قد"),
    ("weight_kg", "وزن (کیلوگرم)", "وزن"),
    ("religiosity", "میزان پایبندی دینی", "اعتقادات مذهبی"),
    ("children_count", "تعداد فرزندان", "تعداد فرزند"),
    ("family_origin", "اصالت خانوادگی", "اصالت"),
    ("health_notes", "اطلاعات سلامت", "وضعیت سلامتی شما"),
    ("smoking", "مصرف دخانیات", "میزان استفاده از سیگار"),
    ("financial_situation", "وضعیت مالی", "توضیحاتی در مورد شرایط مالی خودم"),
    ("province", "استان / منطقه", "استان محل سکونت"),
    ("about", "درباره / توضیحات آزاد", "مشخصات روانشناختی خودم"),
    ("phone", "شماره تلفن اصلی", "شماره خط اصلی من"),
    ("telegram_username", "نام کاربری تلگرام", "آی دی من در تلگرام"),
];

fn backfill_persian_labels(stored: &mut FieldDef, default: &FieldDef) -> bool {
    let mut changed = false;
    if stored.label_fa.is_none() && default.label_fa.is_some() {
        stored.label_fa = default.label_fa.clone();
        changed = true;
    }
    if let Some((_, old, new)) = PERSIAN_LABEL_RENAMES.iter().find(|(key, _, _)| *key == stored.key.as_str()) {
        if stored.label_fa.as_deref() == Some(*old) {
            stored.label_fa = Some((*new).to_string());
            changed = true;
        }
    }
    if let (FieldKind::Records(stored_subs), FieldKind::Records(default_subs)) = (&mut stored.kind, &default.kind) {
        for sub in stored_subs.iter_mut() {
            if let Some(default_sub) = default_subs.iter().find(|candidate| candidate.key == sub.key) {
                changed |= backfill_persian_labels(sub, default_sub);
            }
        }
    }
    changed
}

/// Overwrite the default keys' `sensitive`/`required` flags with the current policy, append the
/// `not_applicable` option where the policy adds it, and recurse into nested record definitions.
/// Labels, kinds, custom options and matchmaker-created fields are left untouched.
fn backfill_default_flags(stored: &mut FieldDef, default: &FieldDef) -> bool {
    let mut changed = false;
    if stored.sensitive != default.sensitive {
        stored.sensitive = default.sensitive;
        changed = true;
    }
    if stored.required != default.required {
        stored.required = default.required;
        changed = true;
    }
    if matches!(stored.key.as_str(), "employment_status" | "religiosity") {
        if let FieldKind::Choice(opts) = &mut stored.kind {
            if !opts.iter().any(|o| o == NOT_APPLICABLE) {
                opts.push(NOT_APPLICABLE.to_string());
                changed = true;
            }
        }
    }
    if let (FieldKind::Records(stored_subs), FieldKind::Records(default_subs)) = (&mut stored.kind, &default.kind) {
        for sub in stored_subs.iter_mut() {
            if let Some(default_sub) = default_subs.iter().find(|candidate| candidate.key == sub.key) {
                changed |= backfill_default_flags(sub, default_sub);
            }
        }
    }
    changed
}

pub struct MmRepository;

pub struct StoredProfile {
    pub profile: Profile,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

fn bad(msg: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(msg.into())
}

impl MmRepository {
    /// Load the field registry. Default fields are seeded (insert-or-ignore, so a matchmaker's edits to an
    /// existing field are never overwritten) whenever the stored seed version is older than
    /// `FIELD_SEED_VERSION`. Bump that constant when the default set gains a field.
    pub async fn registry(pool: &SqlitePool) -> Result<FieldRegistry, sqlx::Error> {
        let seeded: i64 = sqlx::query_scalar::<_, String>("SELECT value FROM mm_meta WHERE org_id = ? AND key = 'fields_seed_version'")
            .bind(ORG)
            .fetch_optional(pool)
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if seeded < FIELD_SEED_VERSION {
            let defaults = matchmaking_core::default_registry();
            let mut tx = pool.begin().await?;
            for (i, def) in defaults.defs().enumerate() {
                let json = serde_json::to_string(def).map_err(|e| bad(e.to_string()))?;
                sqlx::query("INSERT OR IGNORE INTO mm_field_definitions (org_id, key, definition, sort_order) VALUES (?, ?, ?, ?)")
                    .bind(ORG)
                    .bind(&def.key)
                    .bind(json)
                    .bind(i as i64)
                    .execute(&mut *tx)
                    .await?;
                // Default fields follow the curated order (earlier versions sorted them alphabetically).
                sqlx::query("UPDATE mm_field_definitions SET sort_order = ? WHERE org_id = ? AND key = ?")
                    .bind(i as i64)
                    .bind(ORG)
                    .bind(&def.key)
                    .execute(&mut *tx)
                    .await?;
                let stored_json: Option<String> = sqlx::query_scalar("SELECT definition FROM mm_field_definitions WHERE org_id = ? AND key = ?")
                    .bind(ORG)
                    .bind(&def.key)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some(stored_json) = stored_json {
                    if let Ok(mut stored) = serde_json::from_str::<FieldDef>(&stored_json) {
                        let labels = backfill_persian_labels(&mut stored, def);
                        let flags = backfill_default_flags(&mut stored, def);
                        if labels || flags {
                            let updated = serde_json::to_string(&stored).map_err(|e| bad(e.to_string()))?;
                            sqlx::query("UPDATE mm_field_definitions SET definition = ? WHERE org_id = ? AND key = ?")
                                .bind(updated)
                                .bind(ORG)
                                .bind(&def.key)
                                .execute(&mut *tx)
                                .await?;
                        }
                    }
                }
            }
            // Matchmaker-defined fields come after the defaults.
            sqlx::query("UPDATE mm_field_definitions SET sort_order = sort_order + 1000 WHERE org_id = ? AND sort_order < 1000 AND key NOT IN (SELECT value FROM json_each(?))")
                .bind(ORG)
                .bind(serde_json::to_string(&defaults.keys().collect::<Vec<_>>()).map_err(|e| bad(e.to_string()))?)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO mm_meta (org_id, key, value) VALUES (?, 'fields_seed_version', ?) ON CONFLICT(org_id, key) DO UPDATE SET value = excluded.value")
                .bind(ORG)
                .bind(FIELD_SEED_VERSION.to_string())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        let rows = sqlx::query("SELECT definition FROM mm_field_definitions WHERE org_id = ? ORDER BY sort_order, key")
            .bind(ORG)
            .fetch_all(pool)
            .await?;
        let mut reg = FieldRegistry::new();
        for r in rows {
            let json: String = r.get("definition");
            let def: FieldDef = serde_json::from_str(&json).map_err(|e| bad(e.to_string()))?;
            reg.register(def);
        }
        Ok(reg)
    }

    pub async fn save_field(pool: &SqlitePool, def: &FieldDef, sort_order: i64) -> Result<(), sqlx::Error> {
        let json = serde_json::to_string(def).map_err(|e| bad(e.to_string()))?;
        sqlx::query(
            "INSERT INTO mm_field_definitions (org_id, key, definition, sort_order) VALUES (?, ?, ?, ?)
             ON CONFLICT(org_id, key) DO UPDATE SET definition = excluded.definition",
        )
        .bind(ORG)
        .bind(&def.key)
        .bind(json)
        .bind(sort_order)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn next_field_order(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
        let n: Option<i64> = sqlx::query_scalar("SELECT max(sort_order) FROM mm_field_definitions WHERE org_id = ?")
            .bind(ORG)
            .fetch_one(pool)
            .await?;
        Ok(n.unwrap_or(-1) + 1)
    }

    /// Insert a new profile. Takes any executor so it can join a caller's transaction (bulk intake writes the
    /// profile and its source note together).
    pub async fn insert_profile<'e, E>(executor: E, profile: &Profile) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        Self::insert_profile_with_status(executor, profile, "active").await
    }

    /// Insert a profile with an explicit status. Self-registration creates a `draft` that is invisible to every
    /// matching and scheduling path until it is finished.
    pub async fn insert_profile_with_status<'e, E>(executor: E, profile: &Profile, status: &str) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        let now = Utc::now().to_rfc3339();
        let data = serde_json::to_string(&profile.fields).map_err(|e| bad(e.to_string()))?;
        sqlx::query("INSERT INTO mm_profiles (id, org_id, data, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&profile.id)
            .bind(ORG)
            .bind(data)
            .bind(status)
            .bind(&now)
            .bind(&now)
            .execute(executor)
            .await?;
        Ok(())
    }

    pub async fn update_profile_data(pool: &SqlitePool, profile: &Profile) -> Result<(), sqlx::Error> {
        let data = serde_json::to_string(&profile.fields).map_err(|e| bad(e.to_string()))?;
        sqlx::query("UPDATE mm_profiles SET data = ?, updated_at = ? WHERE id = ? AND org_id = ?")
            .bind(data)
            .bind(Utc::now().to_rfc3339())
            .bind(&profile.id)
            .bind(ORG)
            .execute(pool)
            .await?;
        Ok(())
    }

    fn from_row(r: &sqlx::sqlite::SqliteRow) -> Result<StoredProfile, sqlx::Error> {
        let id: String = r.get("id");
        let data: String = r.get("data");
        let fields = serde_json::from_str(&data).map_err(|e| bad(format!("profile {id}: {e}")))?;
        Ok(StoredProfile {
            profile: Profile { id, fields },
            status: r.get("status"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        })
    }

    pub async fn get_profile(pool: &SqlitePool, id: &str) -> Result<Option<StoredProfile>, sqlx::Error> {
        let row = sqlx::query("SELECT id, data, status, created_at, updated_at FROM mm_profiles WHERE id = ? AND org_id = ?")
            .bind(id)
            .bind(ORG)
            .fetch_optional(pool)
            .await?;
        row.as_ref().map(Self::from_row).transpose()
    }

    pub async fn list_profiles(pool: &SqlitePool, include_deactivated: bool) -> Result<Vec<StoredProfile>, sqlx::Error> {
        let sql = if include_deactivated {
            "SELECT id, data, status, created_at, updated_at FROM mm_profiles WHERE org_id = ? ORDER BY updated_at DESC"
        } else {
            "SELECT id, data, status, created_at, updated_at FROM mm_profiles WHERE org_id = ? AND status = 'active' ORDER BY updated_at DESC"
        };
        let rows = sqlx::query(sql).bind(ORG).fetch_all(pool).await?;
        rows.iter().map(Self::from_row).collect()
    }

    pub async fn set_status(pool: &SqlitePool, id: &str, status: &str) -> Result<u64, sqlx::Error> {
        let r = sqlx::query("UPDATE mm_profiles SET status = ?, updated_at = ? WHERE id = ? AND org_id = ?")
            .bind(status)
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .bind(ORG)
            .execute(pool)
            .await?;
        Ok(r.rows_affected())
    }

    pub async fn delete_profile(pool: &SqlitePool, id: &str) -> Result<u64, sqlx::Error> {
        // The AI call log is not linked by a foreign key (it records what left the computer): clear it explicitly.
        let _ = sqlx::query("DELETE FROM mm_ai_log WHERE profile_a = ? OR profile_b = ?").bind(id).bind(id).execute(pool).await;
        // Deleting a profile deletes the raw text it was created from: the source goes with the person.
        let _ = sqlx::query("DELETE FROM mm_intake_notes WHERE profile_id = ?").bind(id).execute(pool).await;
        let r = sqlx::query("DELETE FROM mm_profiles WHERE id = ? AND org_id = ?")
            .bind(id)
            .bind(ORG)
            .execute(pool)
            .await?;
        Ok(r.rows_affected())
    }

    pub async fn get_preferences(pool: &SqlitePool, profile_id: &str) -> Result<Vec<Preference>, sqlx::Error> {
        let data: Option<String> = sqlx::query_scalar("SELECT data FROM mm_preferences WHERE profile_id = ? AND org_id = ?")
            .bind(profile_id)
            .bind(ORG)
            .fetch_optional(pool)
            .await?;
        match data {
            Some(d) => serde_json::from_str(&d).map_err(|e| bad(format!("preferences of {profile_id}: {e}"))),
            None => Ok(vec![]),
        }
    }

    pub async fn save_preferences(pool: &SqlitePool, profile_id: &str, prefs: &[Preference]) -> Result<(), sqlx::Error> {
        let data = serde_json::to_string(prefs).map_err(|e| bad(e.to_string()))?;
        sqlx::query(
            "INSERT INTO mm_preferences (profile_id, org_id, data, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(profile_id) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(profile_id)
        .bind(ORG)
        .bind(data)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Append an audit entry. `detail` must never contain field values.
    pub async fn audit(pool: &SqlitePool, action: &str, entity: &str, entity_id: &str, detail: Option<&str>) {
        Self::audit_as(pool, matchmaking_core::autonomy::Actor::Matchmaker, action, entity, entity_id, detail).await;
    }

    /// Like [`audit`](Self::audit), recording who acted: the matchmaker, the system or an agent run.
    pub async fn audit_as(pool: &SqlitePool, actor: matchmaking_core::autonomy::Actor, action: &str, entity: &str, entity_id: &str, detail: Option<&str>) {
        let res = sqlx::query("INSERT INTO mm_audit_log (org_id, actor, action, entity, entity_id, detail, at) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(ORG)
            .bind(actor.as_text())
            .bind(action)
            .bind(entity)
            .bind(entity_id)
            .bind(detail)
            .bind(Utc::now().to_rfc3339())
            .execute(pool)
            .await;
        if let Err(e) = res {
            log::warn!("audit log write failed: {e}");
        }
    }
}

pub struct RuleSetRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub current_version: u32,
    pub archived: bool,
    /// The scoring config the rule set reads its scorecards with. `None` until the backfill has run.
    pub scoring_config_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub struct VersionRow {
    pub version: u32,
    pub created_at: String,
    pub note: Option<String>,
}

impl MmRepository {
    /// Profiles that have a questionnaire response whose instrument targets a Big Five field. Used to
    /// decide Big Five applicability for completion without a per-profile query.
    pub async fn big5_applicable_profile_ids(pool: &SqlitePool) -> Result<std::collections::HashSet<String>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT r.profile_id, i.definition FROM mm_questionnaire_responses r
             JOIN mm_instruments i ON i.key = r.instrument_key AND i.version = r.instrument_version
             WHERE i.org_id = ?",
        )
        .bind(ORG)
        .fetch_all(pool)
        .await?;
        let mut out = std::collections::HashSet::new();
        for r in rows {
            let profile_id: String = r.get("profile_id");
            let def: String = r.get("definition");
            if let Ok(instrument) = serde_json::from_str::<matchmaking_core::Instrument>(&def) {
                if instrument.subscales.iter().any(|s| s.field.starts_with("big5_")) {
                    out.insert(profile_id);
                }
            }
        }
        Ok(out)
    }

    /// Preferences of every profile, keyed by profile id (used when ranking many candidates).
    pub async fn all_preferences(pool: &SqlitePool) -> Result<std::collections::HashMap<String, Vec<Preference>>, sqlx::Error> {
        let rows = sqlx::query("SELECT profile_id, data FROM mm_preferences WHERE org_id = ?").bind(ORG).fetch_all(pool).await?;
        let mut out = std::collections::HashMap::new();
        for r in rows {
            let id: String = r.get("profile_id");
            let data: String = r.get("data");
            let prefs: Vec<Preference> = serde_json::from_str(&data).map_err(|e| bad(format!("preferences of {id}: {e}")))?;
            out.insert(id, prefs);
        }
        Ok(out)
    }

    fn rule_set_row(r: &sqlx::sqlite::SqliteRow) -> RuleSetRow {
        RuleSetRow {
            id: r.get("id"),
            name: r.get("name"),
            description: r.get("description"),
            current_version: r.get::<i64, _>("current_version") as u32,
            archived: r.get::<i64, _>("archived") != 0,
            scoring_config_id: r.get("scoring_config_id"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }

    /// Create the starter rule set once (a marker prevents re-creating it after a matchmaker removes it).
    pub async fn ensure_default_rule_set(pool: &SqlitePool) -> Result<(), sqlx::Error> {
        let seeded: Option<String> = sqlx::query_scalar("SELECT value FROM mm_meta WHERE org_id = ? AND key = 'rule_sets_seeded'")
            .bind(ORG)
            .fetch_optional(pool)
            .await?;
        if seeded.is_some() {
            return Ok(());
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_rule_sets WHERE org_id = ?").bind(ORG).fetch_one(pool).await?;
        if count == 0 {
            let def = matchmaking_core::default_ruleset();
            Self::create_rule_set(pool, &def.name.clone(), "Starter rules: edit freely. Every save creates a new version.", &def, Some("Starter rule set")).await?;
        }
        sqlx::query("INSERT OR REPLACE INTO mm_meta (org_id, key, value) VALUES (?, 'rule_sets_seeded', '1')").bind(ORG).execute(pool).await?;
        Ok(())
    }

    pub async fn list_rule_sets(pool: &SqlitePool, include_archived: bool) -> Result<Vec<(RuleSetRow, usize)>, sqlx::Error> {
        let sql = "SELECT s.id, s.name, s.description, s.current_version, s.archived, s.scoring_config_id, s.created_at, s.updated_at, v.definition
                   FROM mm_rule_sets s JOIN mm_rule_set_versions v ON v.rule_set_id = s.id AND v.version = s.current_version
                   WHERE s.org_id = ? AND (? OR s.archived = 0) ORDER BY s.name";
        let rows = sqlx::query(sql).bind(ORG).bind(include_archived).fetch_all(pool).await?;
        rows.iter()
            .map(|r| {
                let def: RuleSet = serde_json::from_str(&r.get::<String, _>("definition")).map_err(|e| bad(e.to_string()))?;
                Ok((Self::rule_set_row(r), def.rules.len()))
            })
            .collect()
    }

    /// Fetch one rule set at `version` (the current version if None) with its version history.
    pub async fn get_rule_set(
        pool: &SqlitePool,
        id: &str,
        version: Option<u32>,
    ) -> Result<Option<(RuleSetRow, RuleSet, Vec<VersionRow>)>, sqlx::Error> {
        let Some(row) = sqlx::query("SELECT id, name, description, current_version, archived, scoring_config_id, created_at, updated_at FROM mm_rule_sets WHERE id = ? AND org_id = ?")
            .bind(id)
            .bind(ORG)
            .fetch_optional(pool)
            .await?
        else {
            return Ok(None);
        };
        let meta = Self::rule_set_row(&row);
        let v = version.unwrap_or(meta.current_version);
        let Some(def) = sqlx::query_scalar::<_, String>("SELECT definition FROM mm_rule_set_versions WHERE rule_set_id = ? AND version = ?")
            .bind(id)
            .bind(v as i64)
            .fetch_optional(pool)
            .await?
        else {
            return Ok(None);
        };
        let def: RuleSet = serde_json::from_str(&def).map_err(|e| bad(e.to_string()))?;
        let versions = sqlx::query("SELECT version, created_at, note FROM mm_rule_set_versions WHERE rule_set_id = ? ORDER BY version DESC")
            .bind(id)
            .fetch_all(pool)
            .await?
            .iter()
            .map(|r| VersionRow { version: r.get::<i64, _>("version") as u32, created_at: r.get("created_at"), note: r.get("note") })
            .collect();
        Ok(Some((meta, def, versions)))
    }

    pub async fn get_rule_set_name(pool: &SqlitePool, id: &str) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT name FROM mm_rule_sets WHERE id = ? AND org_id = ?").bind(id).bind(ORG).fetch_optional(pool).await
    }

    pub async fn rule_set_name_taken(pool: &SqlitePool, name: &str, except_id: Option<&str>) -> Result<bool, sqlx::Error> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_rule_sets WHERE org_id = ? AND name = ? AND id != ?")
            .bind(ORG)
            .bind(name)
            .bind(except_id.unwrap_or(""))
            .fetch_one(pool)
            .await?;
        Ok(n > 0)
    }

    pub async fn create_rule_set(pool: &SqlitePool, name: &str, description: &str, def: &RuleSet, note: Option<&str>) -> Result<String, sqlx::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let mut def = def.clone();
        def.name = name.to_string();
        def.version = 1;
        let json = serde_json::to_string(&def).map_err(|e| bad(e.to_string()))?;
        let mut tx = pool.begin().await?;
        sqlx::query("INSERT INTO mm_rule_sets (id, org_id, name, description, current_version, archived, created_at, updated_at) VALUES (?, ?, ?, ?, 1, 0, ?, ?)")
            .bind(&id).bind(ORG).bind(name).bind(description).bind(&now).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mm_rule_set_versions (rule_set_id, version, definition, note, created_at) VALUES (?, 1, ?, ?, ?)")
            .bind(&id).bind(json).bind(note).bind(&now)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Store `def` as the next version (current + 1). Returns the new version number.
    pub async fn save_rule_set_version(
        pool: &SqlitePool,
        id: &str,
        name: &str,
        description: &str,
        def: &RuleSet,
        note: Option<&str>,
    ) -> Result<u32, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let current: Option<i64> = sqlx::query_scalar("SELECT current_version FROM mm_rule_sets WHERE id = ? AND org_id = ?")
            .bind(id).bind(ORG).fetch_optional(&mut *tx).await?;
        let next = current.ok_or_else(|| bad("Rule set not found"))? as u32 + 1;
        let mut def = def.clone();
        def.name = name.to_string();
        def.version = next;
        let json = serde_json::to_string(&def).map_err(|e| bad(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO mm_rule_set_versions (rule_set_id, version, definition, note, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(id).bind(next as i64).bind(json).bind(note).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE mm_rule_sets SET name = ?, description = ?, current_version = ?, updated_at = ? WHERE id = ? AND org_id = ?")
            .bind(name).bind(description).bind(next as i64).bind(&now).bind(id).bind(ORG)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(next)
    }

    pub async fn set_rule_set_archived(pool: &SqlitePool, id: &str, archived: bool) -> Result<u64, sqlx::Error> {
        let r = sqlx::query("UPDATE mm_rule_sets SET archived = ?, updated_at = ? WHERE id = ? AND org_id = ?")
            .bind(archived).bind(Utc::now().to_rfc3339()).bind(id).bind(ORG)
            .execute(pool).await?;
        Ok(r.rows_affected())
    }
}

#[cfg(test)]
mod backfill_tests {
    use super::*;
    use matchmaking_core::default_registry;
    use sqlx::sqlite::SqlitePoolOptions;

    #[test]
    fn flags_are_reclassified_and_labels_preserved() {
        let reg = default_registry();
        let default = reg.get("religion").unwrap().clone();
        let mut stored = default.clone();
        stored.sensitive = true;
        stored.required = false;
        stored.label = "Custom label".into();
        assert!(backfill_default_flags(&mut stored, &default));
        assert!(!stored.sensitive && stored.required);
        assert_eq!(stored.label, "Custom label", "labels are preserved");
        assert!(!backfill_default_flags(&mut stored, &default), "idempotent");
    }

    #[test]
    fn nested_child_flags_update() {
        let reg = default_registry();
        let default = reg.get("children").unwrap().clone();
        let mut stored = default.clone();
        stored.sensitive = true;
        stored.required = false;
        if let FieldKind::Records(subs) = &mut stored.kind {
            for sub in subs {
                sub.sensitive = true;
                sub.required = false;
            }
        }
        assert!(backfill_default_flags(&mut stored, &default));
        assert!(!stored.sensitive && stored.required);
        if let FieldKind::Records(subs) = &stored.kind {
            assert!(subs.iter().all(|sub| !sub.sensitive && sub.required));
        } else {
            panic!("children should stay a records field");
        }
        assert!(!backfill_default_flags(&mut stored, &default));
    }

    #[test]
    fn not_applicable_option_is_appended_once() {
        let reg = default_registry();
        for key in ["employment_status", "religiosity"] {
            let default = reg.get(key).unwrap().clone();
            let mut stored = default.clone();
            if let FieldKind::Choice(opts) = &mut stored.kind {
                opts.retain(|o| o != NOT_APPLICABLE);
            }
            assert!(backfill_default_flags(&mut stored, &default), "{key}");
            if let FieldKind::Choice(opts) = &stored.kind {
                assert!(opts.iter().any(|o| o == NOT_APPLICABLE), "{key}");
            }
            assert!(!backfill_default_flags(&mut stored, &default), "{key} idempotent");
        }
    }

    #[test]
    fn old_persian_labels_are_renamed_but_customizations_are_kept() {
        let reg = default_registry();
        let default = reg.get("education").unwrap().clone();

        let mut stored = default.clone();
        stored.label_fa = Some("سطح تحصیلات".into());
        assert!(backfill_persian_labels(&mut stored, &default));
        assert_eq!(stored.label_fa.as_deref(), Some("تحصیلات"));
        assert!(!backfill_persian_labels(&mut stored, &default), "idempotent");

        let mut customized = default.clone();
        customized.label_fa = Some("تحصیلات دانشگاهی".into());
        assert!(!backfill_persian_labels(&mut customized, &default));
        assert_eq!(customized.label_fa.as_deref(), Some("تحصیلات دانشگاهی"));
    }

    #[tokio::test]
    async fn registry_upgrades_v5_to_v6_and_inserts_the_new_fields() {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let defaults = default_registry();

        let mut old_education = defaults.get("education").unwrap().clone();
        old_education.label_fa = Some("سطح تحصیلات".into());
        let mut customized_about = defaults.get("about").unwrap().clone();
        customized_about.label_fa = Some("دربارهٔ من، به دلخواه".into());
        let custom = FieldDef {
            key: "hobby".into(),
            label: "Hobby".into(),
            label_fa: None,
            kind: FieldKind::Text,
            sensitive: true,
            required: false,
        };
        for (i, def) in [&old_education, &customized_about, &custom].into_iter().enumerate() {
            sqlx::query("INSERT INTO mm_field_definitions (org_id, key, definition, sort_order) VALUES (?, ?, ?, ?)")
                .bind(ORG)
                .bind(&def.key)
                .bind(serde_json::to_string(def).unwrap())
                .bind(i as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO mm_meta (org_id, key, value) VALUES (?, 'fields_seed_version', '5')")
            .bind(ORG)
            .execute(&pool)
            .await
            .unwrap();

        let reg = MmRepository::registry(&pool).await.unwrap();
        assert_eq!(reg.get("education").unwrap().label_fa.as_deref(), Some("تحصیلات"));
        assert_eq!(
            reg.get("about").unwrap().label_fa.as_deref(),
            Some("دربارهٔ من، به دلخواه"),
            "a matchmaker's custom label is preserved"
        );
        for key in ["partner_preferences", "telegram_phone", "profile_completed_at"] {
            assert!(reg.get(key).is_some(), "{key} is inserted");
        }
        let keys: Vec<&str> = reg.keys().map(String::as_str).collect();
        assert_eq!(keys.last().copied(), Some("hobby"), "custom fields stay after the defaults: {keys:?}");
        let version: String = sqlx::query_scalar("SELECT value FROM mm_meta WHERE org_id = ? AND key = 'fields_seed_version'")
            .bind(ORG)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, FIELD_SEED_VERSION.to_string());
    }

    #[tokio::test]
    async fn registry_backfills_an_old_seed_version_and_keeps_custom_fields() {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let defaults = default_registry();
        let mut old_religion = defaults.get("religion").unwrap().clone();
        old_religion.sensitive = true;
        old_religion.required = false;
        let mut old_employment = defaults.get("employment_status").unwrap().clone();
        if let FieldKind::Choice(opts) = &mut old_employment.kind {
            opts.retain(|o| o != NOT_APPLICABLE);
        }
        let custom = FieldDef {
            key: "hobby".into(),
            label: "Hobby".into(),
            label_fa: None,
            kind: FieldKind::Text,
            sensitive: true,
            required: false,
        };
        for (i, def) in [&old_religion, &old_employment, &custom].into_iter().enumerate() {
            sqlx::query("INSERT INTO mm_field_definitions (org_id, key, definition, sort_order) VALUES (?, ?, ?, ?)")
                .bind(ORG)
                .bind(&def.key)
                .bind(serde_json::to_string(def).unwrap())
                .bind(i as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO mm_meta (org_id, key, value) VALUES (?, 'fields_seed_version', '4')")
            .bind(ORG)
            .execute(&pool)
            .await
            .unwrap();

        let reg = MmRepository::registry(&pool).await.unwrap();
        let religion = reg.get("religion").unwrap();
        assert!(!religion.sensitive && religion.required, "old flags are reclassified");
        if let FieldKind::Choice(opts) = &reg.get("employment_status").unwrap().kind {
            assert!(opts.iter().any(|o| o == NOT_APPLICABLE), "not_applicable is appended");
        }
        let hobby = reg.get("hobby").unwrap();
        assert!(hobby.sensitive && !hobby.required, "matchmaker-created fields are untouched");
        let version: String = sqlx::query_scalar("SELECT value FROM mm_meta WHERE org_id = ? AND key = 'fields_seed_version'")
            .bind(ORG)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, FIELD_SEED_VERSION.to_string());
    }
}
