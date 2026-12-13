//! The agent screens: runs, proposals, scheduled steps, run-now, undo and the owner extras (pause/resume, level,
//! budgets). Every mutation goes through the existing agent/ops services and is audited as a fixed token.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

use super::render::esc;
use crate::agent::repo;
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::repository::MmRepository;
use crate::runtime::ops::{self, Source};
use crate::telegram::types::{button, Keyboard, Reply};

const PER_PAGE: usize = 8;

fn back(loc: Locale) -> Vec<crate::telegram::types::InlineButton> {
    vec![button(super::render::back_label(loc), "home:open:agent")]
}

async fn make_token(pool: &SqlitePool, kind: &str, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("{}{}", &kind[..1.min(kind.len())], &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&token)
        .bind(kind)
        .bind(target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

async fn resolve_token(pool: &SqlitePool, kind: &str, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token=? AND kind=?")
        .bind(token)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

fn full_name(profile: Option<&crate::mm::repository::StoredProfile>) -> String {
    match profile.and_then(|p| p.profile.get("full_name")) {
        Some(matchmaking_core::Value::Text(text)) if !text.trim().is_empty() => text.clone(),
        _ => "(unnamed)".to_string(),
    }
}

// ------------------------------------------------------------------ home

pub async fn screen(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let (runs, total) = repo::runs_page(pool, 0, 1).await.unwrap_or((vec![], 0));
    let proposals = repo::traces(pool, None, true).await.unwrap_or_default();
    let (scheduled, scheduled_total) = repo::scheduled_page(pool, 0, 1).await.unwrap_or((vec![], 0));
    let _ = runs;
    let _ = scheduled;
    let policy = AutonomyRepo::load_policy(pool).await.ok();
    let text = match loc {
        Locale::En => format!(
            "<b>Agent</b>\nRuns: {total}\nPending proposals: {}\nScheduled steps: {scheduled_total}\nLevel: {}\nPaused: {}",
            proposals.len(),
            policy.as_ref().map(|p| format!("{:?}", p.level)).unwrap_or_default(),
            policy.as_ref().map(|p| p.paused).unwrap_or(false),
        ),
        Locale::Fa => format!(
            "<b>عامل</b>\nاجراها: {total}\nپیشنهادهای در انتظار: {}\nگام‌های زمان‌بندی‌شده: {scheduled_total}\nسطح: {}\nمتوقف: {}",
            proposals.len(),
            policy.as_ref().map(|p| format!("{:?}", p.level)).unwrap_or_default(),
            policy.as_ref().map(|p| p.paused).unwrap_or(false),
        ),
    };
    let keyboard = vec![
        vec![
            button(loc.pick("Runs", "اجراها"), "ag:runs:0"),
            button(loc.pick("Proposals", "پیشنهادها"), "ag:props"),
        ],
        vec![
            button(loc.pick("Scheduled", "زمان‌بندی‌شده"), "ag:sched:0"),
            button(loc.pick("Pause", "توقف"), "ag:pause"),
        ],
        vec![
            button(loc.pick("Resume", "ادامه"), "ag:resume"),
            button(loc.pick("Level", "سطح"), "ag:lvl"),
        ],
        vec![button(loc.pick("Budgets", "بودجه‌ها"), "ag:bud")],
        vec![button(super::render::back_label(loc), "home:back")],
    ];
    (text, keyboard)
}

// ------------------------------------------------------------------ runs

pub async fn runs(pool: &SqlitePool, page: usize, loc: Locale) -> (String, Keyboard) {
    let total = repo::runs_page(pool, 0, 1).await.map(|(_, total)| total).unwrap_or(0);
    let total_pages = ((total as usize).div_ceil(PER_PAGE)).max(1);
    let page = page.min(total_pages - 1);
    let (rows, _) = repo::runs_page(pool, (page * PER_PAGE) as i64, PER_PAGE as i64).await.unwrap_or((vec![], 0));
    let mut text = match loc {
        Locale::En => format!("<b>Agent runs</b> — page {}/{}\n", page + 1, total_pages),
        Locale::Fa => format!("<b>اجراهای عامل</b> — صفحهٔ {}/{}\n", page + 1, total_pages),
    };
    let mut keyboard: Keyboard = Vec::new();
    for run in &rows {
        text.push_str(&format!(
            "• #{} {} — {} / {}\n",
            run.id,
            esc(&run.status),
            esc(run.trigger.as_deref().unwrap_or("-")),
            esc(run.stop_reason.as_deref().unwrap_or("-")),
        ));
        keyboard.push(vec![button(format!("#{}", run.id), format!("ag:run:{}", run.id))]);
    }
    if rows.is_empty() {
        text.push_str(loc.pick("No runs yet.", "هنوز اجرایی نیست."));
    }
    let mut nav = Vec::new();
    if page > 0 {
        nav.push(button("◀", format!("ag:runs:{}", page - 1)));
    }
    if page + 1 < total_pages {
        nav.push(button("▶", format!("ag:runs:{}", page + 1)));
    }
    if !nav.is_empty() {
        keyboard.push(nav);
    }
    keyboard.push(back(loc));
    (text, keyboard)
}

pub async fn run_detail(pool: &SqlitePool, run_id: i64, loc: Locale) -> String {
    let traces = repo::traces(pool, Some(run_id), false).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Run #{run_id}</b>\n"),
        Locale::Fa => format!("<b>اجرای #{run_id}</b>\n"),
    };
    for trace in traces {
        text.push_str(&format!(
            "• t{} {} [{}]{} {}\n",
            trace.turn,
            esc(&trace.action.tool),
            esc(&trace.status),
            trace.subject_key.as_deref().map(|k| format!(" {}", esc(k))).unwrap_or_default(),
            esc(&trace.kind),
        ));
    }
    text
}

// ------------------------------------------------------------------ proposals

pub async fn proposals(pool: &SqlitePool, chat_id: i64, loc: Locale) -> (String, Keyboard) {
    let traces = repo::traces(pool, None, true).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Pending proposals</b> ({})\n", traces.len()),
        Locale::Fa => format!("<b>پیشنهادهای در انتظار</b> ({})\n", traces.len()),
    };
    let mut keyboard: Keyboard = Vec::new();
    for trace in traces.iter().take(8) {
        let profile_id = repo::target(pool, trace.run_id).await.ok();
        let name = match &profile_id {
            Some(id) => full_name(MmRepository::get_profile(pool, id).await.ok().flatten().as_ref()),
            None => "(unnamed)".to_string(),
        };
        text.push_str(&format!("• {} — {}\n", esc(&name), esc(&trace.action.tool)));
        let token = match make_token(pool, "proposal", &trace.id.to_string(), chat_id).await {
            Ok(token) => token,
            Err(_) => continue,
        };
        keyboard.push(vec![
            button(loc.pick("Approve", "تأیید"), format!("ag:pa:{token}")),
            button(loc.pick("Reject", "رد"), format!("ag:pr:{token}")),
        ]);
    }
    if traces.is_empty() {
        text.push_str(loc.pick("Nothing pending.", "چیزی در انتظار نیست."));
    }
    keyboard.push(back(loc));
    (text, keyboard)
}

pub async fn decide(pool: &SqlitePool, token: &str, approve: bool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(target) = resolve_token(pool, "proposal", token).await else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    let Ok(proposal_id) = target.parse::<i64>() else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    // A proposal that is no longer pending gets a stale toast and changes nothing.
    let pending = repo::traces(pool, None, true)
        .await
        .unwrap_or_default()
        .iter()
        .any(|trace| trace.id == proposal_id && trace.status == "proposed");
    if !pending {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    }
    match crate::agent::commands::decide_proposal(pool, proposal_id, approve, None, Some(loc.code().to_string())).await {
        Ok(()) => {
            MmRepository::audit_as_staff(
                pool,
                Actor::Matchmaker,
                "staff_agent_proposal",
                "agent_step",
                &proposal_id.to_string(),
                Some(if approve { "approved" } else { "rejected" }),
                chat_id,
            )
            .await;
            let (text, keyboard) = proposals(pool, chat_id, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ scheduled steps and veto

pub async fn scheduled(pool: &SqlitePool, page: usize, loc: Locale) -> (String, Keyboard) {
    let total = repo::scheduled_page(pool, 0, 1).await.map(|(_, total)| total).unwrap_or(0);
    let total_pages = ((total as usize).div_ceil(PER_PAGE)).max(1);
    let page = page.min(total_pages - 1);
    let (rows, _) = repo::scheduled_page(pool, (page * PER_PAGE) as i64, PER_PAGE as i64).await.unwrap_or((vec![], 0));
    let mut text = match loc {
        Locale::En => format!("<b>Scheduled steps</b> — page {}/{}\n", page + 1, total_pages),
        Locale::Fa => format!("<b>گام‌های زمان‌بندی‌شده</b> — صفحهٔ {}/{}\n", page + 1, total_pages),
    };
    let mut keyboard: Keyboard = Vec::new();
    for trace in &rows {
        text.push_str(&format!("• #{} run {} — {}\n", trace.id, trace.run_id, esc(&trace.action.tool)));
        keyboard.push(vec![button(loc.pick("Veto", "لغو"), format!("ag:veto:{}", trace.id))]);
    }
    if rows.is_empty() {
        text.push_str(loc.pick("Nothing scheduled.", "چیزی زمان‌بندی نشده است."));
    }
    let mut nav = Vec::new();
    if page > 0 {
        nav.push(button("◀", format!("ag:sched:{}", page - 1)));
    }
    if page + 1 < total_pages {
        nav.push(button("▶", format!("ag:sched:{}", page + 1)));
    }
    if !nav.is_empty() {
        keyboard.push(nav);
    }
    keyboard.push(back(loc));
    (text, keyboard)
}

pub async fn veto_step(pool: &SqlitePool, step_id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let run_id: Option<i64> = sqlx::query_scalar(
        "SELECT s.run_id FROM mm_agent_steps s JOIN mm_agent_runs r ON r.id=s.run_id WHERE s.id=? AND r.org_id=? AND s.status='scheduled'",
    )
    .bind(step_id)
    .bind(crate::mm::repository::ORG)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(run_id) = run_id else {
        return vec![Reply::text(chat_id, super::render::stale_button(loc))];
    };
    match ops::veto_from(pool, run_id, Source::StaffBot, Some(chat_id)).await {
        Ok(changed) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_agent_veto", "agent_run", &run_id.to_string(), Some("scheduled"), chat_id).await;
            let (text, keyboard) = scheduled(pool, 0, loc).await;
            let _ = changed;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

// ------------------------------------------------------------------ run now

pub async fn run_now(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::agent::commands::run_now(pool, Some(profile_id.to_string()), None, Some(loc.code().to_string())).await {
        Ok(runs) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_agent_run", "profile", profile_id, Some("run_now"), chat_id).await;
            let text = match loc {
                Locale::En => format!("Started {} agent run(s).", runs.len()),
                Locale::Fa => format!("{} اجرای عامل آغاز شد.", runs.len()),
            };
            vec![Reply::text(chat_id, text)]
        }
        Err(error) => {
            log::warn!("staff run-now failed: {error}");
            vec![Reply::text(chat_id, super::render::failure(loc, super::render::Failure::classify(&error)))]
        }
    }
}

// ------------------------------------------------------------------ undo

pub async fn undo_list(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let actions = AutonomyRepo::active_actions(pool, profile_id).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => "<b>Applied values</b>\n".to_string(),
        Locale::Fa => "<b>مقادیر اعمال‌شده</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    let mut has_intake = false;
    for action in &actions {
        let label = if action.actor == "system" {
            has_intake = true;
            loc.pick("Intake", "ورودی")
        } else {
            loc.pick("Agent", "عامل")
        };
        text.push_str(&format!("• {} ({})\n", esc(&action.field), label));
        keyboard.push(vec![button(loc.pick("Undo", "برگرداندن"), format!("pr:undoa:{}", action.id))]);
    }
    if actions.is_empty() {
        text.push_str(loc.pick("Nothing to undo.", "چیزی برای برگرداندن نیست."));
    }
    if has_intake {
        keyboard.push(vec![button(
            loc.pick("Undo all intake values", "برگرداندن همهٔ مقادیر ورودی"),
            format!("ag:undoall:{profile_id}"),
        )]);
    }
    keyboard.push(vec![button(loc.pick("Back to card", "بازگشت به کارت"), format!("pr:open:{profile_id}"))]);
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub async fn undo_all_intake(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let actions = AutonomyRepo::active_actions(pool, profile_id).await.unwrap_or_default();
    let mut restored = 0;
    let mut skipped = 0;
    for action in actions.into_iter().filter(|action| action.actor == "system") {
        match crate::mm::autonomy::undo_action(pool, action.id, Actor::Operator, loc).await {
            Ok(_) => restored += 1,
            Err(_) => skipped += 1,
        }
    }
    MmRepository::audit_as_staff(pool, Actor::Operator, "staff_undo_intake_all", "profile", profile_id, Some(&format!("{restored}/{skipped}")), chat_id).await;
    let text = match loc {
        Locale::En => format!("Restored {restored} intake value(s); {skipped} skipped because they changed later."),
        Locale::Fa => format!("{restored} مقدار ورودی برگردانده شد؛ {skipped} مورد چون بعداً تغییر کرده بود رد شد."),
    };
    vec![Reply::text(chat_id, text)]
}

// ------------------------------------------------------------------ owner extras

pub async fn pause(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match ops::pause_from(pool, Source::StaffBot, None, Some(chat_id)).await {
        Ok(()) => vec![Reply::text(chat_id, loc.pick("Paused.", "متوقف شد.").to_string())],
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub async fn resume(pool: &SqlitePool, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match ops::resume_from(pool, Source::StaffBot, Some(chat_id)).await {
        Ok(()) => vec![Reply::text(chat_id, loc.pick("Resumed.", "ادامه یافت.").to_string())],
        Err(error) => vec![Reply::text(chat_id, super::render::failed(loc, &error))],
    }
}

pub fn level_picker(loc: Locale) -> Keyboard {
    vec![
        vec![
            button("L0", "ag:setlvl:l0"),
            button("L1", "ag:setlvl:l1"),
            button("L2", "ag:setlvl:l2"),
        ],
        vec![button("L3", "ag:setlvl:l3"), button("L4", "ag:setlvl:l4")],
        back(loc),
    ]
}

/// The keys the budgets editor may change, in display order.
pub const BUDGET_KEYS: &[&str] = &[
    "autonomy.model_calls_per_hour",
    "autonomy.model_calls_per_day",
    "autonomy.steps_per_run",
    "autonomy.profile_cooldown_minutes",
    "autonomy.profile_runs_per_day",
    "autonomy.open_introductions_per_profile",
    "autonomy.messages_per_candidate_per_day",
    "autonomy.follow_up_after_days",
    "autonomy.close_after_days",
    "autonomy.daily_spend_cap_usd",
];

pub fn budgets(config: &crate::runtime::config::RuntimeConfig, loc: Locale) -> (String, Keyboard) {
    let mut text = match loc {
        Locale::En => "<b>Budgets</b>\n".to_string(),
        Locale::Fa => "<b>بودجه‌ها</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    for key in BUDGET_KEYS {
        let value = crate::runtime::overrides::value_of(config, key)
            .map(|v| crate::runtime::overrides::display(&v))
            .unwrap_or_default();
        text.push_str(&format!("• {}: {}\n", key.trim_start_matches("autonomy."), esc(&value)));
        let short = key.trim_start_matches("autonomy.");
        keyboard.push(vec![button(short, format!("ag:bud:{short}"))]);
    }
    keyboard.push(back(loc));
    (text, keyboard)
}
