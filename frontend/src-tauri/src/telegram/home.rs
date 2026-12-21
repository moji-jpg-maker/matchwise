//! The candidate home menu (M14 phase 6).
//!
//! `/menu` and `/start` (for a linked, consented chat with no registration in progress) open one message with an
//! inline keyboard. Each submenu edits that same message in place, so the conversation does not fill up with stale
//! menus. Every action reuses the command paths that already exist: `start_edit`, `show_matches`,
//! `show_questionnaires`, the language picker, `set:n:*` and `forget:*`.

use super::engine::{
    done, greeting_name, language_keyboard, load_profile, show_matches, show_questionnaires, start_edit, stale_reply,
};
use super::render;
use super::repo::{self, Link};
use super::types::{button, InlineButton, Keyboard, Reply};
use crate::mm::photo_repo::{PhotoRepo, PhotoStore};
use crate::mm::repository::MmRepository;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn back_row(loc: Locale) -> Vec<InlineButton> {
    vec![button(loc.pick("Back", "بازگشت"), "home:menu")]
}

fn home_keyboard(loc: Locale) -> Keyboard {
    vec![
        vec![button(loc.pick("My profile", "پروفایل من"), "home:profile")],
        vec![button(loc.pick("Questionnaires", "پرسشنامه‌ها"), "home:q")],
        vec![button(loc.pick("My matches", "معرفی‌های من"), "home:matches")],
        vec![button(loc.pick("Chats", "گفتگوها"), "home:chats")],
        vec![button(loc.pick("Activity", "فعالیت‌ها"), "home:inbox")],
        vec![button(loc.pick("Message my matchmaker", "پیام به مشاور"), "home:msg")],
        vec![button(loc.pick("Language", "زبان"), "home:lang")],
        vec![button(loc.pick("Notifications", "اعلان‌ها"), "home:notify")],
        vec![button(loc.pick("Delete my data", "حذف داده‌های من"), "home:delete")],
    ]
}

/// Open the home menu. `message_id` edits an existing menu in place; `None` sends a new one.
pub async fn open(pool: &SqlitePool, link: &Link, message_id: Option<i64>) -> R {
    let p = load_profile(pool, &link.profile_id).await?;
    let name = greeting_name(&p.profile, link.locale);
    Ok(vec![Reply::menu(link.chat_id, message_id, render::home_menu_text(link.locale, &name), home_keyboard(link.locale))])
}

/// Turn the replies of an existing command screen into one in-place menu, adding a Back button.
fn menu_from(replies: Vec<Reply>, link: &Link, message_id: Option<i64>) -> Reply {
    let mut text = String::new();
    let mut keyboard: Keyboard = vec![];
    for reply in replies {
        match reply {
            Reply::Send { text: t, keyboard: kb, .. } => {
                text = t;
                keyboard = kb.unwrap_or_default();
            }
            _ => {}
        }
    }
    keyboard.push(back_row(link.locale));
    Reply::menu(link.chat_id, message_id, text, keyboard)
}

async fn profile_screen(pool: &SqlitePool, link: &Link, message_id: Option<i64>) -> R {
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = load_profile(pool, &link.profile_id).await?;
    let context = super::engine::completion_ctx(pool, &link.profile_id).await?;
    let text = render::profile_summary(loc, &p.profile, &reg, &context);
    let keyboard = vec![
        vec![button(loc.pick("Edit", "ویرایش"), "home:edit")],
        vec![button(loc.pick("Photos", "عکس‌ها"), "home:photos")],
        back_row(loc),
    ];
    Ok(vec![Reply::menu(link.chat_id, message_id, text, keyboard)])
}

pub(super) async fn inbox(pool: &SqlitePool, link: &Link, message_id: Option<i64>) -> R {
    let locale = link.locale;
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM mm_activity WHERE audience = 'candidate' AND profile_id = ? AND status = 'open' ORDER BY id DESC LIMIT 10")
        .bind(&link.profile_id).fetch_all(pool).await.map_err(err)?;
    let mut lines = vec![locale.pick("Activity", "فعالیت‌ها").to_owned()];
    for kind in kinds {
        match kind.as_str() {
            "template_saved" => lines.push(locale.pick("Profile template saved.", "قالب پروفایل ذخیره شد.").into()),
            "delivery_failed" => lines.push(locale.pick("A notification could not be delivered.", "ارسال یک اعلان ناموفق بود.").into()),
            _ => {}
        }
    }
    let profile = load_profile(pool, &link.profile_id).await?;
    let registry = MmRepository::registry(pool).await.map_err(err)?;
    let context = super::engine::completion_ctx(pool, &link.profile_id).await?;
    let report = profile.profile.completion_report(&registry, &context);
    if !report.is_complete() {
        lines.push(render::completion_issue_list(&report, &registry, locale));
    }
    Ok(vec![Reply::menu(link.chat_id, message_id, lines.join("\n"), vec![back_row(locale)])])
}

/// The person's own photos, with one Remove button per photo. `send_media` is false after a removal, so the screen
/// is refreshed without re-sending every photo.
async fn photos_screen(pool: &SqlitePool, link: &Link, message_id: Option<i64>, send_media: bool) -> R {
    let loc = link.locale;
    let rows = PhotoRepo::list(pool, &link.profile_id).await.map_err(err)?;
    let mut out = vec![];
    if send_media && !rows.is_empty() {
        let ids: Vec<String> = rows.iter().map(|p| p.id.clone()).collect();
        out.push(Reply::photos(link.chat_id, &link.profile_id, ids));
    }
    let mut keyboard: Keyboard = rows
        .iter()
        .enumerate()
        .map(|(index, photo)| {
            let n = matchmaking_core::localize_digits(loc, &(index + 1).to_string());
            vec![button(format!("{} {}", loc.pick("Remove", "حذف"), n), format!("ph:del:{}", photo.id))]
        })
        .collect();
    keyboard.push(back_row(loc));
    out.push(Reply::menu(link.chat_id, message_id, render::home_photos_text(loc, rows.len()), keyboard));
    Ok(out)
}

/// A `home:*` button.
pub async fn callback(
    pool: &SqlitePool,
    link: &Link,
    cb_id: &str,
    rest: &str,
    message_id: Option<i64>,
    store: Option<&PhotoStore>,
) -> R {
    let loc = link.locale;
    let mut out = vec![done(cb_id)];
    match rest {
        "menu" => out.extend(open(pool, link, message_id).await?),
        "profile" => out.extend(profile_screen(pool, link, message_id).await?),
        "inbox" => out.extend(inbox(pool, link, message_id).await?),
        "edit" => out.extend(start_edit(pool, link).await?),
        "prefs" => out.extend(super::engine::show_preferences(pool, link).await?),
        "photos" => out.extend(photos_screen(pool, link, message_id, true).await?),
        "q" => out.push(menu_from(show_questionnaires(pool, link).await?, link, message_id)),
        "matches" => out.push(menu_from(show_matches(pool, link).await?, link, message_id)),
        "chats" => out.push(menu_from(super::chat_targets::picker(pool, link, loc.pick("Chats", "گفتگوها")).await?, link, message_id)),
        "msg" => {
            // A prompt only: clearing the state makes the next free text go straight to the inbox.
            repo::clear_state(pool, link.chat_id).await.map_err(err)?;
            out.extend(super::chat_targets::switch(pool, link, "mm").await?);
            out.push(Reply::menu(link.chat_id, message_id, render::home_message_prompt_text(loc), vec![back_row(loc)]));
        }
        "lang" => {
            let mut keyboard = language_keyboard();
            keyboard.push(back_row(loc));
            out.push(Reply::menu(link.chat_id, message_id, render::language_prompt_text(), keyboard));
        }
        "notify" => {
            let on = link.notifications_enabled;
            let text = match loc {
                Locale::En => format!("<b>Notifications</b>\nThey are {}.", if on { "on" } else { "off" }),
                Locale::Fa => format!("<b>اعلان‌ها</b>\n{} است.", if on { "روشن" } else { "خاموش" }),
            };
            let (label, data) = if on {
                (loc.pick("Turn notifications off", "خاموش کردن اعلان‌ها"), "set:n:off")
            } else {
                (loc.pick("Turn notifications on", "روشن کردن اعلان‌ها"), "set:n:on")
            };
            let keyboard = vec![vec![button(label, data)], back_row(loc)];
            out.push(Reply::menu(link.chat_id, message_id, text, keyboard));
        }
        "delete" => {
            let keyboard = vec![
                vec![button(loc.pick("Yes, delete my data", "بله، داده‌هایم حذف شود"), "forget:y")],
                vec![button(loc.pick("Keep", "نگه دار"), "forget:n")],
                back_row(loc),
            ];
            out.push(Reply::menu(link.chat_id, message_id, render::home_delete_confirm_text(loc), keyboard));
        }
        _ => return Ok(stale_reply(link.chat_id, message_id, cb_id, render::StaleKind::Button, loc)),
    }
    let _ = store;
    Ok(out)
}

/// A `ph:del:<photo_id>` button. Ownership is enforced by the `profile_id` in the lookup and delete, so a photo id
/// from another profile can never be removed.
pub async fn photo_callback(
    pool: &SqlitePool,
    link: &Link,
    cb_id: &str,
    rest: &str,
    message_id: Option<i64>,
    store: Option<&PhotoStore>,
) -> R {
    let loc = link.locale;
    let Some(photo_id) = rest.strip_prefix("del:") else {
        return Ok(stale_reply(link.chat_id, message_id, cb_id, render::StaleKind::Button, loc));
    };
    if PhotoRepo::get(pool, &link.profile_id, photo_id).await.map_err(err)?.is_none() {
        return Ok(stale_reply(link.chat_id, message_id, cb_id, render::StaleKind::Button, loc));
    }
    match PhotoRepo::delete(pool, &link.profile_id, photo_id).await.map_err(err)? {
        Some(deleted) => {
            if let (Some(store), Some(name)) = (store, deleted.stored_name.as_deref()) {
                let _ = store.remove(&link.profile_id, name);
            }
            MmRepository::audit_as(pool, Actor::Candidate, "telegram_photo_removed", "profile", &link.profile_id, None).await;
            let mut out = vec![done(cb_id)];
            out.extend(photos_screen(pool, link, message_id, false).await?);
            Ok(out)
        }
        None => Ok(stale_reply(link.chat_id, message_id, cb_id, render::StaleKind::Button, loc)),
    }
}
