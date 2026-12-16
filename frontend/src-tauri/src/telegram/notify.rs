//! Turning things that happen in the app into messages for candidates. Nothing here talks to Telegram directly:
//! messages go to the outbox and the worker delivers them. A person who is not linked, has not agreed to the
//! notice, or has stopped notifications is simply skipped (the matchmaker is told who could be reached).

use super::repo::{self, Link};
use super::render;
use super::types::{button, Keyboard};
use crate::mm::match_repo::{MatchRepo, MatchRow};
use crate::mm::repository::{MmRepository, StoredProfile};
use matchmaking_core::{anonymous_name, build_introduction_card_for, CompletionContext, IntroCard, Locale, MatchStatus};
use sqlx::SqlitePool;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Reachable = linked, agreed to the notice, and notifications on.
pub async fn reachable_link(pool: &SqlitePool, profile_id: &str) -> Result<Option<Link>, String> {
    Ok(repo::link_by_profile(pool, profile_id).await.map_err(err)?.filter(|l| l.consented && l.notifications_enabled))
}

pub async fn card_for(pool: &SqlitePool, profile: &StoredProfile, locale: Locale) -> Result<IntroCard, String> {
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let fields = repo::introduction_fields(pool).await.map_err(err)?;
    Ok(build_introduction_card_for(&profile.profile, &reg, &fields, false, locale))
}

pub fn intro_keyboard(locale: Locale, match_id: &str) -> Keyboard {
    vec![vec![
        button(locale.pick("I'm interested", "علاقه‌مندم"), format!("intro:y:{match_id}")),
        button(locale.pick("Not interested", "علاقه‌ای ندارم"), format!("intro:n:{match_id}")),
    ]]
}

/// The introduction message `recipient` would receive about `other`.
pub async fn introduction_message(pool: &SqlitePool, m: &MatchRow, other_id: &str, locale: Locale) -> Result<(String, Keyboard), String> {
    let other = MmRepository::get_profile(pool, other_id).await.map_err(err)?.ok_or("Profile not found")?;
    let card = card_for(pool, &other, locale).await?;
    Ok((render::introduction_text(locale, &card, true), intro_keyboard(locale, &m.id)))
}

fn other_of<'a>(m: &'a MatchRow, me: &str) -> &'a str {
    if m.profile_a == me { &m.profile_b } else { &m.profile_a }
}

/// Which sides of a match could receive an introduction right now: (profile_a reachable, profile_b reachable).
pub async fn reachable_sides(pool: &SqlitePool, m: &MatchRow) -> Result<(bool, bool), String> {
    Ok((reachable_link(pool, &m.profile_a).await?.is_some(), reachable_link(pool, &m.profile_b).await?.is_some()))
}

/// Called after a match changes status, whoever caused it (the matchmaker in the app, or a person in the bot).
/// Failures are logged, never returned: a notification problem must not undo a decision.
pub async fn after_status_change(pool: &SqlitePool, match_id: &str, from: MatchStatus, to: MatchStatus) {
    if let Err(e) = after_status_change_inner(pool, match_id, from, to).await {
        log::warn!("notification for match {match_id} failed: {e}");
    }
}

async fn after_status_change_inner(pool: &SqlitePool, match_id: &str, from: MatchStatus, to: MatchStatus) -> Result<(), String> {
    let Some(m) = MatchRepo::get(pool, match_id).await.map_err(err)? else { return Ok(()) };
    match to {
        MatchStatus::IntroductionProposed => {
            for me in [&m.profile_a, &m.profile_b] {
                let Some(link) = reachable_link(pool, me).await? else { continue };
                let other = other_of(&m, me);
                let (text, kb) = introduction_message(pool, &m, other, link.locale).await?;
                let photos = repo::shareable_photo_ids(pool, other).await.map_err(err)?;
                repo::enqueue_with_media(pool, me, "introduction", &text, Some(&kb), Some(&m.id), &photos).await.map_err(err)?;
            }
        }
        MatchStatus::BothInterested => {
            for me in [&m.profile_a, &m.profile_b] {
                let Some(link) = reachable_link(pool, me).await? else { continue };
                let name = anonymous_name(link.locale).to_string();
                repo::enqueue(pool, me, "both_interested", &render::both_interested_text(link.locale, &name), None, Some(&m.id)).await.map_err(err)?;
            }
        }
        MatchStatus::ContactExchanged => {
            // The introduction has been delivered and contact is open: offer the candidate's current-state buttons.
            for me in [&m.profile_a, &m.profile_b] {
                let Some(link) = reachable_link(pool, me).await? else { continue };
                let kb = super::engine::outcome_keyboard(link.locale, &m.id);
                repo::enqueue(pool, me, "match_outcome", &render::outcome_prompt_text(link.locale), Some(&kb), Some(&m.id)).await.map_err(err)?;
            }
        }
        MatchStatus::Declined => {
            // Tell the person who did not decline, neutrally: never say who said no.
            for (me, mine) in [(&m.profile_a, m.a_response), (&m.profile_b, m.b_response)] {
                if mine == matchmaking_core::Interest::NotInterested {
                    continue;
                }
                let Some(link) = reachable_link(pool, me).await? else { continue };
                if was_introduced(pool, me, &m.id).await? {
                    repo::enqueue(pool, me, "not_going_ahead", &render::not_going_ahead_text(link.locale), None, Some(&m.id)).await.map_err(err)?;
                }
            }
        }
        MatchStatus::Rejected if from == MatchStatus::IntroductionProposed => {
            for me in [&m.profile_a, &m.profile_b] {
                let Some(link) = reachable_link(pool, me).await? else { continue };
                if was_introduced(pool, me, &m.id).await? {
                    repo::enqueue(pool, me, "withdrawn", &render::withdrawn_text(link.locale), None, Some(&m.id)).await.map_err(err)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

async fn was_introduced(pool: &SqlitePool, profile_id: &str, match_id: &str) -> Result<bool, String> {
    Ok(repo::count_kind(pool, profile_id, "introduction", Some(match_id)).await.map_err(err)? > 0)
}

fn checkpoint_subject(match_id: &str, checkpoint: &str, recipient: Option<&str>) -> String {
    match checkpoint {
        "follow_up" => format!("intro_follow_up:{match_id}:{}", recipient.unwrap_or_default()),
        _ => format!("intro_close:{match_id}"),
    }
}

async fn insert_checkpoint(
    connection: &mut sqlx::SqliteConnection,
    actor: matchmaking_core::autonomy::Actor,
    match_id: &str,
    checkpoint: &str,
    recipient: Option<&str>,
    due_at: i64,
) -> Result<bool, String> {
    let matchmaking_core::autonomy::Actor::Agent { run_id } = actor else {
        return Err("Agent actor required".into());
    };
    let exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs WHERE id=? AND org_id=?")
            .bind(run_id)
            .bind(crate::mm::repository::ORG)
            .fetch_one(&mut *connection)
            .await
            .map_err(err)?;
    if exists != 1 {
        // Direct test helpers may use a synthetic actor without a run; there is
        // no durable receipt to attach a checkpoint to in that case.
        return Ok(false);
    }
    let subject_key = checkpoint_subject(match_id, checkpoint, recipient);
    let turn: i64 =
        sqlx::query_scalar("SELECT COALESCE(MIN(turn),0)-1 FROM mm_agent_steps WHERE run_id=?")
            .bind(run_id)
            .fetch_one(&mut *connection)
            .await
            .map_err(err)?;
    let now = chrono::Utc::now();
    let action = serde_json::json!({
        "tool":"schedule_checkpoint",
        "args":{"match_id":match_id,"checkpoint":checkpoint}
    })
    .to_string();
    let observation =
        serde_json::json!({"match_id":match_id,"kind":checkpoint}).to_string();
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO mm_agent_steps
         (run_id,turn,action,status,observation,actor,created_at,scheduled_at,due_at,kind,subject_key)
         VALUES (?,?,?,'scheduled',?,?,?,?,?,'checkpoint',?)",
    )
    .bind(run_id)
    .bind(turn)
    .bind(&action)
    .bind(&observation)
    .bind(actor.as_text())
    .bind(now.to_rfc3339())
    .bind(now.timestamp())
    .bind(due_at)
    .bind(&subject_key)
    .execute(&mut *connection)
    .await
    .map_err(err)?
    .rows_affected();
    if inserted == 1 {
        sqlx::query(
            "INSERT INTO mm_audit_log(org_id,actor,action,entity,entity_id,detail,at)
             VALUES (?,?,'checkpoint_scheduled','match',?,?,?)",
        )
        .bind(crate::mm::repository::ORG)
        .bind(actor.as_text())
        .bind(match_id)
        .bind(checkpoint)
        .bind(now.to_rfc3339())
        .execute(&mut *connection)
        .await
        .map_err(err)?;
    }
    Ok(inserted == 1)
}

/// Persist the follow-up checkpoints for each still-unanswered participant and
/// the single close checkpoint. `subject_key` makes repeated introductions and
/// resends idempotent. Steps whose mode is Off are not scheduled.
pub(crate) async fn schedule_checkpoints_on(
    connection: &mut sqlx::SqliteConnection,
    actor: matchmaking_core::autonomy::Actor,
    m: &MatchRow,
    now: chrono::DateTime<chrono::Utc>,
    policy: &matchmaking_core::autonomy::AutonomyPolicy,
) -> Result<usize, String> {
    use matchmaking_core::autonomy::{Step, StepMode};
    let mut count = 0;
    if policy.mode_of(Step::SendFollowUp) != StepMode::Off {
        let due = now.timestamp() + i64::from(policy.budgets.follow_up_after_days) * 86_400;
        for (me, response) in [(&m.profile_a, m.a_response), (&m.profile_b, m.b_response)] {
            if response == matchmaking_core::Interest::Unknown
                && insert_checkpoint(connection, actor, &m.id, "follow_up", Some(me), due).await?
            {
                count += 1;
            }
        }
    }
    if policy.mode_of(Step::Close) != StepMode::Off {
        let due = now.timestamp() + i64::from(policy.budgets.close_after_days) * 86_400;
        if insert_checkpoint(connection, actor, &m.id, "close", None, due).await? {
            count += 1;
        }
    }
    Ok(count)
}

/// Tool-facing wrapper: schedule one checkpoint kind for a match in its own
/// transaction. The caller has already passed the autonomy policy check.
pub(crate) async fn schedule_checkpoint(
    pool: &SqlitePool,
    actor: matchmaking_core::autonomy::Actor,
    match_id: &str,
    checkpoint: &str,
    _locale: Locale,
) -> Result<usize, String> {
    if !matches!(checkpoint, "follow_up" | "close") {
        return Err("Unknown checkpoint".into());
    }
    let m = MatchRepo::get(pool, match_id)
        .await
        .map_err(err)?
        .ok_or("Match not found")?;
    if m.hidden || m.hold_reason.is_some() {
        return Err("Match is hidden or on hold".into());
    }
    let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(pool)
        .await
        .map_err(err)?;
    let now = chrono::Utc::now();
    let mut tx = pool.begin().await.map_err(err)?;
    let count = schedule_checkpoints_on(&mut tx, actor, &m, now, &policy).await?;
    tx.commit().await.map_err(err)?;
    Ok(count)
}

pub const REMIND_AFTER_DAYS: i64 = 3;
pub const MAX_INTRO_REMINDERS: i64 = 2;
pub const MAX_PROFILE_REMINDERS: i64 = 3;

fn older_than(ts: &Option<String>, days: i64) -> bool {
    match ts.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) {
        Some(t) => t < chrono::Utc::now() - chrono::Duration::days(days),
        None => true,
    }
}

/// Follow-up reminders: introductions still waiting for an answer, and incomplete profiles. Safe to call often.
/// Returns how many reminders were queued.
pub async fn queue_reminders(pool: &SqlitePool) -> Result<usize, String> {
    // Existing L0 installs retain their reminders. Opting into autonomy routes
    // reminders exclusively through policy-checked tools and the approvals inbox.
    let policy = crate::mm::autonomy_repo::AutonomyRepo::load_policy(pool).await.map_err(err)?;
    if policy.level != matchmaking_core::autonomy::Level::L0Manual
        || policy.mode_of(matchmaking_core::autonomy::Step::SendFollowUp) != matchmaking_core::autonomy::StepMode::Off {
        return Ok(0);
    }
    let mut queued = 0;
    // introductions still waiting for someone's answer
    for (m, _) in MatchRepo::list(pool).await.map_err(err)? {
        if m.status != MatchStatus::IntroductionProposed || m.hold_reason.is_some() {
            continue;
        }
        for (me, mine) in [(&m.profile_a, m.a_response), (&m.profile_b, m.b_response)] {
            if mine != matchmaking_core::Interest::Unknown {
                continue;
            }
            let Some(link) = reachable_link(pool, me).await? else { continue };
            let last = repo::last_created(pool, me, &["introduction", "intro_reminder"], Some(&m.id)).await.map_err(err)?;
            if last.is_none() {
                continue; // never introduced through Telegram: nothing to remind about
            }
            let sent = repo::count_kind(pool, me, "intro_reminder", Some(&m.id)).await.map_err(err)?;
            if sent >= MAX_INTRO_REMINDERS || !older_than(&last, REMIND_AFTER_DAYS) {
                continue;
            }
            let name = anonymous_name(link.locale).to_string();
            repo::enqueue(pool, me, "intro_reminder", &render::reminder_intro_text(link.locale, &name), Some(&intro_keyboard(link.locale, &m.id)), Some(&m.id)).await.map_err(err)?;
            queued += 1;
        }
    }
    // profiles that still lack required information
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let big5 = MmRepository::big5_applicable_profile_ids(pool).await.map_err(err)?;
    let photos = MmRepository::photo_counts(pool).await.map_err(err)?;
    for sp in MmRepository::list_profiles(pool, false).await.map_err(err)? {
        let ctx = CompletionContext {
            big5_applies: big5.contains(&sp.profile.id),
            photo_count: photos.get(&sp.profile.id).copied().unwrap_or(0),
        };
        let report = sp.profile.completion_report(&reg, &ctx);
        if report.is_complete() {
            continue;
        }
        let mut missing: Vec<String> = vec![];
        for issue in &report.issues {
            if !missing.contains(&issue.field) {
                missing.push(issue.field.clone());
            }
        }
        let Some(link) = reachable_link(pool, &sp.profile.id).await? else { continue };
        // The first reminder is due a few days after linking, not straight away.
        let last = repo::last_created(pool, &sp.profile.id, &["profile_reminder"], None).await.map_err(err)?.or(Some(link.linked_at.clone()));
        let sent = repo::count_kind(pool, &sp.profile.id, "profile_reminder", None).await.map_err(err)?;
        if sent >= MAX_PROFILE_REMINDERS || !older_than(&last, REMIND_AFTER_DAYS) {
            continue;
        }
        let labels: Vec<String> = missing.iter().filter_map(|k| reg.get(k).map(|d| d.label_for(link.locale).to_string())).collect();
        repo::enqueue(pool, &sp.profile.id, "profile_reminder", &render::reminder_profile_text(link.locale, &labels), None, None).await.map_err(err)?;
        queued += 1;
    }
    Ok(queued)
}

/// Candidate-facing agent actions share the human lifecycle and safe card renderer.
/// Validate before proposing, and again immediately before delivery admission.
pub(crate) async fn check_agent_introduction(
    pool: &SqlitePool,
    id: &str,
    recipient: Option<&str>,
    locale: Locale,
) -> Result<MatchRow, String> {
    use matchmaking_core::{autonomy::Actor, Interest, TransitionRequest};
    let m = MatchRepo::get(pool, id)
        .await
        .map_err(err)?
        .ok_or("Match not found")?;
    crate::mm::match_commands::require_opposite_gender(pool, &m.profile_a, &m.profile_b, locale).await?;
    if m.hidden || m.hold_reason.is_some() {
        return Err(locale
            .pick(
                "Introduction is hidden or on hold",
                "معرفی پنهان یا در انتظار اطلاعات است",
            )
            .into());
    }
    if let Some(me) = recipient {
        let response = if me == m.profile_a {
            m.a_response
        } else if me == m.profile_b {
            m.b_response
        } else {
            return Err("Recipient is outside match".into());
        };
        if m.status != MatchStatus::IntroductionProposed || response != Interest::Unknown {
            return Err(locale
                .pick(
                    "Introduction is no longer awaiting this answer",
                    "معرفی دیگر منتظر این پاسخ نیست",
                )
                .into());
        }
        if !was_introduced(pool, me, id).await? {
            return Err("Recipient has not been introduced".into());
        }
    } else {
        crate::mm::match_commands::check_transition_as(
            pool,
            Actor::agent_deterministic(),
            id,
            MatchStatus::IntroductionProposed,
            &TransitionRequest::default(),
            locale,
        )
        .await?;
    }
    for me in [&m.profile_a, &m.profile_b] {
        if MmRepository::get_profile(pool, me)
            .await
            .map_err(err)?
            .ok_or("Profile not found")?
            .status
            != "active"
        {
            return Err("Profile inactive".into());
        }
        if reachable_link(pool, me).await?.is_none() {
            return Err(locale
                .pick(
                    "Both candidates must be linked with consent and notifications enabled",
                    "هر دو متقاضی باید متصل باشند و رضایت و اعلان فعال داشته باشند",
                )
                .into());
        }
    }
    Ok(m)
}

/// Commit the lifecycle event, durable message receipts, outbox and audit together.
/// No outbound text is supplied by the model. Resends never write Interest.
pub(crate) async fn queue_agent_introduction(
    pool: &SqlitePool,
    actor: matchmaking_core::autonomy::Actor,
    id: &str,
    recipient: Option<&str>,
    locale: Locale,
) -> Result<usize, String> {
    use crate::mm::{autonomy_repo::AutonomyRepo, repository::ORG};
    if !actor.is_agent() {
        return Err("Agent actor required".into());
    }
    let m = check_agent_introduction(pool, id, recipient, locale).await?;
    let policy = AutonomyRepo::load_policy(pool).await.map_err(err)?;
    let mut messages = Vec::new();
    for me in [&m.profile_a, &m.profile_b] {
        if recipient.is_some_and(|selected| selected != me) {
            continue;
        }
        let link = reachable_link(pool, me)
            .await?
            .ok_or("Recipient unreachable")?;
        let other = other_of(&m, me);
        let (text, keyboard) =
            introduction_message(pool, &m, other, link.locale).await?;
        let photos = repo::shareable_photo_ids(pool, other).await.map_err(err)?;
        messages.push((me.clone(), text, keyboard, photos));
    }
    let now = chrono::Utc::now();
    let mut tx = pool.begin().await.map_err(err)?;
    // Acquire the write lock and reject stale status/hold/visibility before reserving anything.
    let admitted = sqlx::query("UPDATE mm_matches SET updated_at = updated_at WHERE id = ? AND status = ? AND hidden = 0 AND hold_reason IS NULL")
        .bind(id).bind(m.status.as_str()).execute(&mut *tx).await.map_err(err)?;
    if admitted.rows_affected() != 1 {
        return Err("Match changed".into());
    }
    for me in [&m.profile_a, &m.profile_b] {
        let reachable: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_telegram_links l JOIN mm_profiles p ON p.id=l.profile_id WHERE l.profile_id=? AND p.status='active' AND l.consent_version=? AND l.consented_at IS NOT NULL AND l.notifications_enabled=1")
            .bind(me).bind(repo::CONSENT_VERSION).fetch_one(&mut *tx).await.map_err(err)?;
        if reachable != 1 {
            return Err("Recipient unreachable".into());
        }
        if recipient.is_none() {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_matches WHERE org_id=? AND (profile_a=? OR profile_b=?) AND status IN ('introduction_proposed','both_interested','contact_exchanged','conversation','meeting','feedback')")
                .bind(ORG).bind(me).bind(me).fetch_one(&mut *tx).await.map_err(err)?;
            if count as u64 >= u64::from(policy.budgets.open_introductions_per_profile) {
                return Err("introduction_limit".into());
            }
        }
    }
    if let Some(me) = recipient {
        let unanswered: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_matches WHERE id=? AND ((profile_a=? AND a_response='unknown') OR (profile_b=? AND b_response='unknown'))")
            .bind(id).bind(me).bind(me).fetch_one(&mut *tx).await.map_err(err)?;
        if unanswered != 1 {
            return Err("Answer changed".into());
        }
    }
    for (me, text, keyboard, photos) in &messages {
        // Rolling 24 hours, including pending/failed deliveries. Cleanup cannot reset usage.
        let used: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mm_agent_messages WHERE profile_id=? AND reserved_at>?",
        )
        .bind(me)
        .bind(now.timestamp() - 86400)
        .fetch_one(&mut *tx)
        .await
        .map_err(err)?;
        if !policy.budgets.message_allowed(used as u64) {
            return Err("message_limit".into());
        }
        let day = now.date_naive().to_string();
        let duplicate: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mm_agent_messages WHERE profile_id=? AND match_id=? AND kind='introduction' AND day=?",
        )
        .bind(me)
        .bind(id)
        .bind(&day)
        .fetch_one(&mut *tx)
        .await
        .map_err(err)?;
        if duplicate > 0 {
            return Err("duplicate_message".into());
        }
        sqlx::query(
            "INSERT INTO mm_agent_messages(profile_id,match_id,actor,reserved_at,day,kind) VALUES (?,?,?,?,?,?)",
        )
        .bind(me)
        .bind(id)
        .bind(actor.as_text())
        .bind(now.timestamp())
        .bind(&day)
        .bind("introduction")
        .execute(&mut *tx)
        .await
        .map_err(err)?;
        repo::enqueue_on_as_with_media(
            &mut tx,
            actor,
            me,
            if recipient.is_some() {
                "interest_buttons"
            } else {
                "introduction"
            },
            text,
            Some(keyboard),
            Some(id),
            photos,
        )
        .await
        .map_err(err)?;
    }
    if recipient.is_none() {
        MatchRepo::record_transition_on(
            &mut tx,
            actor,
            id,
            MatchStatus::Approved,
            MatchStatus::IntroductionProposed,
            None,
            None,
            None,
        )
        .await
        .map_err(err)?;
    }
    schedule_checkpoints_on(&mut tx, actor, &m, now, &policy).await?;
    let action = if recipient.is_some() {
        "resend_interest_buttons"
    } else {
        "propose_introduction"
    };
    sqlx::query("INSERT INTO mm_audit_log(org_id,actor,action,entity,entity_id,detail,at) VALUES (?,?,?,'match',?,NULL,?)")
        .bind(ORG).bind(actor.as_text()).bind(action).bind(id).bind(now.to_rfc3339()).execute(&mut *tx).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(messages.len())
}
