//! Entry point for the staff bot: the access gate, and routing of commands and callbacks.
//!
//! The gate is deliberately narrow. A message is served only when it is a private chat, the sender is a person,
//! `from.id == chat.id`, and the chat is on the staff list. A private chat that is not on the list gets one
//! fixed bilingual refusal, at most once an hour; group chats and callbacks from unknown users are ignored.

use matchmaking_core::Locale;
use sqlx::SqlitePool;

use super::access::{can, Area, Role};
use super::{menu, ops, render, state, StaffRuntime};
use crate::mm::repository::MmRepository;
use crate::telegram::engine::parse_command;
use crate::telegram::status::StatusKey;
use crate::telegram::types::{button, CallbackQuery, Message, Reply, Update};
use crate::telegram::worker::Ctx;

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// The longest a Telegram callback token may be.
pub const MAX_CALLBACK_BYTES: usize = 64;

/// Build a callback token, asserting in debug builds that it fits Telegram's 64-byte limit.
fn token(data: impl Into<String>) -> String {
    let data = data.into();
    debug_assert!(data.len() <= MAX_CALLBACK_BYTES, "callback data too long: {data}");
    data
}

pub async fn handle_update(pool: &SqlitePool, update: &Update, ctx: &Ctx) -> R {
    let Some(staff) = ctx.staff.as_ref() else { return Ok(vec![]) };
    if let Some(cb) = &update.callback_query {
        return handle_callback(pool, staff, ctx, cb).await;
    }
    if let Some(msg) = &update.message {
        let mut replies = handle_message(pool, staff, ctx, msg).await?;
        if !msg.text.as_deref().is_some_and(|text| crate::telegram::bottom_menu::find(menu::ENTRIES, text).is_some()) {
            add_home_buttons(&mut replies, state::locale(pool, msg.chat.id).await.unwrap_or(Locale::Fa));
        }
        return Ok(replies);
    }
    Ok(vec![])
}

// ------------------------------------------------------------------ messages

async fn handle_message(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, msg: &Message) -> R {
    if msg.chat.kind != "private" {
        return Ok(vec![]);
    }
    let Some(from) = &msg.from else { return Ok(vec![]) };
    if from.is_bot || from.id != msg.chat.id {
        return Ok(vec![]);
    }
    let chat_id = msg.chat.id;
    let Some(role) = staff.role_of(chat_id) else {
        if staff.should_refuse(chat_id) {
            return Ok(vec![Reply::remove_keyboard(chat_id, render::refusal())]);
        }
        return Ok(vec![]);
    };
    let loc = state::locale(pool, chat_id).await.map_err(err)?;
    let text = msg.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if let Some(entry) = text.and_then(|text| crate::telegram::bottom_menu::find(menu::ENTRIES, text)) {
        crate::runtime::metrics::inc_telegram_menu_tap("staff", false);
        if !menu::entries(role).any(|allowed| allowed.key == entry.key) {
            return Ok(vec![render::permission_reply(chat_id, loc)]);
        }
        drop_open_flow(pool, chat_id).await?;
        let mut replies = route_command(pool, staff, ctx, chat_id, role, loc, &format!("/{}", entry.command)).await?;
        for reply in &mut replies {
            if let Reply::Menu { message_id, .. } = reply {
                *message_id = None;
            }
        }
        crate::telegram::bottom_menu::remove_back(&mut replies);
        return Ok(replies);
    }
    let is_command = text.map(|t| t.starts_with('/')).unwrap_or(false);
    let is_image_document = msg
        .document
        .as_ref()
        .and_then(|d| d.mime_type.as_deref())
        .map(|mime| mime.starts_with("image/"))
        .unwrap_or(false);
    let has_image = msg.photo.is_some() || is_image_document;
    let has_document = msg.document.is_some() && !is_image_document;
    let forwarded = msg.forward_origin.is_some();
    if !is_command && (text.is_some() || has_image || has_document || forwarded) {
        // 1. An open flow takes the message. A flow left idle past its lifetime is cleared and the message is
        //    routed normally, so a stale reply never captures the next thing a matchmaker types.
        let stored = state::get(pool, chat_id).await.map_err(err)?;
        if let Some(active) = stored.as_ref().and_then(|s| s.state.clone()) {
            if stored.as_ref().is_some_and(|s| s.flow_expired()) {
                let flow = stored.as_ref().and_then(|s| s.flow()).unwrap_or_default().to_string();
                state::clear_state(pool, chat_id).await.map_err(err)?;
                let mut replies = vec![Reply::text(chat_id, render::flow_expired(loc, &render::flow_label(loc, &flow)))];
                replies.extend(route_payload(pool, staff, ctx, chat_id, role, loc, msg, text, has_image, has_document, forwarded).await?);
                return Ok(replies);
            }
            return Ok(super::editor::handle_input(pool, ctx, chat_id, loc, &active, msg).await);
        }
        return route_payload(pool, staff, ctx, chat_id, role, loc, msg, text, has_image, has_document, forwarded).await;
    }
    match text {
        Some(text) => route_command(pool, staff, ctx, chat_id, role, loc, text).await,
        None => show_home(pool, chat_id, role, loc).await,
    }
}

/// Route a non-command staff message once no flow is open. With intake on, a photo, an image or `.txt`/`.json`
/// document, a forwarded message, or typed text that names at least three recognised fields goes to intake; any
/// other text runs a profile search instead of silently opening a bundle.
#[allow(clippy::too_many_arguments)]
async fn route_payload(
    pool: &SqlitePool,
    staff: &StaffRuntime,
    ctx: &Ctx,
    chat_id: i64,
    role: Role,
    loc: Locale,
    msg: &Message,
    text: Option<&str>,
    has_image: bool,
    has_document: bool,
    forwarded: bool,
) -> R {
    if staff.intake_enabled() {
        if has_document {
            return Ok(super::batch::handle(pool, ctx, chat_id, loc, msg).await);
        }
        let is_template = match text {
            Some(text) => template_fields(pool, text).await >= 3,
            None => false,
        };
        if has_image || forwarded || is_template {
            return crate::intake::live::collect_staff_message_with(
                pool,
                chat_id,
                msg,
                Some(staff.intake_bundle_window_secs()),
                Some(staff.intake_quiet_secs()),
            )
            .await;
        }
    }
    match text {
        Some(text) => search_screen(pool, staff, chat_id, msg.message_id, loc, text).await,
        None => show_home(pool, chat_id, role, loc).await,
    }
}

/// How many distinct fields the text names through labelled lines.
async fn template_fields(pool: &SqlitePool, text: &str) -> usize {
    match MmRepository::registry(pool).await {
        Ok(registry) => matchmaking_core::labelled_field_count(&registry, text),
        Err(_) => 0,
    }
}

/// Run a profile search for typed text, offering "Add as new profile" when intake is on.
async fn search_screen(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, message_id: i64, loc: Locale, text: &str) -> R {
    let add_new = if staff.intake_enabled() {
        super::oversight::store_intake_text(pool, chat_id, message_id, text).await.ok()
    } else {
        None
    };
    let (text, keyboard) = super::oversight::find_screen(pool, text, 0, chat_id, loc, add_new.as_deref()).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn route_command(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, chat_id: i64, role: Role, loc: Locale, text: &str) -> R {
    let Some((cmd, arg)) = parse_command(text) else {
        return show_home(pool, chat_id, role, loc).await;
    };
    match cmd.as_str() {
        "start" | "menu" => {
            let dropped = drop_open_flow(pool, chat_id).await?;
            let mut replies = show_home(pool, chat_id, role, loc).await?;
            if dropped { replies.insert(0, Reply::text(chat_id, render::unfinished_step_dropped(loc))); }
            Ok(replies)
        }
        "help" => show_home(pool, chat_id, role, loc).await,
        "cancel" => {
            state::clear_state(pool, chat_id).await.map_err(err)?;
            Ok(vec![Reply::text(chat_id, render::cancelled(loc))])
        }
        "language" => Ok(vec![Reply::with_keyboard(chat_id, render::language_prompt(loc), language_keyboard())]),
        "ops" => show_ops(pool, staff, ctx, chat_id, role, loc, &arg).await,
        "intake" => show_intake(pool, chat_id, loc).await,
        "find" => show_find(pool, chat_id, loc, &arg).await,
        "matches" => show_matches(pool, chat_id, loc).await,
        "inbox" => show_inbox(pool, chat_id, loc).await,
        "batch" => start_batch(pool, staff, chat_id, role, loc).await,
        "agent" => show_agent(pool, chat_id, loc).await,
        "settings" => show_settings(pool, staff, chat_id, role, loc).await,
        "export" => show_export(pool, chat_id, loc).await,
        _ => show_home(pool, chat_id, role, loc).await,
    }
}

async fn start_batch(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, role: Role, loc: Locale) -> R {
    if !can(role, Area::Intake) {
        return Ok(vec![render::permission_reply(chat_id, loc)]);
    }
    if !staff.intake_enabled() {
        return Ok(vec![Reply::text(chat_id, intake_disabled(loc))]);
    }
    state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "batch_upload"}))).await.map_err(err)?;
    Ok(vec![render::flow_prompt(chat_id, loc, ask_batch_file(loc))])
}

fn intake_disabled(loc: Locale) -> String {
    loc.pick("Intake is disabled.", "ورودی غیرفعال است.").to_string()
}

fn ask_batch_file(loc: Locale) -> String {
    loc.pick("Send a .txt or .json file.", "یک فایل .txt یا .json بفرستید.").to_string()
}

async fn show_intake(pool: &SqlitePool, chat_id: i64, loc: Locale) -> R {
    let text = super::oversight::intake_summary(pool, loc).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, super::oversight::intake_keyboard(loc))])
}

async fn show_find(pool: &SqlitePool, chat_id: i64, loc: Locale, query: &str) -> R {
    let (text, keyboard) = super::oversight::find_screen(pool, query, 0, chat_id, loc, None).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_matches(pool: &SqlitePool, chat_id: i64, loc: Locale) -> R {
    let (text, keyboard) = super::matches::list_screen(pool, None, 0, loc).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_inbox(pool: &SqlitePool, chat_id: i64, loc: Locale) -> R {
    let (text, keyboard) = super::inbox::screen(pool, loc).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_agent(pool: &SqlitePool, chat_id: i64, loc: Locale) -> R {
    let (text, keyboard) = super::agent::screen(pool, loc).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_settings(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, role: Role, loc: Locale) -> R {
    if !can(role, Area::Settings) {
        return Ok(vec![render::permission_reply(chat_id, loc)]);
    }
    let config = super::settings::current_config(staff);
    let (text, keyboard) = super::settings::screen(pool, &config, loc).await;
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_export(_pool: &SqlitePool, chat_id: i64, loc: Locale) -> R {
    let (text, keyboard) = super::export::warning(loc);
    Ok(vec![Reply::with_keyboard(chat_id, text, keyboard)])
}

async fn show_home(pool: &SqlitePool, chat_id: i64, role: Role, loc: Locale) -> R {
    let menu_id = state::get(pool, chat_id).await.map_err(err)?.and_then(|stored| stored.menu_message_id);
    Ok(vec![overview(pool, chat_id, menu_id, role, loc).await])
}

async fn overview(pool: &SqlitePool, chat_id: i64, message_id: Option<i64>, role: Role, loc: Locale) -> Reply {
    let (inbox, _) = super::inbox::screen(pool, loc).await;
    Reply::menu(chat_id, message_id, format!("{}\n\n{inbox}", render::home_title(loc)), menu::home_keyboard(loc, role))
}

fn language_keyboard() -> crate::telegram::types::Keyboard {
    vec![vec![
        button("English", token("lang:set:en")),
        button("فارسی", token("lang:set:fa")),
    ]]
}

async fn show_ops(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, chat_id: i64, role: Role, loc: Locale, arg: &str) -> R {
    if !can(role, Area::Ops) {
        return Ok(vec![render::permission_reply(chat_id, loc)]);
    }
    let mut parts = arg.split_whitespace();
    let sub = parts.next().unwrap_or("");
    let rest = parts.collect::<Vec<_>>().join(" ");
    if sub.is_empty() {
        let menu_id = state::get(pool, chat_id).await.map_err(err)?.and_then(|s| s.menu_message_id);
        return Ok(vec![Reply::menu(chat_id, menu_id, render::ops_title(loc), menu::ops_keyboard(loc))]);
    }
    if sub == "doctor" {
        if let Some(jobs) = &ctx.jobs {
            let spec = crate::staff::jobs::JobSpec {
                kind: crate::staff::jobs::JobKind::OpsDoctor,
                chat_id,
                locale: loc,
                payload: serde_json::json!({}),
                dedupe_key: format!("ops_doctor:{chat_id}"),
                initial_text: render::job_stage(loc, 1, 1, render::StageName::RunningChecks),
            };
            return match jobs.enqueue(spec).await {
                Ok(reply) => Ok(vec![reply]),
                Err(e) => {
                    log::warn!("could not enqueue the ops doctor: {e}");
                    Ok(vec![Reply::text(chat_id, render::failure(loc, render::Failure::Internal))])
                }
            };
        }
    }
    let text = run_ops(pool, staff, ctx, chat_id, loc, sub, &rest).await;
    Ok(vec![Reply::text(chat_id, text)])
}

fn telegram_state(ctx: &Ctx) -> String {
    ctx.state.lock().map(|s| s.as_str()).unwrap_or("unknown").to_string()
}

async fn run_ops(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, chat_id: i64, loc: Locale, sub: &str, rest: &str) -> String {
    let result: Result<String, String> = match sub {
        "status" => ops::status_text(pool, loc, &telegram_state(ctx)).await,
        "pause" => ops::pause_text(pool, loc, chat_id).await,
        "resume" => ops::resume_text(pool, loc, chat_id).await,
        "spend" => ops::spend_text(pool, loc).await,
        "digest" => ops::digest_text(pool, loc).await,
        "veto" => ops::veto_text(pool, loc, chat_id, rest).await,
        "reload" => run_reload(pool, staff, chat_id, loc).await,
        "doctor" => ops::doctor_text(loc).await,
        _ => Ok(menu_text(loc)),
    };
    match result {
        Ok(text) => text,
        Err(error) => render::failed(loc, &error),
    }
}

fn menu_text(loc: Locale) -> String {
    render::ops_title(loc)
}

async fn run_reload(pool: &SqlitePool, staff: &StaffRuntime, chat_id: i64, loc: Locale) -> Result<String, String> {
    let Some(rctx) = staff.reload() else { return Err("reload is not available".into()) };
    let outcome = crate::runtime::headless::reload_config(
        pool,
        &rctx.config,
        rctx.config_path.as_deref(),
        rctx.token.as_ref().map(|t| t.as_str()),
        &rctx.env,
        "staff_bot",
        Some(chat_id),
        Some(staff),
    )
    .await
    .map_err(|e| match e {
        crate::runtime::headless::ReloadError::Invalid(issues) => issues.join("; "),
        crate::runtime::headless::ReloadError::Failed(error) => error,
    })?;
    let restart: Vec<&str> = outcome.restart_required.iter().map(String::as_str).collect();
    Ok(render::reload_done(loc, &restart))
}

// ------------------------------------------------------------------ callbacks

fn toast(id: &str, text: Option<String>) -> Reply {
    Reply::AnswerCallback { id: id.to_string(), text }
}

fn parse_match_status(code: &str) -> Option<matchmaking_core::MatchStatus> {
    if code == "-" {
        None
    } else {
        code.parse().ok()
    }
}

async fn drop_open_flow(pool: &SqlitePool, chat_id: i64) -> Result<bool, String> {
    let open = state::get(pool, chat_id).await.map_err(err)?.is_some_and(|stored| stored.flow().is_some());
    state::clear_state(pool, chat_id).await.map_err(err)?;
    Ok(open)
}

fn add_home_buttons(replies: &mut [Reply], loc: Locale) {
    for reply in replies {
        let keyboard = match reply {
            Reply::Send { keyboard: Some(keyboard), .. } | Reply::Menu { keyboard, .. } => keyboard,
            _ => continue,
        };
        if keyboard.iter().flatten().any(|button| button.callback_data.starts_with("home:open:")) {
            continue;
        }
        if keyboard.iter().flatten().any(|button| button.callback_data == "home:back") {
            continue;
        } else if let Some(row) = keyboard.iter_mut().rev().find(|row| row.iter().any(|button|
            button.callback_data == "flow:cancel" || button.text.starts_with(loc.pick("Back", "بازگشت")))) {
            row.extend(render::home_row(loc));
        } else {
            keyboard.push(render::home_row(loc));
        }
    }
}

async fn handle_callback(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, cb: &CallbackQuery) -> R {
    let mut replies = route_callback(pool, staff, ctx, cb).await?;
    if !replies.iter().any(|reply| matches!(reply, Reply::Menu { .. } | Reply::Send { .. })) {
        return Ok(replies);
    }
    let chat_id = cb.message.as_ref().map_or(cb.from.id, |message| message.chat.id);
    let loc = state::locale(pool, chat_id).await.map_err(err)?;
    for reply in &mut replies {
        if matches!(reply, Reply::Send { text, keyboard: None, .. } if *text == render::stale_button(loc)) {
            *reply = render::stale_reply(chat_id, loc);
        }
    }
    if !replies.iter().any(|reply| matches!(reply, Reply::Menu { .. } | Reply::Send { keyboard: Some(_), .. })) {
        return Ok(replies);
    }
    add_home_buttons(&mut replies, loc);
    if let Some(message) = &cb.message {
        let operation: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM mm_intake_queue WHERE chat_id=? AND receipt_message_id=?
                 UNION ALL SELECT 1 FROM mm_staff_jobs WHERE chat_id=? AND message_id=?)"
        ).bind(chat_id).bind(message.message_id).bind(chat_id).bind(message.message_id)
            .fetch_one(pool).await.map_err(err)?;
        for reply in &mut replies {
            match reply {
                Reply::Menu { message_id, .. } if operation => *message_id = None,
                Reply::Send { chat_id, text, keyboard: Some(keyboard) } if !operation => {
                    *reply = Reply::menu(*chat_id, Some(message.message_id), std::mem::take(text), std::mem::take(keyboard));
                    break;
                }
                Reply::Menu { message_id, .. } => {
                    *message_id = Some(message.message_id);
                    break;
                }
                _ => {}
            }
        }
    }
    Ok(replies)
}

async fn route_callback(pool: &SqlitePool, staff: &StaffRuntime, ctx: &Ctx, cb: &CallbackQuery) -> R {
    let from = &cb.from;
    if from.is_bot {
        return Ok(vec![toast(&cb.id, None)]);
    }
    let (chat_id, kind) = cb
        .message
        .as_ref()
        .map(|m| (m.chat.id, m.chat.kind.as_str()))
        .unwrap_or((from.id, "private"));
    if kind != "private" || from.id != chat_id {
        return Ok(vec![toast(&cb.id, None)]);
    }
    let Some(role) = staff.role_of(from.id) else {
        let mut replies = vec![toast(&cb.id, None)];
        if cb.message.is_some() && crate::telegram::bottom_menu::installed(pool, crate::telegram::repo::Bot::Staff, chat_id).await.map_err(err)? {
            replies.push(Reply::remove_keyboard(chat_id, render::refusal()));
        }
        return Ok(replies);
    };
    let loc = state::locale(pool, chat_id).await.map_err(err)?;
    let Some(callback) = cb.data.as_deref().and_then(super::callback::Callback::parse) else {
        return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
    };
    let parts = callback.parts();
    if matches!(callback.route, super::callback::Route::Operations | super::callback::Route::Settings) && role != Role::Owner {
        return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
    }
    match parts {
        ["home", "back"] => {
            let dropped = drop_open_flow(pool, chat_id).await?;
            Ok(vec![
                toast(&cb.id, dropped.then(|| render::unfinished_step_dropped(loc).to_string())),
                overview(pool, chat_id, cb.message.as_ref().map(|m| m.message_id), role, loc).await,
            ])
        }
        ["in", "rr", id] => {
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]); };
            let row = crate::intake::repo::retry_row(pool, chat_id, id).await?;
            match row {
                Some(row) => Ok(vec![toast(&cb.id, None), crate::intake::receipt::reply(pool, &row, chat_id, loc).await]),
                None => Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            }
        }
        ["home", "open", area] => {
            let Some(area) = Area::parse(area) else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            if !can(role, area) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            if area == Area::Ops {
                return Ok(vec![
                    toast(&cb.id, None),
                    Reply::menu(chat_id, cb.message.as_ref().map(|m| m.message_id), render::ops_title(loc), menu::ops_keyboard(loc)),
                ]);
            }
            if area == Area::Intake {
                let text = super::oversight::intake_summary(pool, loc).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, super::oversight::intake_keyboard(loc))]);
            }
            if area == Area::Profiles {
                let (text, keyboard) = super::oversight::find_screen(pool, "", 0, chat_id, loc, None).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]);
            }
            if area == Area::Matches {
                let (text, keyboard) = super::matches::list_screen(pool, None, 0, loc).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]);
            }
            if area == Area::Inbox {
                let (text, keyboard) = super::inbox::screen(pool, loc).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]);
            }
            if area == Area::Agent {
                let (text, keyboard) = super::agent::screen(pool, loc).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]);
            }
            if area == Area::Settings {
                let config = super::settings::current_config(staff);
                let (text, keyboard) = super::settings::screen(pool, &config, loc).await;
                return Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]);
            }
            if !area.built() {
                return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
            }
            Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)])
        }
        ["lang", "set", code] => {
            let new = match *code {
                "en" => Locale::En,
                "fa" => Locale::Fa,
                _ => return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            };
            state::set_locale(pool, chat_id, new).await.map_err(err)?;
            Ok(vec![
                toast(&cb.id, Some(render::language_changed(new))),
                overview(pool, chat_id, cb.message.as_ref().map(|m| m.message_id), role, new).await,
            ])
        }
        ["flow", "cancel"] => {
            let stored = state::get(pool, chat_id).await.map_err(err)?;
            let flow = stored.as_ref().and_then(|s| s.flow()).unwrap_or_default().to_string();
            let profile_id = stored
                .as_ref()
                .and_then(|s| s.state.as_ref())
                .and_then(|v| v.get("profile_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            state::clear_state(pool, chat_id).await.map_err(err)?;
            if let Some(profile_id) = profile_id {
                if flow == "profile_edit" {
                    let mut out = vec![toast(&cb.id, Some(render::edit_cancelled(loc)))];
                    match super::oversight::card(pool, &profile_id, chat_id, loc).await {
                        Ok((text, keyboard)) => out.push(Reply::with_keyboard(chat_id, text, keyboard)),
                        Err(e) => out.push(Reply::text(chat_id, e)),
                    }
                    return Ok(out);
                }
                if flow == "profile_photo_add" {
                    let mut out = vec![toast(&cb.id, Some(render::edit_cancelled(loc)))];
                    out.extend(super::editor::photos(pool, &profile_id, chat_id, loc).await);
                    return Ok(out);
                }
            }
            Ok(vec![toast(&cb.id, Some(render::cancelled(loc)))])
        }
        ["it", "add", token] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Some((message_id, text)) = super::oversight::take_intake_text(pool, token).await else {
                return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
            };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(
                crate::intake::live::collect_staff_text(
                    pool,
                    chat_id,
                    message_id,
                    &text,
                    Some(staff.intake_bundle_window_secs()),
                    Some(staff.intake_quiet_secs()),
                )
                .await
                .map_err(err)?,
            );
            Ok(out)
        }
        ["ops", "veto", run_id] => {
            if !can(role, Area::Ops) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let text = run_ops(pool, staff, ctx, chat_id, loc, "veto", run_id).await;
            Ok(vec![toast(&cb.id, None), Reply::text(chat_id, text)])
        }
        ["ops", action] => {
            if !can(role, Area::Ops) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            if *action == "doctor" {
                if let Some(jobs) = &ctx.jobs {
                    let spec = crate::staff::jobs::JobSpec {
                        kind: crate::staff::jobs::JobKind::OpsDoctor,
                        chat_id,
                        locale: loc,
                        payload: serde_json::json!({}),
                        dedupe_key: format!("ops_doctor:{chat_id}"),
                        initial_text: render::job_stage(loc, 1, 1, render::StageName::RunningChecks),
                    };
                    let mut out = vec![toast(&cb.id, None)];
                    match jobs.enqueue(spec).await {
                        Ok(reply) => out.push(reply),
                        Err(e) => {
                            log::warn!("could not enqueue the ops doctor: {e}");
                            out.push(Reply::text(chat_id, render::failure(loc, render::Failure::Internal)));
                        }
                    }
                    return Ok(out);
                }
            }
            let text = run_ops(pool, staff, ctx, chat_id, loc, action, "").await;
            Ok(vec![toast(&cb.id, None), Reply::text(chat_id, text)])
        }
        ["intake", "retry"] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let text = super::oversight::retry_failed(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, super::oversight::intake_keyboard(loc))])
        }
        ["in", code, token] if matches!(*code, "bcx" | "brs" | "brt") => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (kind, action) = match *code {
                "bcx" => ("batch_cancel", "cancel"),
                "brs" => ("batch_resume", "resume"),
                _ => ("batch_retry", "retry"),
            };
            let Some(prefix) = super::batch::resolve_handle(pool, kind, token).await else {
                return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
            };
            let (text, keyboard) = super::batch::apply_control(pool, chat_id, action, &prefix, loc).await;
            let mut out = vec![toast(&cb.id, None)];
            if let Some(message_id) = cb.message.as_ref().map(|m| m.message_id) {
                match &ctx.pump {
                    Some(pump) => pump.set(StatusKey::Batch(prefix), chat_id, Some(message_id), text, keyboard, true),
                    None => out.push(Reply::edit(chat_id, message_id, text, keyboard)),
                }
            }
            Ok(out)
        }
        ["intake", "dups"] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::oversight::duplicates(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["intake", "leftover"] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::oversight::leftover(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["intake", "dup", id, action] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let action = match *action {
                "a" => super::oversight::DupAction::ArchiveOther,
                "t" => super::oversight::DupAction::ArchiveThis,
                _ => super::oversight::DupAction::Resolve,
            };
            let text = super::oversight::resolve_duplicate(pool, id, action, chat_id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::text(chat_id, text)])
        }
        ["sug", id, action] => {
            if !can(role, Area::Intake) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let text = super::oversight::decide_leftover(pool, id, *action == "a", chat_id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::text(chat_id, text)])
        }
        ["pr", "open", id] => {
            if !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            match super::oversight::card(pool, id, chat_id, loc).await {
                Ok((text, keyboard)) => Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]),
                Err(_) => Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            }
        }
        ["pr", "rev", token] => {
            if !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            match super::oversight::reveal(pool, token, chat_id, loc).await {
                Ok((text, _field)) => Ok(vec![
                    toast(&cb.id, None),
                    Reply::Ephemeral { chat_id, text, delete_after_secs: 600 },
                ]),
                Err(_) => Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            }
        }
        ["pr", "find", token, page] => {
            if !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let page = page.parse::<usize>().unwrap_or(0);
            let query = super::oversight::find_query(pool, token).await.unwrap_or_default();
            let (text, keyboard) = super::oversight::find(pool, &query, page, Some(token), loc, None).await;
            let reply = match cb.message.as_ref().map(|m| m.message_id) {
                Some(id) => Reply::Edit { chat_id, message_id: id, text, keyboard: Some(keyboard) },
                None => Reply::with_keyboard(chat_id, text, keyboard),
            };
            Ok(vec![toast(&cb.id, None), reply])
        }
        ["pr", "find", page] => {
            if !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let page = page.parse::<usize>().unwrap_or(0);
            let (text, keyboard) = super::oversight::find(pool, "", page, None, loc, None).await;
            let reply = match cb.message.as_ref().map(|m| m.message_id) {
                Some(id) => Reply::Edit { chat_id, message_id: id, text, keyboard: Some(keyboard) },
                None => Reply::with_keyboard(chat_id, text, keyboard),
            };
            Ok(vec![toast(&cb.id, None), reply])
        }
        ["mt", "list", code] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::matches::list_screen(pool, parse_match_status(code), 0, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["mt", "page", code, page] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let page = page.parse::<usize>().unwrap_or(0);
            let (text, keyboard) = super::matches::list_screen(pool, parse_match_status(code), page, loc).await;
            let reply = match cb.message.as_ref().map(|m| m.message_id) {
                Some(id) => Reply::Edit { chat_id, message_id: id, text, keyboard: Some(keyboard) },
                None => Reply::with_keyboard(chat_id, text, keyboard),
            };
            Ok(vec![toast(&cb.id, None), reply])
        }
        ["mt", "open", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            match super::matches::card(pool, id, chat_id, loc).await {
                Ok((text, keyboard)) => Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)]),
                Err(_) => Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            }
        }
        ["mt", "pf", profile_id, page @ ..] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let requested = page.first().and_then(|value| value.parse().ok()).unwrap_or(0);
            let (text, keyboard) = super::matches::list_for_profile(pool, profile_id, loc, requested).await?;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["mt", action @ ("t" | "r" | "o"), token] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let _ = action;
            let message_id = cb.message.as_ref().map(|m| m.message_id);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::action(pool, token, chat_id, message_id, loc).await);
            Ok(out)
        }
        ["mt", "h", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::start_hold(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["mt", "hr", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let message_id = cb.message.as_ref().map(|m| m.message_id);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::release_hold(pool, id, chat_id, message_id, loc).await);
            Ok(out)
        }
        ["mt", action @ ("hd" | "hu"), id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let message_id = cb.message.as_ref().map(|m| m.message_id);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::set_hidden(pool, id, *action == "hd", chat_id, message_id, loc).await);
            Ok(out)
        }
        ["mt", "n", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::start_note(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["mt", "rs", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let message_id = cb.message.as_ref().map(|m| m.message_id);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::rescore(pool, id, chat_id, message_id, loc).await);
            Ok(out)
        }
        ["mt", "u", event_id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(event_id) = event_id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let message_id = cb.message.as_ref().map(|m| m.message_id);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::undo(pool, event_id, chat_id, message_id, loc).await);
            Ok(out)
        }
        ["mt", "ip", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::intro_preview(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["mt", "ap", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::ai_preview(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["mt", "aa", id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            if let Some(jobs) = &ctx.jobs {
                let spec = crate::staff::jobs::JobSpec {
                    kind: crate::staff::jobs::JobKind::AiAnalysis,
                    chat_id,
                    locale: loc,
                    payload: serde_json::json!({ "match_id": id }),
                    dedupe_key: format!("ai_analysis:{id}:{chat_id}"),
                    initial_text: render::job_stage(loc, 1, 2, render::StageName::GatheringFacts),
                };
                let mut out = vec![toast(&cb.id, None)];
                match jobs.enqueue(spec).await {
                    Ok(reply) => out.push(reply),
                    Err(e) => {
                        log::warn!("could not enqueue AI analysis: {e}");
                        out.push(Reply::text(chat_id, render::failure(loc, render::Failure::Internal)));
                    }
                }
                return Ok(out);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::matches::ai_analysis(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["fm", "start", profile_id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::find_matches::start(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["fm", "rs", token, rule_set_id] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Some(profile_id) = super::find_matches::profile_of(pool, token).await else {
                return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
            };
            if let Some(jobs) = &ctx.jobs {
                let spec = crate::staff::jobs::JobSpec {
                    kind: crate::staff::jobs::JobKind::FindMatches,
                    chat_id,
                    locale: loc,
                    payload: serde_json::json!({ "profile_id": profile_id, "rule_set_id": rule_set_id }),
                    dedupe_key: format!("find_matches:{profile_id}:{rule_set_id}:{chat_id}"),
                    initial_text: render::job_stage(loc, 1, 2, render::StageName::Scoring),
                };
                let mut out = vec![toast(&cb.id, None)];
                match jobs.enqueue(spec).await {
                    Ok(reply) => out.push(reply),
                    Err(e) => {
                        log::warn!("could not enqueue find matches: {e}");
                        out.push(Reply::text(chat_id, render::failure(loc, render::Failure::Internal)));
                    }
                }
                return Ok(out);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::find_matches::run(pool, &profile_id, rule_set_id, chat_id, loc).await);
            Ok(out)
        }
        ["fm", "p", token, page] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let page = page.parse::<usize>().unwrap_or(0);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::find_matches::page_view(pool, token, page, chat_id, loc).await);
            Ok(out)
        }
        ["fm", "s", token, index] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let index = index.parse::<usize>().unwrap_or(usize::MAX);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::find_matches::score(pool, token, index, chat_id, loc).await);
            Ok(out)
        }
        ["fm", "c", token, index] => {
            if !can(role, Area::Matches) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let index = index.parse::<usize>().unwrap_or(usize::MAX);
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::find_matches::create(pool, token, index, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "home"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::inbox::screen(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "id"] => {
            if !can(role, Area::Inbox) || !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let reviews = crate::telegram::registration::identity_reviews(pool).await?;
            let mut keyboard = Vec::new();
            for review in reviews {
                keyboard.push(vec![button(format!("{} {}", loc.pick("Review account", "بررسی حساب"), review.chat_id), format!("ib:id:{}", review.chat_id))]);
            }
            keyboard.push(vec![button(loc.pick("Back", "بازگشت"), "ib:home")]);
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, loc.pick("Identity reviews", "بررسی هویت"), keyboard)])
        }
        ["ib", "id", account] => {
            if !can(role, Area::Inbox) || !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let account = account.parse::<i64>().map_err(|error| error.to_string())?;
            let review = crate::telegram::registration::identity_reviews(pool).await?.into_iter()
                .find(|review| review.chat_id == account).ok_or("Identity review unavailable")?.localized(loc);
            let mut keyboard = Vec::new();
            for profile in review.profile_ids {
                keyboard.push(vec![button(format!("{} {}", loc.pick("Link to", "اتصال به"), profile.chars().take(8).collect::<String>()),
                    format!("ib:ir:{account}:l:{profile}"))]);
            }
            keyboard.push(vec![button(loc.pick("Different person — register", "فرد دیگری است — ثبت‌نام"), format!("ib:ir:{account}:n"))]);
            keyboard.push(vec![button(loc.pick("Ask for a matchmaker code", "درخواست کد مشاور"), format!("ib:ir:{account}:c"))]);
            keyboard.push(vec![button(loc.pick("Back", "بازگشت"), "ib:id")]);
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, format!("{}: {}\n{}: {}",
loc.pick("Reason", "دلیل"), render::esc(&review.reason), loc.pick("Match type", "نوع تطابق"), render::esc(&review.match_type)), keyboard)])
        }
        ["ib", "ir", account, action, profile @ ..] => {
            if !can(role, Area::Inbox) || !can(role, Area::Profiles) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(account) = account.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let action = match (*action, profile) {
                ("l", [_]) => "link",
                ("n", []) => "new",
                ("c", []) => "code",
                _ => return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            };
            crate::telegram::registration::resolve_identity_review(pool, account, action, profile.first().copied(), Some(chat_id)).await?;
            Ok(vec![toast(&cb.id, Some(loc.pick("Review resolved", "بررسی انجام شد").to_owned()))])
        }
        ["ib", "fail"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let times: Vec<String> = crate::telegram::repo::delivery_failures(pool).await.map_err(err)?
                .into_iter().map(|(kind, profile, at, error)| format!("{} · {} · {} · {}",
                    render::esc(&kind), render::esc(&profile.as_deref().unwrap_or("—").chars().take(8).collect::<String>()),
                    render::esc(&at), crate::telegram::repo::delivery_error_category(error.as_deref()))).collect();
            let title = loc.pick("Delivery failures", "خطاهای ارسال");
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, format!("{title}\n{}", times.join("\n")),
                vec![vec![button(loc.pick("Back", "بازگشت"), "ib:home")]])])
        }
        ["ib", "m"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::inbox::messages_list(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "r"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::inbox::requests_list(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "i"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::inbox::invite_list(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "d"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::oversight::duplicates(pool, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "t", profile_id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::thread(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "rep", profile_id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::start_reply(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "ri", profile_id, page @ ..] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            let requested = page.first().and_then(|value| value.parse().ok()).unwrap_or(0);
            out.extend(super::inbox::request_info_picker(pool, profile_id, chat_id, loc, requested).await);
            Ok(out)
        }
        ["ib", "rif", token] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::start_request_info(pool, token, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "res", profile_id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::resolve_thread(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "dr", id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::resolve_request(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "drd", id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let (text, keyboard) = super::inbox::delete_data_confirm(id, loc);
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ib", "drok", id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::delete_data(pool, ctx, id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "ci", id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::create_invite(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["ib", "pc"] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::inbox::paid_chats(pool, loc).await?;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["pc", action, id] => {
            let actor = match role {
                Role::Owner => matchmaking_core::autonomy::Actor::Operator,
                Role::Matchmaker => matchmaking_core::autonomy::Actor::Matchmaker,
            };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(crate::telegram::match_chat::staff_action(pool, chat_id, actor, id, action).await?);
            Ok(out)
        }
        ["ib", "o", id] => {
            if !can(role, Area::Inbox) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::inbox::open_event(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["ag", "runs", page] | ["ag", "sched", page] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let page = page.parse::<usize>().unwrap_or(0);
            let (text, keyboard) = if parts[1] == "runs" {
                super::agent::runs(pool, page, loc).await
            } else {
                super::agent::scheduled(pool, page, loc).await
            };
            let reply = match cb.message.as_ref().map(|m| m.message_id) {
                Some(id) => Reply::Edit { chat_id, message_id: id, text, keyboard: Some(keyboard) },
                None => Reply::with_keyboard(chat_id, text, keyboard),
            };
            Ok(vec![toast(&cb.id, None), reply])
        }
        ["ag", "run", id] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let text = super::agent::run_detail(pool, id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::text(chat_id, text)])
        }
        ["ag", "props"] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let (text, keyboard) = super::agent::proposals(pool, chat_id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ag", action @ ("pa" | "pr"), token] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::agent::decide(pool, token, *action == "pa", chat_id, loc).await);
            Ok(out)
        }
        ["ag", "veto", id] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::agent::veto_step(pool, id, chat_id, loc).await);
            Ok(out)
        }
        ["ag", "runnow", profile_id] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            if let Some(jobs) = &ctx.jobs {
                let spec = crate::staff::jobs::JobSpec {
                    kind: crate::staff::jobs::JobKind::AgentRun,
                    chat_id,
                    locale: loc,
                    payload: serde_json::json!({ "profile_id": profile_id }),
                    dedupe_key: format!("agent_run:{profile_id}:{chat_id}"),
                    initial_text: render::job_stage(loc, 1, 1, render::StageName::RunningAgent),
                };
                let mut out = vec![toast(&cb.id, None)];
                match jobs.enqueue(spec).await {
                    Ok(reply) => out.push(reply),
                    Err(e) => {
                        log::warn!("could not enqueue an agent run: {e}");
                        out.push(Reply::text(chat_id, render::failure(loc, render::Failure::Internal)));
                    }
                }
                return Ok(out);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::agent::run_now(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["ag", "undoall", profile_id] => {
            if !can(role, Area::Agent) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::agent::undo_all_intake(pool, profile_id, chat_id, loc).await);
            Ok(out)
        }
        ["ag", action @ ("pause" | "resume" | "lvl" | "bud")] => {
            if !can(role, Area::Settings) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            match *action {
                "pause" => out.extend(super::agent::pause(pool, chat_id, loc).await),
                "resume" => out.extend(super::agent::resume(pool, chat_id, loc).await),
                "lvl" => out.push(Reply::with_keyboard(chat_id, loc.pick("Choose a level.", "یک سطح انتخاب کنید.").to_string(), super::agent::level_picker(loc))),
                _ => {
                    let config = super::settings::current_config(staff);
                    let (text, keyboard) = super::agent::budgets(&config, loc);
                    out.push(Reply::with_keyboard(chat_id, text, keyboard));
                }
            }
            Ok(out)
        }
        ["ag", "setlvl", level] => {
            if !can(role, Area::Settings) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let value = serde_json::Value::String(level.to_string());
            let mut out = vec![toast(&cb.id, None)];
            match super::settings::save_override(pool, staff, chat_id, "autonomy.level", value).await {
                Ok(_) => out.push(Reply::text(chat_id, loc.pick("Level saved.", "سطح ذخیره شد.").to_string())),
                Err(error) => out.push(Reply::text(chat_id, render::failed(loc, &error))),
            }
            Ok(out)
        }
        ["ag", "bud", key] => {
            if !can(role, Area::Settings) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            state::set_state(pool, chat_id, Some(&serde_json::json!({"flow": "budget_edit", "key": key}))).await.map_err(err)?;
            let text = match loc {
                Locale::En => format!("Send the new value for {key}."),
                Locale::Fa => format!("مقدار تازه برای {key} را بفرستید."),
            };
            Ok(vec![toast(&cb.id, None), render::flow_prompt(chat_id, loc, text)])
        }
        ["st", ..] => {
            if !can(role, Area::Settings) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            match super::settings::handle_callback(pool, staff, chat_id, loc, parts).await {
                Some(replies) => out.extend(replies),
                None => out.push(render::stale_reply(chat_id, loc)),
            }
            Ok(out)
        }
        ["cf", action] => {
            if !can(role, Area::Settings) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::settings::set_consent(pool, chat_id, *action == "ok", loc).await);
            Ok(out)
        }
        ["ex", "warn"] => {
            let (text, keyboard) = super::export::warning(loc);
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ex", "cancel"] => Ok(vec![
            toast(&cb.id, None),
            Reply::with_keyboard(chat_id, render::home_title(loc), menu::home_keyboard(loc, role)),
        ]),
        ["ex", "pick", which] | ["ex", "ok", which] => {
            let (text, keyboard) = super::export::confirm(loc, which);
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["ex", "send", which] => {
            if let Some(jobs) = &ctx.jobs {
                let spec = crate::staff::jobs::JobSpec {
                    kind: crate::staff::jobs::JobKind::Export,
                    chat_id,
                    locale: loc,
                    payload: serde_json::json!({ "which": which }),
                    dedupe_key: format!("export:{which}:{chat_id}"),
                    initial_text: render::job_stage(loc, 1, 1, render::StageName::BuildingFile),
                };
                let mut out = vec![toast(&cb.id, None)];
                match jobs.enqueue(spec).await {
                    Ok(reply) => out.push(reply),
                    Err(e) => {
                        log::warn!("could not enqueue an export: {e}");
                        out.push(Reply::text(chat_id, render::failure(loc, render::Failure::Internal)));
                    }
                }
                return Ok(out);
            }
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::export::send(pool, chat_id, which, loc).await);
            Ok(out)
        }
        ["jb", "s", id] => {
            let id = id.parse::<i64>().map_err(err)?;
            if let Some(jobs) = &ctx.jobs {
                if let Some(reply) = jobs.check_status(chat_id, id).await? {
                    return Ok(vec![toast(&cb.id, None), reply]);
                }
            }
            Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)])
        }
        ["jb", "c", id] => {
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let Some(jobs) = &ctx.jobs else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            match jobs.cancel(chat_id, id).await {
                Ok(()) => Ok(vec![toast(&cb.id, Some(render::job_cancelled(loc)))]),
                Err(_) => Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            }
        }
        ["jb", "r", id] => {
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let Some(jobs) = &ctx.jobs else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            match jobs.retry(chat_id, id).await {
                Ok(Some(reply)) => out.push(reply),
                Ok(None) | Err(_) => out.push(render::stale_reply(chat_id, loc)),
            }
            Ok(out)
        }
        ["qn", "a", token] => {
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::questionnaires::assign(pool, token, chat_id, loc).await);
            Ok(out)
        }
        ["qn", "as", profile_id] => {
            let (text, keyboard) = super::questionnaires::assign_list(pool, profile_id, chat_id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["qn", "r", profile_id] => {
            let (text, keyboard) = super::questionnaires::responses(pool, profile_id, chat_id, loc).await;
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["qn", action @ ("as" | "r"), profile_id, page] => {
            let Ok(page) = page.parse::<usize>() else {
                return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]);
            };
            let (text, keyboard) = if *action == "as" {
                super::questionnaires::assign_page(pool, profile_id, chat_id, loc, page).await
            } else {
                super::questionnaires::responses_page(pool, profile_id, chat_id, loc, page).await
            };
            Ok(vec![toast(&cb.id, None), Reply::with_keyboard(chat_id, text, keyboard)])
        }
        ["qn", "s", id] => {
            let Ok(id) = id.parse::<i64>() else { return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]) };
            let mut out = vec![toast(&cb.id, None)];
            out.extend(super::questionnaires::scores(pool, id, chat_id, loc).await);
            Ok(out)
        }
        _ => {
            let area = match parts {
                ["pr", "sugv", ..] | ["pr", "suge", ..] => Area::Intake,
                ["pr", ..] | ["pf", ..] => Area::Profiles,
                _ => return Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)]),
            };
            if !can(role, area) {
                return Ok(vec![toast(&cb.id, None), render::permission_reply(chat_id, loc)]);
            }
            if let Some(replies) = super::editor::callback(pool, ctx, chat_id, loc, parts).await {
                let mut out = vec![toast(&cb.id, None)];
                out.extend(replies);
                return Ok(out);
            }
            Ok(vec![toast(&cb.id, None), render::stale_reply(chat_id, loc)])
        }
    }
}

// ------------------------------------------------------------------ scoped command menus

/// Push each member's scoped command menu and clear the default scope. Called at startup and after a reload.
pub async fn push_scoped_commands(pool: &SqlitePool, staff: &StaffRuntime) {
    let api = staff.api();
    let _ = api.clear_default_commands().await;
    for member in staff.members() {
        let loc = state::locale(pool, member.chat_id).await.unwrap_or(Locale::Fa);
        let commands = crate::telegram::bottom_menu::commands(loc, menu::entries(member.role));
        // Cosmetic: a failure to set the menu must never stop the bot.
        let _ = api.set_chat_commands(member.chat_id, &commands).await;
    }
}

/// The phase-1 callback tokens. A unit test checks each is within Telegram's limit.
pub fn phase_one_tokens() -> Vec<String> {
    let mut tokens = vec![
        token("home:back"),
        token("home:open:profiles"),
        token("home:open:intake"),
        token("home:open:matches"),
        token("home:open:inbox"),
        token("home:open:agent"),
        token("home:open:settings"),
        token("home:open:ops"),
        token("lang:set:fa"),
        token("lang:set:en"),
        token("flow:cancel"),
        token("it:add:t0123456789ab"),
        token("ops:veto:1000"),
    ];
    for action in ["status", "pause", "resume", "spend", "digest", "reload", "doctor"] {
        tokens.push(token(format!("ops:{action}")));
    }
    // Phase 5: agent, settings, advanced config, export and questionnaire callbacks.
    for data in [
        "ag:runs:0",
        "ag:sched:0",
        "ag:run:1234",
        "ag:props",
        "ag:pa:abcdef123456",
        "ag:pr:abcdef123456",
        "ag:veto:1234",
        "ag:runnow:0123456789abcdef",
        "ag:undoall:0123456789abcdef",
        "ag:pause",
        "ag:resume",
        "ag:lvl",
        "ag:bud",
        "ag:setlvl:l4",
        "ag:bud:model_calls_per_day",
        "st:home",
        "st:ai",
        "st:ai:prov",
        "st:ai:setp:openai",
        "st:ai:model",
        "st:ai:setm:0",
        "st:ai:typem",
        "st:ai:url",
        "st:ai:key",
        "st:ai:keyclear",
        "st:ai:keyclearok",
        "st:ai:test",
        "st:consent",
        "st:consent:ok",
        "st:consent:no",
        "st:presets",
        "st:preset:new",
        "st:preset:del:0123456789abcdef",
        "st:pf:done",
        "st:pf:0",
        "st:sharing",
        "st:share:name",
        "st:share:0",
        "st:reg",
        "st:reg:open",
        "st:reg:close",
        "st:reg:cap",
        "st:block",
        "st:block:add",
        "st:block:un:123456789",
        "st:intake",
        "st:intake:toggle",
        "st:intake:reset",
        "st:intake:concurrency",
        "st:adv",
        "st:adv:rs",
        "st:adv:rs:1",
        "st:adv:rsd:0123456789abcdef",
        "st:adv:rsa:0123456789abcdef:1",
        "st:adv:sc",
        "st:adv:scd:0123456789abcdef",
        "st:adv:sca:0123456789abcdef:0",
        "st:adv:q",
        "st:adv:qd:0123456789abcdef",
        "st:adv:qa:0123456789abcdef:1",
        "st:adv:f",
        "st:adv:fd",
        "st:adv:up",
        "st:adv:up:rs",
        "st:adv:upok:0123456789abcdef",
        "cf:ok",
        "cf:no",
        "ex:warn",
        "ex:ok:outcomes",
        "ex:ok:exposure",
        "ex:ok:readiness",
        "qn:a:0123456789abcdef",
        "qn:as:0123456789abcdef",
        "qn:r:0123456789abcdef",
        "qn:s:1234",
        "ib:dr:1234",
        "ib:drd:1234",
        "ib:drok:1234",
        "pr:inv:0123456789abcdef0123456789abcdef0123",
    ] {
        tokens.push(token(data));
    }
    tokens
}
