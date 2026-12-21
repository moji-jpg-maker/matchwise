//! The staff Inbox: unread messages, data requests, invite-needed items and duplicates, plus the push fan-out.
//!
//! Message threads, previews and analyses are sensitive, so they are sent as ten-minute ephemeral messages. Push
//! notices carry only a kind label, a short profile reference and an Open button; message text never leaves the
//! thread.

use chrono::{DateTime, Datelike, FixedOffset, Timelike, Utc};
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{Locale, Value};
use sqlx::SqlitePool;

use super::render::{esc, failed, stale_button};
use super::StaffRuntime;
use crate::mm::inbox as inbox_events;
use crate::mm::invite;
use crate::mm::repository::MmRepository;
use crate::telegram::repo::{self as tg_repo, MessageRow};
use crate::telegram::types::{button, Keyboard, Reply};

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn back(loc: Locale) -> Vec<crate::telegram::types::InlineButton> {
    vec![button(super::render::back_label(loc), "home:back")]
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

fn kind_label(loc: Locale, kind: &str) -> String {
    match kind {
        "message" => loc.pick("New message", "پیام جدید").to_string(),
        "data_request" => loc.pick("Data request", "درخواست داده").to_string(),
        "invite_needed" => loc.pick("Invite needed", "نیازمند دعوت‌نامه").to_string(),
        "duplicate" => loc.pick("Possible duplicate", "احتمال تکرار").to_string(),
        "mutual_interest" => loc.pick("Mutual interest", "علاقه متقابل").to_string(),
        "awaiting_payment" => loc.pick("Awaiting payment", "در انتظار پرداخت").to_string(),
        "contact_link_only" => loc.pick("Telegram username missing; shared profile link only", "نام کاربری تلگرام موجود نبود؛ فقط پیوند پروفایل ارسال شد").to_string(),
        _ => kind.to_string(),
    }
}

// ------------------------------------------------------------------ screen

pub async fn screen(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let unread: i64 = tg_repo::unread_counts(pool).await.map(|counts| counts.values().sum()).unwrap_or(0);
    let requests = tg_repo::open_requests(pool).await.map(|rows| rows.len()).unwrap_or(0);
    let invites = invite::open_count(pool).await.unwrap_or(0);
    let duplicates = crate::intake::repo::open_flags(pool).await.map(|rows| rows.len()).unwrap_or(0);
    let text = match loc {
        Locale::En => format!(
            "<b>Inbox</b>\nUnread messages: {unread}\nData requests: {requests}\nInvite needed: {invites}\nDuplicates: {duplicates}"
        ),
        Locale::Fa => format!(
            "<b>صندوق پیام</b>\nپیام‌های خوانده‌نشده: {unread}\nدرخواست‌های داده: {requests}\nنیازمند دعوت‌نامه: {invites}\nتکراری‌ها: {duplicates}"
        ),
    };
    let keyboard = vec![
        vec![
            button(format!("{} ({unread})", loc.pick("Messages", "پیام‌ها")), "ib:m"),
            button(format!("{} ({requests})", loc.pick("Data requests", "درخواست‌های داده")), "ib:r"),
        ],
        vec![
            button(format!("{} ({invites})", loc.pick("Invite needed", "نیازمند دعوت‌نامه")), "ib:i"),
            button(format!("{} ({duplicates})", loc.pick("Duplicates", "تکراری‌ها")), "ib:d"),
        ],
        vec![button(loc.pick("Identity reviews", "بررسی هویت"), "ib:id"), button(loc.pick("Delivery failures", "خطاهای ارسال"), "ib:fail")],
        back(loc),
    ];
    (text, keyboard)
}

pub async fn paid_chats(pool: &SqlitePool, loc: Locale) -> Result<(String, Keyboard), String> {
    let events: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT e.id,e.kind,e.profile_id FROM mm_staff_inbox_events e
         JOIN mm_match_chats c ON c.match_id=e.ref_id
         WHERE (e.kind='awaiting_payment' AND c.status='awaiting_payment')
            OR (e.kind='mutual_interest' AND c.status='open')
            OR (e.kind='contact_link_only' AND c.status='shared')
         GROUP BY e.ref_id,e.kind HAVING e.id=max(e.id) ORDER BY e.id DESC LIMIT 30")
        .fetch_all(pool).await.map_err(|error| error.to_string())?;
    let mut keyboard: Keyboard = events.iter().map(|(id, kind, profile)| {
        vec![button(format!("{}: {}", kind_label(loc, kind), short(profile)), format!("ib:o:{id}"))]
    }).collect();
    keyboard.push(back(loc));
    Ok((loc.pick("Paid introductions", "معرفی‌های دارای پرداخت").into(), keyboard))
}

pub async fn messages_list(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let counts = tg_repo::unread_counts(pool).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => "<b>Unread messages</b>\n".to_string(),
        Locale::Fa => "<b>پیام‌های خوانده‌نشده</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    if counts.is_empty() {
        text.push_str(loc.pick("No unread messages.", "پیام خوانده‌نشده‌ای نیست."));
    }
    for (profile_id, count) in &counts {
        let name = name_of(pool, profile_id).await;
        text.push_str(&format!("• {} ({})\n", esc(&name), count));
        keyboard.push(vec![button(
            format!("{} ({count})", esc(&name)),
            format!("ib:t:{profile_id}"),
        )]);
    }
    keyboard.push(vec![button(loc.pick("Back to inbox", "بازگشت به صندوق"), "ib:home")]);
    (text, keyboard)
}

pub async fn requests_list(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let rows = tg_repo::open_requests(pool).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => "<b>Data requests</b>\n".to_string(),
        Locale::Fa => "<b>درخواست‌های داده</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    if rows.is_empty() {
        text.push_str(loc.pick("No open requests.", "درخواست بازی نیست."));
    }
    for (id, profile_id, kind, _created_at) in &rows {
        let name = name_of(pool, profile_id).await;
        text.push_str(&format!("• {} — {}\n", esc(&name), esc(kind)));
        keyboard.push(vec![if kind == "deletion" {
            button(loc.pick("Delete data", "حذف داده‌ها"), format!("ib:drd:{id}"))
        } else {
            button(loc.pick("Resolve", "حل شد"), format!("ib:dr:{id}"))
        }]);
    }
    keyboard.push(vec![button(loc.pick("Back to inbox", "بازگشت به صندوق"), "ib:home")]);
    (text, keyboard)
}

pub async fn invite_list(pool: &SqlitePool, loc: Locale) -> (String, Keyboard) {
    let items = invite::open_items(pool).await.unwrap_or_default();
    let mut text = match loc {
        Locale::En => "<b>Invite needed</b>\n".to_string(),
        Locale::Fa => "<b>نیازمند دعوت‌نامه</b>\n".to_string(),
    };
    let mut keyboard: Keyboard = Vec::new();
    if items.is_empty() {
        text.push_str(loc.pick("Nothing is waiting for an invite.", "چیزی در انتظار دعوت‌نامه نیست."));
    }
    for item in &items {
        let name = name_of(pool, &item.profile_id).await;
        let other = name_of(pool, &item.other_profile_id).await;
        text.push_str(&format!("• {} ↔ {}\n", esc(&name), esc(&other)));
        keyboard.push(vec![button(
            loc.pick("Create invite", "ایجاد دعوت‌نامه"),
            format!("ib:ci:{}", item.id),
        )]);
    }
    keyboard.push(vec![button(loc.pick("Back to inbox", "بازگشت به صندوق"), "ib:home")]);
    (text, keyboard)
}

// ------------------------------------------------------------------ thread

fn thread_line(loc: Locale, row: &MessageRow) -> String {
    let arrow = if row.direction == "in" { "←" } else { "→" };
    let _ = loc;
    format!("{arrow} {}\n", esc(&row.text))
}

pub async fn thread(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let mut rows = tg_repo::messages(pool, profile_id, 10).await.unwrap_or_default();
    rows.reverse();
    let name = name_of(pool, profile_id).await;
    let mut text = match loc {
        Locale::En => format!("<b>Messages with {}</b>\n", esc(&name)),
        Locale::Fa => format!("<b>پیام‌ها با {}</b>\n", esc(&name)),
    };
    if rows.is_empty() {
        text.push_str(loc.pick("No messages yet.", "هنوز پیامی نیست."));
    }
    for row in &rows {
        text.push_str(&thread_line(loc, row));
    }
    let _ = tg_repo::mark_read(pool, profile_id).await;
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_view_messages", "profile", profile_id, None, chat_id).await;
    let actions = vec![
        vec![
            button(loc.pick("Reply", "پاسخ"), format!("ib:rep:{profile_id}")),
            button(loc.pick("Request info", "درخواست اطلاعات"), format!("ib:ri:{profile_id}")),
        ],
        vec![button(loc.pick("Resolve", "حل شد"), format!("ib:res:{profile_id}"))],
        vec![button(loc.pick("Back to inbox", "بازگشت به صندوق"), "ib:home")],
    ];
    vec![
        Reply::Ephemeral { chat_id, text, delete_after_secs: 600 },
        Reply::with_keyboard(chat_id, loc.pick("What would you like to do?", "چه کاری می‌خواهید انجام دهید؟").to_string(), actions),
    ]
}

pub async fn resolve_thread(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let _ = tg_repo::mark_read(pool, profile_id).await;
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_inbox_resolved", "profile", profile_id, None, chat_id).await;
    let (text, keyboard) = screen(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

// ------------------------------------------------------------------ reply / request info

pub async fn start_reply(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let state = serde_json::json!({"flow":"inbox_reply","profile_id":profile_id});
    let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
    let name = esc(&name_of(pool, profile_id).await);
    let text = match loc {
        Locale::En => format!("Reply to «{name}»: send your message"),
        Locale::Fa => format!("پاسخ به «{name}»: پیام خود را بفرستید"),
    };
    vec![super::render::flow_prompt(chat_id, loc, text)]
}

async fn requestable_fields(pool: &SqlitePool, profile_id: &str) -> Vec<(String, String)> {
    let Ok(Some(stored)) = MmRepository::get_profile(pool, profile_id).await else { return Vec::new() };
    let Ok(registry) = MmRepository::registry(pool).await else { return Vec::new() };
    registry
        .defs()
        .filter(|definition| {
            !stored.profile.fields.contains_key(&definition.key)
                && !definition.sensitive
                && !matchmaking_core::ai::never_for_ai(&definition.key)
                && !matchmaking_core::NEVER_SHARED.contains(&definition.key.as_str())
                && !matches!(definition.kind, matchmaking_core::FieldKind::Records(_))
        })
        .map(|definition| (definition.key.clone(), definition.label.clone()))
        .collect()
}

pub async fn request_info_picker(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale, requested: usize) -> Vec<Reply> {
    let fields = requestable_fields(pool, profile_id).await;
    if fields.is_empty() {
        return vec![Reply::text(chat_id, loc.pick("There is no missing field to ask about.", "فیلد ناقصی برای پرسیدن نیست.").to_string())];
    }
    let mut keyboard: Keyboard = Vec::new();
    let page = crate::telegram::home::Page::new(requested, fields.len());
    for (field, label) in fields.into_iter().skip(page.range().start).take(page.range().len()) {
        let target = format!("{profile_id}|{field}");
        let token = match make_info_token(pool, &target, chat_id).await {
            Ok(token) => token,
            Err(error) => return vec![Reply::text(chat_id, failed(loc, &error))],
        };
        keyboard.push(vec![button(label, format!("ib:rif:{token}"))]);
    }
    keyboard.extend(page.controls_with(loc, |page| format!("ib:ri:{profile_id}:{page}")));
    keyboard.push(vec![button(loc.pick("Back to inbox", "بازگشت به صندوق"), "ib:home")]);
    vec![Reply::with_keyboard(chat_id, loc.pick("Which field should be requested?", "کدام فیلد درخواست شود؟").to_string(), keyboard)]
}

async fn make_info_token(pool: &SqlitePool, target: &str, chat_id: i64) -> Result<String, String> {
    let token = format!("i{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES (?, 'ibinfo', ?, ?, ?)")
        .bind(&token)
        .bind(target)
        .bind(chat_id)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token)
}

pub async fn start_request_info(pool: &SqlitePool, token: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let target: Option<String> = sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token = ? AND kind = 'ibinfo'")
        .bind(token)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let Some(target) = target else { return vec![Reply::text(chat_id, stale_button(loc))] };
    let Some((profile_id, field)) = target.split_once('|') else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    let state = serde_json::json!({"flow":"inbox_request_info","profile_id":profile_id,"field":field});
    let _ = super::state::set_state(pool, chat_id, Some(&state)).await;
    let name = esc(&name_of(pool, profile_id).await);
    let text = match loc {
        Locale::En => format!("Ask «{name}» for information: send your question"),
        Locale::Fa => format!("درخواست اطلاعات از «{name}»: پرسش خود را بفرستید"),
    };
    vec![super::render::flow_prompt(chat_id, loc, text)]
}

pub async fn handle_text(pool: &SqlitePool, chat_id: i64, loc: Locale, st: &serde_json::Value, text: &str) -> Vec<Reply> {
    let flow = st.get("flow").and_then(|v| v.as_str()).unwrap_or_default();
    let profile_id = st.get("profile_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    match flow {
        "inbox_reply" => match crate::telegram::agent_message::queue_staff_message(pool, &profile_id, text).await {
            Ok(()) => {
                MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_inbox_reply", "profile", &profile_id, None, chat_id).await;
                let _ = super::state::clear_state(pool, chat_id).await;
                let name = esc(&name_of(pool, &profile_id).await);
                let text = match loc {
                    Locale::En => format!("Sent to «{name}» ✓"),
                    Locale::Fa => format!("برای «{name}» فرستاده شد ✓"),
                };
                let keyboard = vec![vec![button(loc.pick("Back to thread", "بازگشت به گفتگو"), format!("ib:t:{profile_id}"))]];
                vec![Reply::with_keyboard(chat_id, text, keyboard)]
            }
            Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
        },
        "inbox_request_info" => {
            let field = st.get("field").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            match crate::telegram::agent_message::queue_staff_info(pool, &profile_id, &field, text).await {
                Ok(()) => {
                    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_request_info", "profile", &profile_id, Some(&field), chat_id).await;
                    let _ = super::state::clear_state(pool, chat_id).await;
                    vec![Reply::text(chat_id, loc.pick("Request sent.", "درخواست فرستاده شد.").to_string())]
                }
                Err(error) => vec![Reply::text(chat_id, failed(loc, &error))],
            }
        }
        _ => vec![Reply::text(chat_id, stale_button(loc))],
    }
}

// ------------------------------------------------------------------ data requests / invites

pub async fn resolve_request(pool: &SqlitePool, id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let _ = tg_repo::resolve_request(pool, id).await;
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_data_request_resolved", "request", &id.to_string(), None, chat_id).await;
    let (text, keyboard) = requests_list(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

/// The confirm step for a delete-my-data request: erasing is irreversible, so it asks once.
pub fn delete_data_confirm(id: i64, loc: Locale) -> (String, Keyboard) {
    let text = match loc {
        Locale::En => "Delete this person's data? This removes the profile, photos, messages and every related record. It cannot be undone.".to_string(),
        Locale::Fa => "داده‌های این فرد حذف شود؟ این کار پروفایل، عکس‌ها، پیام‌ها و همهٔ رکوردهای مرتبط را پاک می‌کند و برگشت‌پذیر نیست.".to_string(),
    };
    let keyboard = vec![
        vec![crate::telegram::types::danger(loc.pick("Delete data", "حذف داده‌ها"), format!("ib:drok:{id}"))],
        vec![button(loc.pick("Cancel", "لغو"), "ib:r")],
    ];
    (text, keyboard)
}

/// Erase the profile behind a delete-my-data request, then mark the request done. The audit records the request id
/// only; the profile is already gone, so no value can be written.
pub async fn delete_data(pool: &SqlitePool, ctx: &crate::telegram::worker::Ctx, id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let row: Option<(String, String, String)> = sqlx::query_as("SELECT profile_id, kind, status FROM mm_data_requests WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let Some((profile_id, kind, status)) = row else { return vec![Reply::text(chat_id, stale_button(loc))] };
    if kind != "deletion" || status != "open" {
        return vec![Reply::text(chat_id, stale_button(loc))];
    }
    if let Err(error) = crate::mm::erase::erase_profile(pool, &ctx.store, &profile_id).await {
        return vec![Reply::text(chat_id, failed(loc, &error))];
    }
    let _ = tg_repo::resolve_request(pool, id).await;
    MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_data_erased", "request", &id.to_string(), None, chat_id).await;
    let (text, keyboard) = requests_list(pool, loc).await;
    vec![Reply::with_keyboard(chat_id, text, keyboard)]
}

pub async fn create_invite(pool: &SqlitePool, item_id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let row: Option<String> = sqlx::query_scalar("SELECT profile_id FROM mm_invite_needed WHERE id = ? AND resolved_at IS NULL")
        .bind(item_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let Some(profile_id) = row else { return vec![Reply::text(chat_id, stale_button(loc))] };
    invite_message(pool, &profile_id, chat_id, loc).await
}

/// Create an invite for one profile and show it once, in a message that is deleted after ten minutes. The link is
/// built from the bot username so it opens the candidate bot directly; without a username the code and `/start`
/// are shown instead.
pub(crate) async fn invite_message(pool: &SqlitePool, profile_id: &str, chat_id: i64, loc: Locale) -> Vec<Reply> {
    match tg_repo::create_invite(pool, profile_id).await {
        Ok(invite) => {
            MmRepository::audit_as_staff(pool, Actor::Matchmaker, "staff_invite_created", "profile", profile_id, None, chat_id).await;
            let bot = tg_repo::get_meta(pool, "telegram_bot_username").await.ok().flatten();
            let link = bot.map(|b| format!("https://t.me/{b}?start={}", invite.code));
            let text = invite_text(loc, link.as_deref(), &invite.code, &invite.expires_at);
            vec![Reply::Ephemeral { chat_id, text, delete_after_secs: 600 }]
        }
        Err(error) => vec![Reply::text(chat_id, failed(loc, &error.to_string()))],
    }
}

const JALALI_MONTHS: [&str; 12] = [
    "فروردین", "اردیبهشت", "خرداد", "تیر", "مرداد", "شهریور", "مهر", "آبان", "آذر", "دی", "بهمن", "اسفند",
];

/// Iran is a fixed +03:30 since daylight saving was dropped in 2022.
const IRAN_OFFSET_SECS: i32 = 3 * 3600 + 30 * 60;

/// A readable expiry in Iran time: Jalali with Persian digits for Fa, Gregorian for En, plus the hours left.
pub(crate) fn format_expiry(loc: Locale, expires_at: &str) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(expires_at) else {
        return expires_at.to_string();
    };
    let Some(offset) = FixedOffset::east_opt(IRAN_OFFSET_SECS) else {
        return expires_at.to_string();
    };
    let iran = parsed.with_timezone(&offset);
    let remaining_hours = (parsed.with_timezone(&Utc) - Utc::now()).num_seconds().max(0) / 3600;
    match loc {
        Locale::En => {
            let date = iran.format("%d %b %Y, %H:%M").to_string();
            format!("{date} Iran time (in {remaining_hours} hours)")
        }
        Locale::Fa => {
            let Some((jy, jm, jd)) = matchmaking_core::jalaali::to_jalali(iran.year(), iran.month(), iran.day()) else {
                return expires_at.to_string();
            };
            let month = JALALI_MONTHS.get(jm as usize - 1).copied().unwrap_or("");
            let date = format!("{jd} {month} {jy}، ساعت {:02}:{:02}", iran.hour(), iran.minute());
            let date = matchmaking_core::localize_digits(loc, &date);
            let hours = matchmaking_core::localize_digits(loc, &remaining_hours.to_string());
            format!("{date} ({hours} ساعت دیگر)")
        }
    }
}

/// The invite message body. With a bot username it is a tappable link; without one it is the code plus the `/start`
/// command the person can send, and a note that the candidate bot has not been started.
fn invite_text(loc: Locale, link: Option<&str>, code: &str, expires_at: &str) -> String {
    let target = match link {
        Some(link) => format!("<a href=\"{}\">{}</a>", esc(link), esc(link)),
        None => format!("<code>/start {}</code>", esc(code)),
    };
    let expiry = format_expiry(loc, expires_at);
    let not_started = if link.is_none() {
        loc.pick(
            "\nThe candidate bot has not been started yet, so there is no link to open.",
            "\nربات داوطلب هنوز راه‌اندازی نشده، پس پیوندی برای باز کردن نیست.",
        )
    } else {
        ""
    };
    let delete_note = loc.pick(
        "This message is deleted after 10 minutes; send the link now.",
        "این پیام پس از ۱۰ دقیقه پاک می‌شود؛ پیوند را همین حالا برای فرد بفرستید.",
    );
    match loc {
        Locale::En => format!(
            "<b>Invite</b>\n{target}\nCode: <code>{}</code>\nExpires: {expiry}{not_started}\n{delete_note}",
            esc(code)
        ),
        Locale::Fa => format!(
            "<b>دعوت‌نامه</b>\n{target}\nکد: <code>{}</code>\nانقضا: {expiry}{not_started}\n{delete_note}",
            esc(code)
        ),
    }
}

// ------------------------------------------------------------------ push

/// Push every unpushed inbox event to every current member, once. The text is the kind label plus a short profile
/// reference; the only button opens the event. Message text never appears here.
pub async fn push_pending(pool: &SqlitePool, staff: &StaffRuntime) -> usize {
    let events = inbox_events::unpushed(pool).await.unwrap_or_default();
    let members = staff.members();
    for event in &events {
        for member in &members {
            let loc = super::state::locale(pool, member.chat_id).await.unwrap_or(Locale::Fa);
            let text = format!("{}: {}", kind_label(loc, &event.kind), short(&event.profile_id));
            let keyboard = vec![vec![button(loc.pick("Open", "باز کردن"), format!("ib:o:{}", event.id))]];
            let _ = tg_repo::enqueue_staff(pool, member.chat_id, "staff_inbox", &text, Some(&keyboard)).await;
        }
        let _ = inbox_events::mark_pushed(pool, event.id).await;
    }
    events.len()
}

/// The Open button on a pushed notice: route to the right inbox screen for the event.
pub async fn open_event(pool: &SqlitePool, event_id: i64, chat_id: i64, loc: Locale) -> Vec<Reply> {
    let Some(event) = inbox_events::get(pool, event_id).await.ok().flatten() else {
        return vec![Reply::text(chat_id, stale_button(loc))];
    };
    match event.kind.as_str() {
        "mutual_interest" | "awaiting_payment" | "contact_link_only" => {
            let Some(id) = event.ref_id else { return vec![Reply::text(chat_id, stale_button(loc))] };
            let Ok(mut conn) = pool.acquire().await else { return vec![Reply::text(chat_id, stale_button(loc))] };
            let Ok(hours) = crate::telegram::match_chat::hours(&mut conn).await else { return vec![Reply::text(chat_id, stale_button(loc))] };
            vec![Reply::with_keyboard(chat_id, kind_label(loc, &event.kind), crate::telegram::match_chat::staff_keyboard(&id, hours))]
        }
        "message" => thread(pool, &event.profile_id, chat_id, loc).await,
        "data_request" => {
            let (text, keyboard) = requests_list(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        "invite_needed" => {
            let (text, keyboard) = invite_list(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        "duplicate" => {
            let (text, keyboard) = super::oversight::duplicates(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
        _ => {
            let (text, keyboard) = screen(pool, loc).await;
            vec![Reply::with_keyboard(chat_id, text, keyboard)]
        }
    }
}
