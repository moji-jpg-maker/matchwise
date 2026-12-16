//! Bulk intake: one target plus a corpus of raw-text entries becomes real profiles, with the raw text kept and
//! the existing extraction turned loose on each one.
//!
//! Nothing here is a second path. Entries are split by `matchmaking_core::intake`, profiles are created by the
//! same validated insert `mm_create_profile` uses, each note is written with its profile in one transaction, the
//! model is reached through `service::extract_profile`, and accepting is `service::decide_suggestion` — the same
//! decision a single suggestion goes through, with the same audit. A model still only ever suggests.
//!
//! Every entry stands alone: an empty, oversized, or unreadable one is reported against that entry and the run
//! carries on. A closed AI gate is a property of the whole run: the profiles and their notes are still created,
//! the local rules still read each one, and no model is contacted.

use super::commands::prepare;
use super::service::{self, Decision, ExtractionMode, Session};
use crate::mm::intake_repo::IntakeRepo;
use crate::mm::repository::MmRepository;
use crate::state::AppState;
use matchmaking_core::{parse_entries, split_corpus, IntakeEntry, ParsedCorpus, Profile};
use serde::Serialize;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// What happened to one entry. Counts and reasons only: never a value, never a quote from the text.
#[derive(Debug, Clone, Serialize)]
pub struct IntakeEntryReport {
    /// 1-based position in the corpus the matchmaker supplied.
    pub index: usize,
    pub label: String,
    /// The profile created for this entry, when one was.
    pub profile_id: Option<String>,
    /// "created" | "parsed" | "dropped"
    pub outcome: String,
    /// How many suggestions the entry produced (rules first, then the model when there is a session).
    pub suggestions: i64,
    /// How many of them came from the local rules.
    pub rule_count: usize,
    /// How many of them came from the model.
    pub ai_count: usize,
    /// The fields actually handed to the model for this entry.
    pub asked_fields: Vec<String>,
    /// What the model said but the parser discarded, with the reason.
    pub dropped: Vec<String>,
    /// "running" only while a rule pass is in flight; the final status after it, or `None` for a reloaded report.
    pub llm_status: Option<String>,
    /// A short reason, shown to the matchmaker, when nothing was created or parsed.
    pub reason: Option<String>,
}

/// The whole run: what was created, what was parsed, and what was not — with per-entry reasons.
#[derive(Debug, Clone, Serialize)]
pub struct IntakeBatchReport {
    pub batch_id: String,
    /// The target the matchmaker was working on, if one was given. Never created by the corpus.
    pub target_profile_id: Option<String>,
    /// Whether the model tier ran. The rule tier always does, so a closed gate still yields suggestions.
    pub parsed: bool,
    /// Why the model tier did not run, when `parsed` is false. Written for the matchmaker.
    pub note: Option<String>,
    /// The resolved target fields for this run (names only). Empty in a report reloaded from storage.
    pub fields: Vec<String>,
    /// Whether the partner-preference block was requested from the model.
    pub with_preferences: bool,
    pub entries: Vec<IntakeEntryReport>,
    pub created: usize,
    pub dropped: usize,
    pub suggestions: i64,
}

/// What a batch accept did, and what it left alone.
#[derive(Debug, Clone, Serialize)]
pub struct IntakeAcceptReport {
    pub accepted: usize,
    /// Left pending or refused — e.g. a person already owns a different value in that field.
    pub skipped: usize,
    /// The fields that were accepted, for the audit trail's own wording. Field names only.
    pub fields: Vec<String>,
}

/// Read the corpus: a caller that already split it (a `.json` array) sends strings, one entry each; a pasted
/// corpus is split here by the core helper. Both end as the same `ParsedCorpus`.
fn corpus_of(
    corpus_text: Option<String>,
    entries: Option<Vec<String>>,
) -> Result<ParsedCorpus, String> {
    match entries {
        Some(items) => Ok(parse_entries(&items)),
        None => match corpus_text {
            Some(text) => Ok(split_corpus(&text)),
            None => Err("Paste a corpus, or supply the entries of a file.".into()),
        },
    }
}

/// Create the profile and its note for one entry. Returns the new profile id, or the reason it could not be made.
async fn create_one(
    pool: &sqlx::SqlitePool,
    batch_id: &str,
    entry: &IntakeEntry,
) -> Result<String, String> {
    let profile = Profile::new(uuid::Uuid::new_v4().to_string());
    // No fields: the entry is the source, not the answer. It is validated and empty, exactly like a fresh profile.
    profile.validate(&MmRepository::registry(pool).await.map_err(err)?);
    IntakeRepo::insert_profile_with_note(pool, &profile, batch_id, &entry.text, &entry.label)
        .await
        .map_err(err)?;
    Ok(profile.id)
}

/// Run a whole corpus through intake.
///
/// `target` is the person the matchmaker is working on — it becomes its own profile, never part of the corpus.
/// `target_text` is the raw corpus when the frontend has not split it; `entries` is the pre-split form (a `.json`
/// array). `batch_id` is generated by the caller so the report and the accept step address the same run.
#[tauri::command]
pub async fn ai_intake_batch(
    app: AppHandle,
    state: State<'_, AppState>,
    target: Option<String>,
    target_text: Option<String>,
    entries: Option<Vec<String>>,
    batch_id: String,
    preset_id: Option<String>,
    fields: Option<Vec<String>>,
    with_preferences: Option<bool>,
    locale: Option<String>,
    extraction_mode: Option<String>,
) -> Result<IntakeBatchReport, String> {
    let mode = ExtractionMode::parse(extraction_mode.as_deref())?;
    let event_batch = batch_id.clone();
    let emit = move |entry: &IntakeEntryReport| {
        let _ = app.emit("intake-entry-ready", json!({ "batch_id": event_batch, "entry": entry }));
    };
    run_batch(
        state.db_manager.pool(),
        target,
        target_text,
        entries,
        batch_id,
        preset_id,
        fields,
        with_preferences,
        locale,
        mode,
        Some(&emit),
    )
    .await
}

/// The body of [`ai_intake_batch`], over a pool so the tests can drive it with a scripted model in place.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_batch(
    pool: &sqlx::SqlitePool,
    target: Option<String>,
    target_text: Option<String>,
    entries: Option<Vec<String>>,
    batch_id: String,
    preset_id: Option<String>,
    fields: Option<Vec<String>>,
    with_preferences: Option<bool>,
    locale: Option<String>,
    mode: ExtractionMode,
    emit: Option<&(dyn Fn(&IntakeEntryReport) + Sync)>,
) -> Result<IntakeBatchReport, String> {
    // Resolve the field list once: an explicit list wins, otherwise a known preset, otherwise every eligible field.
    let (targets, preset_preferences) = resolve_batch_targets(pool, preset_id.as_deref(), fields).await?;
    let with_preferences = with_preferences.unwrap_or(preset_preferences);
    let locale = locale.as_deref().map(matchmaking_core::Locale::parse_or_default).unwrap_or_default();
    // The gate is read once for the run, not once per entry: either the whole run is parsed, or none of it is.
    // Rules-only never reads it, so it works with AI switched off.
    let gate = if mode == ExtractionMode::RulesOnly { None } else { Some(prepare(pool).await) };
    match gate {
        Some(Ok((config, settings_mode, backend))) => {
            let session = Session {
                backend: backend.as_ref(),
                provider: config.provider.clone(),
                model: config.model.clone(),
                mode: settings_mode,
                locale,
                agent_config: None,
            };
            run_batch_with_options(pool, target, target_text, entries, batch_id, Some(&session), None, targets, with_preferences, mode, emit).await
        }
        Some(Err(reason)) => run_batch_with_options(pool, target, target_text, entries, batch_id, None, Some(reason), targets, with_preferences, mode, emit).await,
        None => run_batch_with_options(pool, target, target_text, entries, batch_id, None, None, targets, with_preferences, mode, emit).await,
    }
}

/// The fields a preset names and whether it reads partner preferences, or `None` for every eligible field. An
/// unknown id reads every field rather than failing the run: the corpus itself is still worth creating.
async fn preset_targets(pool: &sqlx::SqlitePool, preset_id: Option<&str>) -> Result<Option<(Vec<String>, bool)>, String> {
    let Some(preset_id) = preset_id.filter(|id| !id.trim().is_empty()) else {
        return Ok(None);
    };
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let known: Vec<String> = matchmaking_core::FieldRegistry::defs(&reg).map(|def| def.key.clone()).collect();
    Ok(super::repo::extraction_presets(pool, &known)
        .await
        .map_err(err)?
        .into_iter()
        .find(|preset| preset.id == preset_id)
        .map(|preset| (preset.fields, preset.with_preferences)))
}

/// An explicit field list wins; otherwise a known preset; otherwise `None` (every eligible field). The preferences
/// flag comes from the preset so the bulk run reads the same block a one-by-one run would.
pub(crate) async fn resolve_batch_targets(
    pool: &sqlx::SqlitePool,
    preset_id: Option<&str>,
    fields: Option<Vec<String>>,
) -> Result<(Option<Vec<String>>, bool), String> {
    let preset = preset_targets(pool, preset_id).await?;
    let preferences = preset.as_ref().is_some_and(|(_, with_preferences)| *with_preferences);
    match fields.filter(|list| !list.is_empty()) {
        Some(list) => Ok((Some(list), preferences)),
        None => Ok((preset.map(|(fields, _)| fields), preferences)),
    }
}

/// [`run_batch_with_mode`] for the default `Rules + AI` behaviour: the existing callers and tests stay valid.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_batch_with(
    pool: &sqlx::SqlitePool,
    target: Option<String>,
    target_text: Option<String>,
    entries: Option<Vec<String>>,
    batch_id: String,
    session: Option<&Session<'_>>,
    closed_note: Option<String>,
    targets: Option<Vec<String>>,
) -> Result<IntakeBatchReport, String> {
    run_batch_with_mode(pool, target, target_text, entries, batch_id, session, closed_note, targets, ExtractionMode::RulesAi, None).await
}

/// The run itself, with the session and mode given rather than read from settings: the tests substitute a scripted
/// model, and the command path passes the one the gate produced. `emit` hears an entry twice when the rules run —
/// once with their suggestions while the model is still reading, once when the entry is finished.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_batch_with_mode(
    pool: &sqlx::SqlitePool,
    target: Option<String>,
    target_text: Option<String>,
    entries: Option<Vec<String>>,
    batch_id: String,
    session: Option<&Session<'_>>,
    closed_note: Option<String>,
    targets: Option<Vec<String>>,
    mode: ExtractionMode,
    emit: Option<&(dyn Fn(&IntakeEntryReport) + Sync)>,
) -> Result<IntakeBatchReport, String> {
    run_batch_with_options(pool, target, target_text, entries, batch_id, session, closed_note, targets, false, mode, emit).await
}

/// [`run_batch_with_mode`] with the preference block requested when `with_preferences` is true.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_batch_with_options(
    pool: &sqlx::SqlitePool,
    target: Option<String>,
    target_text: Option<String>,
    entries: Option<Vec<String>>,
    batch_id: String,
    session: Option<&Session<'_>>,
    closed_note: Option<String>,
    targets: Option<Vec<String>>,
    with_preferences: bool,
    mode: ExtractionMode,
    emit: Option<&(dyn Fn(&IntakeEntryReport) + Sync)>,
) -> Result<IntakeBatchReport, String> {
    let parsed_corpus = corpus_of(target_text, entries)?;
    if batch_id.trim().is_empty() {
        return Err("A batch id is required so the run can be reported and accepted.".into());
    }

    let parsed = mode == ExtractionMode::RulesOnly || session.is_some();
    // Resolve the fields once: every entry reads the same list, and the report carries that exact list so a
    // model-only retry can ask for the same fields.
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let resolved = service::resolve_targets(pool, &reg, targets).await.map_err(err)?;
    let mut report = IntakeBatchReport {
        batch_id: batch_id.clone(),
        target_profile_id: None,
        parsed,
        note: if parsed { None } else { closed_note.clone() },
        fields: resolved.clone(),
        with_preferences,
        entries: Vec::new(),
        created: 0,
        dropped: 0,
        suggestions: 0,
    };

    // The target is one person, not a corpus entry: it gets its own profile and, on the same path as every entry,
    // its own note, so the ranked run and the profile page both work off the same stored text.
    if let Some(target) = target {
        let target_entry = parse_entries(&[target]).entries.into_iter().next();
        match target_entry {
            Some(entry) => match create_one(pool, &batch_id, &entry).await {
                Ok(profile_id) => {
                    MmRepository::audit(
                        pool,
                        "intake_target_created",
                        "profile",
                        &profile_id,
                        Some(&entry.label),
                    )
                    .await;
                    report.target_profile_id = Some(profile_id);
                }
                Err(reason) => {
                    report.note = Some(format!("The target could not be created: {reason}"))
                }
            },
            None => {
                report.note = Some("The target was empty, so no target profile was created.".into())
            }
        }
    }

    for dropped in &parsed_corpus.dropped {
        report.dropped += 1;
        report.entries.push(IntakeEntryReport {
            index: dropped.index,
            label: dropped.label.clone(),
            profile_id: None,
            outcome: "dropped".into(),
            suggestions: 0,
            rule_count: 0,
            ai_count: 0,
            asked_fields: Vec::new(),
            dropped: Vec::new(),
            llm_status: None,
            reason: Some("Nothing to read: the entry is empty.".into()),
        });
    }
    for entry in &parsed_corpus.entries {
        let profile_id = match create_one(pool, &batch_id, entry).await {
            Ok(id) => id,
            Err(reason) => {
                report.dropped += 1;
                report.entries.push(IntakeEntryReport {
                    index: entry.index,
                    label: entry.label.clone(),
                    profile_id: None,
                    outcome: "dropped".into(),
                    suggestions: 0,
                    rule_count: 0,
                    ai_count: 0,
                    asked_fields: Vec::new(),
                    dropped: Vec::new(),
                    llm_status: None,
                    reason: Some(reason),
                });
                continue;
            }
        };
        report.created += 1;
        MmRepository::audit(
            pool,
            "intake_entry_created",
            "profile",
            &profile_id,
            Some(&entry.label),
        )
        .await;

        // With the rules in play, their suggestions are reported as soon as they are stored; in every mode the
        // finished entry is reported once more below.
        let progress = |p: service::Progress| {
            if p.chunk.is_some() {
                return;
            }
            if let Some(emit) = emit {
                let rule_count = p.suggestions.iter().filter(|s| s.source == "rule").count();
                emit(&IntakeEntryReport {
                    index: entry.index,
                    label: entry.label.clone(),
                    profile_id: Some(profile_id.clone()),
                    outcome: "parsed".into(),
                    suggestions: rule_count as i64,
                    rule_count,
                    ai_count: 0,
                    asked_fields: Vec::new(),
                    dropped: Vec::new(),
                    llm_status: Some("running".into()),
                    reason: None,
                });
            }
        };
        let view = service::extract_profile_in_mode(pool, session, mode, &profile_id, None, Some(resolved.clone()), with_preferences, matchmaking_core::autonomy::Actor::Matchmaker, &progress).await;
        match view {
            Ok(view) => {
                let n = view.suggestions.len() as i64;
                report.suggestions += n;
                let reason = if view.llm_status == "unavailable" { closed_note.clone() } else { view.llm_error.clone() };
                let finished = IntakeEntryReport {
                    index: entry.index,
                    label: entry.label.clone(),
                    profile_id: Some(profile_id),
                    outcome: if view.rule_count > 0 || view.ai_count > 0 { "parsed".into() } else { "created".into() },
                    suggestions: n,
                    rule_count: view.rule_count,
                    ai_count: view.ai_count,
                    asked_fields: view.asked_fields,
                    dropped: view.dropped,
                    llm_status: Some(view.llm_status),
                    reason,
                };
                if let Some(emit) = emit {
                    emit(&finished);
                }
                report.entries.push(finished);
            }
            Err(reason) => {
                // The profile and its source text stay: only this entry could not be read.
                let failed = IntakeEntryReport {
                    index: entry.index,
                    label: entry.label.clone(),
                    profile_id: Some(profile_id),
                    outcome: "created".into(),
                    suggestions: 0,
                    rule_count: 0,
                    ai_count: 0,
                    asked_fields: Vec::new(),
                    dropped: Vec::new(),
                    llm_status: None,
                    reason: Some(reason),
                };
                if let Some(emit) = emit {
                    emit(&failed);
                }
                report.entries.push(failed);
            }
        }
    }

    MmRepository::audit(
        pool,
        "intake_batch",
        "settings",
        "intake",
        Some(&format!(
            "{} created, {} dropped",
            report.created, report.dropped
        )),
    )
    .await;
    crate::agent::scheduler::enqueue_batch(pool, &batch_id).await?;
    Ok(report)
}

/// The stored report for a batch, so a reloaded page can show the same outcome without rerunning anything.
#[tauri::command]
pub async fn ai_intake_report(
    state: State<'_, AppState>,
    batch_id: String,
) -> Result<IntakeBatchReport, String> {
    run_report(state.db_manager.pool(), batch_id).await
}

/// The raw entry a profile was created from, for the profile page to show read-only. It is shown, never edited:
/// it is the source the profile was read from, not a field the matchmaker maintains.
#[tauri::command]
pub async fn mm_intake_note(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<String>, String> {
    intake_note(state.db_manager.pool(), id).await
}

/// The body of [`mm_intake_note`], over a pool.
pub(crate) async fn intake_note(pool: &sqlx::SqlitePool, id: String) -> Result<Option<String>, String> {
    IntakeRepo::note_for_profile(pool, &id).await.map_err(err)
}

/// The body of [`ai_intake_report`], over a pool.
pub(crate) async fn run_report(
    pool: &sqlx::SqlitePool,
    batch_id: String,
) -> Result<IntakeBatchReport, String> {
    let notes = IntakeRepo::notes_for_batch(pool, &batch_id)
        .await
        .map_err(err)?;
    let mut report = IntakeBatchReport {
        batch_id: batch_id.clone(),
        target_profile_id: None,
        parsed: false,
        note: None,
        // The selections a run used are not stored, so a reloaded report cannot know its field list or how far
        // each entry got. Counts per entry are recovered from the suggestions that are still pending.
        fields: Vec::new(),
        with_preferences: false,
        entries: Vec::new(),
        created: notes.len(),
        dropped: 0,
        suggestions: 0,
    };
    for (i, note) in notes.iter().enumerate() {
        let pending = super::repo::pending_suggestions(pool, &note.profile_id)
            .await
            .map_err(err)?;
        let suggestions = pending.len() as i64;
        let rule_count = pending.iter().filter(|s| s.source == "rule").count();
        report.suggestions += suggestions;
        report.entries.push(IntakeEntryReport {
            index: i + 1,
            label: note.label.clone(),
            profile_id: Some(note.profile_id.clone()),
            outcome: if suggestions > 0 { "parsed".into() } else { "created".into() },
            suggestions,
            rule_count,
            ai_count: pending.len() - rule_count,
            asked_fields: Vec::new(),
            dropped: Vec::new(),
            llm_status: None,
            reason: None,
        });
    }
    report.parsed = report.suggestions > 0;
    Ok(report)
}

/// Accept every pending suggestion of a batch, through the ordinary decision path.
///
/// Nothing here decides anything the single-suggestion command would not: a plain accept is refused where a
/// person owns a different value, and each accepted field is audited by `decide_suggestion` itself. Running it
/// twice is a no-op the second time: only pending suggestions are considered.
#[tauri::command]
pub async fn ai_intake_accept_all(
    state: State<'_, AppState>,
    batch_id: String,
) -> Result<IntakeAcceptReport, String> {
    run_accept_all(state.db_manager.pool(), batch_id).await
}

/// The body of [`ai_intake_accept_all`], over a pool.
pub(crate) async fn run_accept_all(
    pool: &sqlx::SqlitePool,
    batch_id: String,
) -> Result<IntakeAcceptReport, String> {
    let notes = IntakeRepo::notes_for_batch(pool, &batch_id)
        .await
        .map_err(err)?;
    let mut report = IntakeAcceptReport {
        accepted: 0,
        skipped: 0,
        fields: Vec::new(),
    };
    for note in notes {
        let pending = super::repo::pending_suggestions(pool, &note.profile_id)
            .await
            .map_err(err)?;
        for sug in pending {
            match service::decide_suggestion(pool, sug.id, Decision::Accept, matchmaking_core::Locale::En).await {
                Ok(()) => {
                    report.accepted += 1;
                    report.fields.push(sug.field);
                }
                Err(_) => report.skipped += 1,
            }
        }
    }
    Ok(report)
}
