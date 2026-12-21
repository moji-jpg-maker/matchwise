//! Staff match browsing and lifecycle actions.
//!
//! Every button is built from the same state machine the desktop uses: transitions come only from
//! `MatchStatus::allowed_next()`, responses only while `can_record_responses`, outcomes only while
//! `can_record_outcome`. Long identifiers travel in `mm_staff_handles`; a tap whose stored `from_status` no longer
//! matches the live status is stale and re-renders the card instead of acting.

use chrono::Utc;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{can_record_outcome, can_record_responses, Interest, Locale, MatchStatus, Outcome, Value};
use serde_json::json;
use sqlx::SqlitePool;

use super::render::{esc, failed, failure, stale_button, Failure};
use crate::mm::match_commands::{
    add_match_note_as, compute_scorecard, record_outcome, rescore_match, set_match_hidden, set_match_hold,
    set_response_inner, transition_match_as, undo_transition,
};
use crate::mm::match_repo::{EventRow, MatchRepo};
use crate::mm::repository::MmRepository;
use crate::mm::scoring_config_repo::ScoringConfigRepo;
use crate::telegram::types::{button, InlineButton, Keyboard, Reply};

const PER_PAGE: usize = 8;

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

async fn make_token(pool: &SqlitePool, kind: &str, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("m{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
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
    sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token = ? AND kind = ?")
        .bind(token)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

async fn name_of(pool: &SqlitePool, id: &str) -> String {
    MmRepository::get_profile(pool, id)
        .await
        .ok()
        .flatten()
        .and_then(|stored| match stored.profile.get("full_name") {
            Some(Value::Text(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| short(id))
}

/// «Name A» ↔ «Name B» for naming a match in a prompt.
async fn pair_label(pool: &SqlitePool, a: &str, b: &str) -> String {
    let a = esc(&name_of(pool, a).await);
    let b = esc(&name_of(pool, b).await);
    format!("«{a}» ↔ «{b}»")
}

fn interest_label(loc: Locale, interest: Interest) -> String {
    match interest {
        Interest::Unknown => loc.pick("no answer yet", "بدون پاسخ").to_string(),
        Interest::Interested => loc.pick("interested", "علاقه‌مند").to_string(),
        Interest::NotInterested => loc.pick("not interested", "علاقه‌ای ندارد").to_string(),
    }
}

fn outcome_label(loc: Locale, outcome: Outcome) -> String {
    match outcome {
        Outcome::Interested => loc.pick("interested", "علاقه‌مند").to_string(),
        Outcome::NotInterested => loc.pick("not interested", "علاقه‌ای ندارد").to_string(),
        Outcome::FirstConversation => loc.pick("first conversation", "اولین گفتگو").to_string(),
        Outcome::FirstMeeting => loc.pick("first meeting", "اولین دیدار").to_string(),
        Outcome::Continued => loc.pick("continued", "ادامه یافت").to_string(),
        Outcome::Stopped => loc.pick("stopped", "متوقف شد").to_string(),
        Outcome::RelationshipFormed => loc.pick("relationship formed", "رابطه شکل گرفت").to_string(),
        Outcome::Married => loc.pick("married", "ازدواج").to_string(),
        Outcome::Unknown => loc.pick("unknown", "نامشخص").to_string(),
    }
}

fn back(loc: Locale) -> Vec<InlineButton> {
    vec![button(super::render::back_label(loc), "home:back")]
}

fn filter_label(loc: Locale, status: Option<MatchStatus>) -> String {
    match status {
        None => loc.pick("All", "همه").to_string(),
        Some(status) => status.label_for(loc).to_string(),
    }
}

fn status_code(status: Option<MatchStatus>) -> &'static str {
    status.map(MatchStatus::as_str).unwrap_or("-")
}

fn parse_status(code: &str) -> Option<MatchStatus> {
    if code == "-" {
        None
    } else {
        code.parse().ok()
    }
}

fn total_for(counts: &std::collections::BTreeMap<String, i64>, status: Option<MatchStatus>) -> i64 {
    match status {
        Some(status) => counts.get(status.as_str()).copied().unwrap_or(0),
        None => counts.values().sum(),
    }
}

fn card_reply(chat_id: i64, message_id: Option<i64>, text: String, keyboard: Keyboard) -> Reply {
    match message_id {
        Some(message_id) => Reply::Edit { chat_id, message_id, text, keyboard: Some(keyboard) },
        None => Reply::with_keyboard(chat_id, text, keyboard),
    }
}

// ------------------------------------------------------------------ list

pub async fn list_screen(pool: &SqlitePool, status: Option<MatchStatus>, page: usize, loc: Locale) -> (String, Keyboard) {
    let counts = crate::mm::match_commands::match_counts(pool).await.unwrap_or_default();
    let total = total_for(&counts, status);
    let total_pages = ((total.max(0) as usize).div_ceil(PER_PAGE)).max(1);
    let page = page.min(total_pages - 1);
    let offset = (page * PER_PAGE) as i64;
    let rows = MatchRepo::page(pool, status, false, offset, PER_PAGE as i64).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => format!("<b>Matches</b> — {} · {} total, page {}/{}\n", filter_label(loc, status), total, page + 1, total_pages),
        Locale::Fa => format!("<b>تطبیق‌ها</b> — {} · {} مورد، صفحهٔ {}/{}\n", filter_label(loc, status), total, page + 1, total_pages),
    };
    let mut keyboard: Keyboard = Vec::new();
    for (m, card) in &rows {
        let a = name_of(pool, &m.profile_a).await;
        let b = name_of(pool, &m.profile_b).await;
        let score = card.as_ref().and_then(|c| c.get("ranking_score")).and_then(|s| s.as_f64());
        let score_text = score.map(|s| format!(" · {s:.0}")).unwrap_or_default();
        text.push_str(&format!("• {} ↔ {} — {}{}\n", esc(&a), esc(&b), esc(m.status.label_for(loc)), score_text));
        keyboard.push(vec![button(loc.pick("Open", "باز کردن"), format!("mt:open:{}", m.id))]);
    }
    if rows.is_empty() {
        text.push_str(loc.pick("No matches here.", "فرد متناسبی در این بخش نیست."));
    }
    // The filter row shows a count for each status that has any matches, plus All.
    let mut filters: Vec<InlineButton> = vec![button(
        format!("{} ({})", filter_label(loc, None), total_for(&counts, None)),
        "mt:list:-",
    )];
    for status in MatchStatus::PIPELINE.iter().chain([MatchStatus::Closed, MatchStatus::Rejected, MatchStatus::Declined, MatchStatus::Stopped].iter()) {
        let count = counts.get(status.as_str()).copied().unwrap_or(0);
        filters.push(button(
            format!("{} ({count})", status.label_for(loc)),
            format!("mt:list:{}", status.as_str()),
        ));
    }
    for row in filters.chunks(2) {
        keyboard.push(row.to_vec());
    }
    if total_pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(button("◀", format!("mt:page:{}:{}", status_code(status), page - 1)));
        }
        if page + 1 < total_pages {
            nav.push(button("▶", format!("mt:page:{}:{}", status_code(status), page + 1)));
        }
        if !nav.is_empty() {
            keyboard.push(nav);
        }
    }
    keyboard.push(back(loc));
    (text, keyboard)
}

pub async fn list_for_profile(pool: &SqlitePool, profile_id: &str, loc: Locale, requested: usize) -> Result<(String, Keyboard), String> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_matches WHERE org_id=? AND hidden=0 AND (profile_a=? OR profile_b=?)")
        .bind(crate::mm::repository::ORG).bind(profile_id).bind(profile_id)
        .fetch_one(pool).await.map_err(|error| error.to_string())?;
    let page = crate::telegram::home::Page::new(requested, count as usize);
    let range = page.range();
    let rows = MatchRepo::page_for_profile(pool, profile_id, None, false, range.start as i64, range.len() as i64)
        .await.map_err(|error| error.to_string())?;
    let name = name_of(pool, profile_id).await;
    let mut text = match loc {
        Locale::En => format!("<b>Matches for {}</b>\n", esc(&name)),
        Locale::Fa => format!("<b>تطبیق‌ها با {}</b>\n", esc(&name)),
    };
    let mut keyboard: Keyboard = Vec::new();
    for (m, card) in &rows {
        let other = if m.profile_a == profile_id { &m.profile_b } else { &m.profile_a };
        let other_name = name_of(pool, other).await;
        let score = card.as_ref().and_then(|c| c.get("ranking_score")).and_then(|s| s.as_f64());
        text.push_str(&format!(
            "• {} — {}{}\n",
            esc(&other_name),
            esc(m.status.label_for(loc)),
            score.map(|s| format!(" · {s:.0}")).unwrap_or_default()
        ));
        keyboard.push(vec![button(loc.pick("Open", "باز کردن"), format!("mt:open:{}", m.id))]);
    }
    if rows.is_empty() {
        text.push_str(loc.pick("No matches yet.", "هنوز فرد متناسبی نیست."));
    }
    keyboard.extend(page.controls_with(loc, |page| format!("mt:pf:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Back to profile", "بازگشت به پروفایل"), format!("pr:open:{profile_id}"))]);
    Ok((text, keyboard))
}

// ------------------------------------------------------------------ card

fn dimension_lines(loc: Locale, card: &serde_json::Value) -> String {
    let Some(dimensions) = card.get("dimensions").and_then(|d| d.as_array()) else {
        return String::new();
    };
    let mut text = String::new();
    for dimension in dimensions {
        let label = dimension.get("label").and_then(|v| v.as_str()).unwrap_or("");
        let score = dimension.get("score").and_then(|v| v.as_f64());
        let status = dimension.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let value = match score {
            Some(score) => format!("{score:.0}"),
            None => status.replace('_', " "),
        };
        text.push_str(&format!("  {}: {}\n", esc(label), esc(&value)));
    }
    let _ = loc;
    text
}

fn event_line(loc: Locale, event: &EventRow) -> String {
    let from = event.from_status.as_deref().unwrap_or("—");
    let to = event.to_status.as_deref().unwrap_or("—");
    let _ = loc;
    format!("• {} {} → {}\n", esc(&event.actor), esc(from), esc(to))
}

pub async fn card(pool: &SqlitePool, id: &str, chat_id: i64, loc: Locale) -> Result<(String, Keyboard), String> {
    let m = MatchRepo::get(pool, id).await.map_err(|e| e.to_string())?.ok_or_else(|| stale_button(loc))?;
    let snap = MatchRepo::latest_snapshot(pool, id).await.map_err(|e| e.to_string())?;
    let card = snap.as_ref().map(|s| s.scorecard.clone());
    let a = name_of(pool, &m.profile_a).await;
    let b = name_of(pool, &m.profile_b).await;
    let mut text = format!("<b>{} ↔ {}</b>\n", esc(&a), esc(&b));
    text.push_str(&format!("{}: {}\n", loc.pick("Status", "وضعیت"), esc(m.status.label_for(loc))));
    if let Some(card) = &card {
        let score = card.get("ranking_score").and_then(|v| v.as_f64());
        let overall = card.get("overall").and_then(|v| v.as_f64());
        let confidence = card.get("confidence").and_then(|v| v.as_f64());
        let eligible = card.get("eligible").and_then(|v| v.as_bool()).unwrap_or(false);
        text.push_str(&format!(
            "{}: {} · {}: {} · {}: {}\n",
            loc.pick("Score", "امتیاز"),
            score.map(|s| format!("{s:.0}")).unwrap_or_else(|| "—".into()),
            loc.pick("Overall", "کلی"),
            overall.map(|s| format!("{s:.0}")).unwrap_or_else(|| "—".into()),
            loc.pick("Confidence", "اطمینان"),
            confidence.map(|s| format!("{:.0}%", s * 100.0)).unwrap_or_else(|| "—".into()),
        ));
        text.push_str(&format!(
            "{}: {}\n",
            loc.pick("Eligible", "واجد شرایط"),
            if eligible { loc.pick("yes", "بله") } else { loc.pick("no", "خیر") }
        ));
        let dims = dimension_lines(loc, card);
        if !dims.is_empty() {
            text.push_str(&format!("{}\n{}", loc.pick("Dimensions", "ابعاد"), dims));
        }
    }
    text.push_str(&format!(
        "{}: {} · {}: {}\n",
        loc.pick("A response", "پاسخ الف"),
        esc(&interest_label(loc, m.a_response)),
        loc.pick("B response", "پاسخ ب"),
        esc(&interest_label(loc, m.b_response)),
    ));
    if let Some(outcome) = m.outcome {
        text.push_str(&format!("{}: {}\n", loc.pick("Outcome", "نتیجه"), esc(&outcome_label(loc, outcome))));
    }
    if let Some(reason) = &m.hold_reason {
        text.push_str(&format!("{}: {}\n", loc.pick("On hold", "در انتظار"), esc(reason)));
    }
    if m.hidden {
        text.push_str(&format!("{}\n", loc.pick("Hidden", "پنهان")));
    }
    let notes = MatchRepo::notes(pool, id).await.unwrap_or_default();
    text.push_str(&format!("{}: {}\n", loc.pick("Notes", "یادداشت‌ها"), notes.len()));
    let events = MatchRepo::events(pool, id).await.unwrap_or_default();
    if !events.is_empty() {
        text.push_str(&format!("{}\n", loc.pick("Recent transitions", "تغییرهای اخیر")));
        for event in events.iter().take(5) {
            text.push_str(&event_line(loc, event));
        }
    }

    let mut keyboard: Keyboard = Vec::new();
    // Transitions, exactly the ones the state machine allows.
    let mut transition_buttons = Vec::new();
    for to in m.status.allowed_next() {
        let target = json!({"kind":"transition","match_id":m.id,"from_status":m.status.as_str(),"to":to.as_str()}).to_string();
        let token = make_token(pool, "match_action", &target, chat_id).await?;
        transition_buttons.push(button(to.label_for(loc), format!("mt:t:{token}")));
    }
    for row in transition_buttons.chunks(2) {
        keyboard.push(row.to_vec());
    }
    if can_record_responses(m.status) {
        for (side, label) in [("a", loc.pick("A", "الف")), ("b", loc.pick("B", "ب"))] {
            let mut row = Vec::new();
            for (response, text) in [(Interest::Interested, loc.pick("interested", "علاقه‌مند")), (Interest::NotInterested, loc.pick("not interested", "علاقه‌ای ندارد"))] {
                let target = json!({"kind":"response","match_id":m.id,"from_status":m.status.as_str(),"side":side,"response":response.as_str()}).to_string();
                let token = make_token(pool, "match_action", &target, chat_id).await?;
                row.push(button(format!("{label}: {text}"), format!("mt:r:{token}")));
            }
            keyboard.push(row);
        }
    }
    if can_record_outcome(m.status) {
        let mut outcome_buttons = Vec::new();
        for outcome in Outcome::ALL {
            let target = json!({"kind":"outcome","match_id":m.id,"from_status":m.status.as_str(),"outcome":outcome.as_str()}).to_string();
            let token = make_token(pool, "match_action", &target, chat_id).await?;
            outcome_buttons.push(button(outcome_label(loc, outcome), format!("mt:o:{token}")));
        }
        for row in outcome_buttons.chunks(2) {
            keyboard.push(row.to_vec());
        }
    }
    if m.hold_reason.is_some() {
        keyboard.push(vec![button(loc.pick("Release hold", "رفع انتظار"), format!("mt:hr:{}", m.id))]);
    } else {
        keyboard.push(vec![button(loc.pick("Hold", "در انتظار"), format!("mt:h:{}", m.id))]);
    }
    keyboard.push(vec![button(
        if m.hidden { loc.pick("Unhide", "نمایش") } else { loc.pick("Hide", "پنهان") },
        format!("mt:{}:{}", if m.hidden { "hu" } else { "hd" }, m.id),
    )]);
    keyboard.push(vec![
        button(loc.pick("Notes", "یادداشت"), format!("mt:n:{}", m.id)),
        button(loc.pick("Rescore", "امتیازدهی دوباره"), format!("mt:rs:{}", m.id)),
    ]);
    if let Some(event) = events.iter().find(|event| event.undo_event_id.is_some()) {
        keyboard.push(vec![button(loc.pick("Undo agent move", "برگرداندن تغییر دستیار هوشمند"), format!("mt:u:{}", event.id))]);
    }
    keyboard.push(vec![button(loc.pick("Introduction preview", "پیش‌نمایش معرفی"), format!("mt:ip:{}", m.id))]);
    keyboard.push(vec![
        button(loc.pick("AI prompt", "پرامپت هوش مصنوعی"), format!("mt:ap:{}", m.id)),
        button(loc.pick("AI analysis", "تحلیل هوش مصنوعی"), format!("mt:aa:{}", m.id)),
    ]);
    keyboard.push(vec![button(loc.pick("All matches", "همهٔ تطبیق‌ها"), "mt:list:-")]);
    Ok((text, keyboard))
}

async fn card_replies(pool: &SqlitePool, id: &str, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    match card(pool, id, chat_id, loc).await {
        Ok((text, keyboard)) => vec![card_reply(chat_id, message_id, text, keyboard)],
        Err(error) => vec![Reply::text(chat_id, error)],
    }
}

// ------------------------------------------------------------------ actions

pub async fn action(pool: &SqlitePool, token: &str, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    let Some(raw) = resolve_token(pool, "match_action", token).await else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let Ok(target) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let match_id = target.get("match_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let from_status = target.get("from_status").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let Some(m) = MatchRepo::get(pool, &match_id).await.ok().flatten() else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    if m.status.as_str() != from_status {
        let mut out = vec![Reply::text(chat_id, stale_button(loc))];
        out.extend(card_replies(pool, &match_id, chat_id, message_id, loc).await);
        return out;
    }
    let kind = target.get("kind").and_then(|v| v.as_str()).unwrap_or_default();
    match kind {
        "transition" => {
            let to: MatchStatus = match target.get("to").and_then(|v| v.as_str()).unwrap_or_default().parse() {
                Ok(to) => to,
                Err(_) => return vec![Reply::text(chat_id, stale_button(loc))],
            };
            if to == MatchStatus::Rejected {
                let state = json!({"flow":"match_reject","match_id":match_id,"from_status":from_status});
                let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
                let pair = pair_label(pool, &m.profile_a, &m.profile_b).await;
                let ask = loc.pick("send the reason for rejecting this match", "دلیل رد این فرد متناسب را بفرستید");
                return vec![super::render::flow_prompt(chat_id, loc, format!("{pair}: {ask}"))];
            }
            let eligible = MatchRepo::latest_snapshot(pool, &match_id)
                .await
                .ok()
                .flatten()
                .and_then(|s| s.scorecard.get("eligible").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            if matches!(to, MatchStatus::Recommended | MatchStatus::Approved) && !eligible {
                let state = json!({"flow":"match_override","match_id":match_id,"from_status":from_status,"to":to.as_str()});
                let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
                let pair = pair_label(pool, &m.profile_a, &m.profile_b).await;
                let ask = loc.pick(
                    "the rules exclude this pair — send a short override reason (at least 3 characters)",
                    "قوانین این زوج را کنار گذاشته‌اند — یک دلیل کوتاه برای استثنا (دست‌کم ۳ نویسه) بفرستید",
                );
                return vec![super::render::flow_prompt(chat_id, loc, format!("{pair}: {ask}"))];
            }
            match transition_match_as(pool, Actor::Matchmaker, &match_id, to, None, None, None, loc).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_transition", "match", &match_id, Some(&format!("{}->{}", from_status, to.as_str())), chat_id).await;
                    card_replies(pool, &match_id, chat_id, message_id, loc).await
                }
                Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
            }
        }
        "response" => {
            let side = target.get("side").and_then(|v| v.as_str()).unwrap_or_default();
            let response: Interest = match target.get("response").and_then(|v| v.as_str()).unwrap_or_default().parse() {
                Ok(response) => response,
                Err(_) => return vec![Reply::text(chat_id, stale_button(loc))],
            };
            match set_response_inner(pool, &match_id, side, response, loc).await {
                Ok(_) => {
                    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_response", "match", &match_id, Some(&format!("{side}:{}", response.as_str())), chat_id).await;
                    card_replies(pool, &match_id, chat_id, message_id, loc).await
                }
                Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
            }
        }
        "outcome" => {
            let outcome: Outcome = match target.get("outcome").and_then(|v| v.as_str()).unwrap_or_default().parse() {
                Ok(outcome) => outcome,
                Err(_) => return vec![Reply::text(chat_id, stale_button(loc))],
            };
            match record_outcome(pool, match_id.clone(), outcome, Some(loc.code().to_string())).await {
                Ok(_) => {
                    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_outcome", "match", &match_id, Some(outcome.as_str()), chat_id).await;
                    card_replies(pool, &match_id, chat_id, message_id, loc).await
                }
                Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
            }
        }
        _ => vec![Reply::text(chat_id, stale_button(loc))],
    }
}

/// A typed message while one of the match flows is open.
pub async fn handle_text(pool: &SqlitePool, chat_id: i64, loc: Locale, st: &serde_json::Value, text: &str) -> Vec<Reply> {
    let flow = st.get("flow").and_then(|v| v.as_str()).unwrap_or_default();
    let match_id = st.get("match_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let from_status = st.get("from_status").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    match flow {
        "match_reject" => match transition_match_as(pool, Actor::Matchmaker, &match_id, MatchStatus::Rejected, Some(text.to_string()), None, None, loc).await {
            Ok(()) => {
                MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_transition", "match", &match_id, Some(&format!("{}->rejected", from_status)), chat_id).await;
                let _ = super::state::clear_state(pool, chat_id).await;
                card_replies(pool, &match_id, chat_id, None, loc).await
            }
            Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
        },
        "match_override" => {
            let to: MatchStatus = match st.get("to").and_then(|v| v.as_str()).unwrap_or_default().parse() {
                Ok(to) => to,
                Err(_) => return vec![Reply::text(chat_id, stale_button(loc))],
            };
            match transition_match_as(pool, Actor::Matchmaker, &match_id, to, None, Some(text.to_string()), None, loc).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_transition", "match", &match_id, Some(&format!("{}->{} (override)", from_status, to.as_str())), chat_id).await;
                    let _ = super::state::clear_state(pool, chat_id).await;
                    card_replies(pool, &match_id, chat_id, None, loc).await
                }
                Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
            }
        }
        "match_hold" => match set_match_hold(pool, match_id.clone(), Some(text.to_string()), Some(loc.code().to_string())).await {
            Ok(_) => {
                MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_hold", "match", &match_id, None, chat_id).await;
                let _ = super::state::clear_state(pool, chat_id).await;
                card_replies(pool, &match_id, chat_id, None, loc).await
            }
            Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
        },
        "match_note" => match add_match_note_as(pool, Actor::Matchmaker, &match_id, text, loc).await {
            Ok(()) => {
                MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_note", "match", &match_id, None, chat_id).await;
                let _ = super::state::clear_state(pool, chat_id).await;
                card_replies(pool, &match_id, chat_id, None, loc).await
            }
            Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
        },
        _ => vec![Reply::text(chat_id, stale_button(loc))],
    }
}

pub async fn start_hold(pool: &SqlitePool, match_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let state = json!({"flow":"match_hold","match_id":match_id});
    let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
    let pair = match MatchRepo::get(pool, match_id).await.ok().flatten() {
        Some(m) => pair_label(pool, &m.profile_a, &m.profile_b).await,
        None => String::new(),
    };
    let ask = loc.pick("send the reason for the hold", "دلیل انتظار را بفرستید");
    vec![super::render::flow_prompt(chat_id, loc, format!("{pair}: {ask}"))]
}

pub async fn release_hold(pool: &SqlitePool, match_id: &str, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    match set_match_hold(pool, match_id.to_string(), None, Some(loc.code().to_string())).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_hold_cleared", "match", match_id, None, chat_id).await;
            card_replies(pool, match_id, chat_id, message_id, loc).await
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}

pub async fn set_hidden(pool: &SqlitePool, match_id: &str, hidden: bool, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    match set_match_hidden(pool, match_id.to_string(), hidden, Some(loc.code().to_string())).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, if hidden { "staff_match_hidden" } else { "staff_match_unhidden" }, "match", match_id, None, chat_id).await;
            card_replies(pool, match_id, chat_id, message_id, loc).await
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}

pub async fn start_note(pool: &SqlitePool, match_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let state = json!({"flow":"match_note","match_id":match_id});
    let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
    let pair = match MatchRepo::get(pool, match_id).await.ok().flatten() {
        Some(m) => pair_label(pool, &m.profile_a, &m.profile_b).await,
        None => String::new(),
    };
    let ask = loc.pick("send the note text", "متن یادداشت را بفرستید");
    vec![super::render::flow_prompt(chat_id, loc, format!("{pair}: {ask}"))]
}

pub async fn rescore(pool: &SqlitePool, match_id: &str, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    match rescore_match(pool, match_id.to_string(), None, None, Some(loc.code().to_string())).await {
        Ok(_) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_rescore", "match", match_id, None, chat_id).await;
            card_replies(pool, match_id, chat_id, message_id, loc).await
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}

pub async fn undo(pool: &SqlitePool, event_id: i64, chat_id: i64, message_id: Option<i64>, loc: Locale) -> Vec<Reply> {
    match undo_transition(pool, event_id, loc).await {
        Ok(match_id) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_match_undo", "match", &match_id, Some(&event_id.to_string()), chat_id).await;
            card_replies(pool, &match_id, chat_id, message_id, loc).await
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}

pub async fn intro_preview(pool: &SqlitePool, match_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(m) = MatchRepo::get(pool, match_id).await.ok().flatten() else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let mut text = match loc {
        Locale::En => "<b>Introduction preview</b>\n".to_string(),
        Locale::Fa => "<b>پیش‌نمایش معرفی</b>\n".to_string(),
    };
    for (me, other) in [(&m.profile_a, &m.profile_b), (&m.profile_b, &m.profile_a)] {
        let name = name_of(pool, me).await;
        match crate::telegram::notify::introduction_message(pool, &m, other, loc).await {
            Ok((body, _)) => text.push_str(&format!("\n<b>{}</b>\n{}\n", esc(&name), body)),
            Err(error) => return vec![Reply::text(chat_id, failed(loc, &error))],
        }
    }
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_intro_preview", "match", match_id, None, chat_id).await;
    vec![Reply::Ephemeral { chat_id, text, delete_after_secs: 600 }]
}

pub async fn ai_preview(pool: &SqlitePool, match_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::ai::commands::preview_match(pool, match_id, loc).await {
        Ok(preview) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_ai_preview", "match", match_id, None, chat_id).await;
            let text = format!(
                "<b>{}</b>\n<b>System</b>\n<pre>{}</pre>\n<b>User</b>\n<pre>{}</pre>",
                esc(loc.pick("AI prompt preview", "پیش‌نمایش پرامپت هوش مصنوعی")),
                esc(&preview.system),
                esc(&preview.user)
            );
            vec![Reply::Ephemeral { chat_id, text, delete_after_secs: 600 }]
        }
        Err(error) => {
            log::warn!("staff AI analysis failed: {error}");
            vec![Reply::text(chat_id, failure(loc, Failure::classify(&error)))]
        }
    }
}

pub async fn ai_analysis(pool: &SqlitePool, match_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match crate::ai::commands::analyse_match(pool, match_id, loc).await {
        Ok(view) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_ai_analysis", "match", match_id, None, chat_id).await;
            let text = analysis_text(&view, loc);
            vec![Reply::Ephemeral { chat_id, text, delete_after_secs: 600 }]
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
    }
}

/// Render an analysis view as the message text. Shared by the inline path and the durable job runner.
pub(crate) fn analysis_text(view: &crate::ai::service::PairView, loc: Locale) -> String {
    let mut text = format!("<b>{}</b>\n", esc(loc.pick("AI analysis", "تحلیل هوش مصنوعی")));
    let sections: [(&str, &str, &Vec<matchmaking_core::ai::Claim>); 5] = [
        ("Why it may work", "چرا ممکن است کار کند", &view.analysis.why_it_may_work),
        ("Potential challenges", "چالش‌های احتمالی", &view.analysis.potential_challenges),
        ("Important differences", "تفاوت‌های مهم", &view.analysis.important_differences),
        ("Questions to discuss", "پرسش‌هایی برای گفتگو", &view.analysis.questions_to_discuss),
        ("Missing information", "اطلاعات ناقص", &view.analysis.missing_information),
    ];
    for (en, fa, claims) in sections {
        if claims.is_empty() {
            continue;
        }
        text.push_str(&format!("\n<b>{}</b>\n", esc(loc.pick(en, fa))));
        for claim in claims {
            text.push_str(&format!("• {}\n", esc(&claim.text)));
        }
    }
    if let Some(overall) = &view.analysis.overall_assessment {
        text.push_str(&format!("\n<b>{}</b>\n{}\n", esc(loc.pick("Overall", "کلی")), esc(&overall.text)));
    }
    text
}

/// The dimension breakdown for one candidate, computed on demand (the cached list is not rescored).
pub async fn score_breakdown(pool: &SqlitePool, profile_id: &str, rule_set_id: &str, candidate_id: &str, loc: Locale) -> String {
    let Ok(Some((_, set, _))) = MmRepository::get_rule_set(pool, rule_set_id, None).await else {
        return failed(loc, "rule set");
    };
    let Ok(config) = ScoringConfigRepo::effective_for_rule_set(pool, rule_set_id).await else {
        return failed(loc, "config");
    };
    if let Err(error) = crate::mm::match_commands::require_opposite_gender(pool, profile_id, candidate_id, loc).await {
        return esc(&error);
    }
    match compute_scorecard(pool, &set, &config.definition, profile_id, candidate_id, &std::collections::BTreeMap::new()).await {
        Ok(card) => {
            let mut text = format!("<b>{}</b>\n", esc(loc.pick("Score breakdown", "جزئیات امتیاز")));
            text.push_str(&format!(
                "{}: {} · {}: {} · {}: {}\n",
                loc.pick("Score", "امتیاز"),
                card.ranking_score.map(|s| format!("{s:.0}")).unwrap_or_else(|| "—".into()),
                loc.pick("Overall", "کلی"),
                card.overall.map(|s| format!("{s:.0}")).unwrap_or_else(|| "—".into()),
                loc.pick("Confidence", "اطمینان"),
                card.confidence.map(|s| format!("{:.0}%", s * 100.0)).unwrap_or_else(|| "—".into()),
            ));
            for dimension in &card.dimensions {
                let value = match dimension.score {
                    Some(score) => format!("{score:.0}"),
                    None => format!("{:?}", dimension.status).to_lowercase().replace('_', " "),
                };
                text.push_str(&format!("• {}: {}\n", esc(&dimension.label), esc(&value)));
            }
            text
        }
        Err(error) => failed(loc, &error),
    }
}

/// The status label, for the list header.
pub fn status_text(loc: Locale, status: MatchStatus) -> String {
    status.label_for(loc).to_string()
}

/// A short reference used by push notices.
pub fn profile_ref(profile_id: &str) -> String {
    short(profile_id)
}

/// A match's live status, used by the engine to decide whether a stale tap should re-render.
pub async fn live_status(pool: &SqlitePool, match_id: &str) -> Option<MatchStatus> {
    MatchRepo::get(pool, match_id).await.ok().flatten().map(|m| m.status)
}
