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
use super::types::{button, danger, InlineButton, Keyboard, Reply};
use crate::mm::photo_repo::{PhotoRepo, PhotoStore};
use crate::mm::repository::MmRepository;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::Locale;
use sqlx::SqlitePool;

type R = Result<Vec<Reply>, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub(super) fn back_row(loc: Locale) -> Vec<InlineButton> {
    vec![button(loc.pick("Back", "بازگشت"), "home:menu")]
}

pub(super) fn navigation(loc: Locale, parent: &str) -> Vec<InlineButton> {
    let mut row = vec![button(loc.pick("Back", "بازگشت"), parent)];
    if parent != "home:menu" {
        row.push(button(loc.pick("Home", "منوی اصلی"), "home:menu"));
    }
    row
}

pub(super) struct Page {
    index: usize,
    total: usize,
}

impl Page {
    pub(super) fn new(requested: usize, items: usize) -> Self {
        let total = items.div_ceil(8).max(1);
        Self { index: requested.min(total - 1), total }
    }

    pub(super) fn range(&self) -> std::ops::Range<usize> {
        self.index * 8..(self.index + 1) * 8
    }

    pub(super) fn controls(&self, list: &str, loc: Locale) -> Option<Vec<InlineButton>> {
        if self.total == 1 { return None; }
        let token = |page| format!("pg:{list}:{page}");
        let mut row = Vec::new();
        if self.index > 0 {
            row.push(button(loc.pick("‹ Previous", "‹ قبلی"), token(self.index - 1)));
        }
        row.push(button(matchmaking_core::localize_digits(loc, &format!("{}/{}", self.index + 1, self.total)), token(self.index)));
        if self.index + 1 < self.total {
            row.push(button(loc.pick("Next ›", "بعدی ›"), token(self.index + 1)));
        }
        Some(row)
    }
}

fn home_keyboard(loc: Locale, introductions: usize, questionnaires: usize) -> Keyboard {
    let badge = |label: &str, count: usize| {
        if count == 0 { label.to_owned() } else { format!("{label} ({})", matchmaking_core::localize_digits(loc, &count.to_string())) }
    };
    vec![
        vec![button(loc.pick("My profile", "پروفایل من"), "home:profile")],
        vec![button(badge(loc.pick("Introductions", "معرفی‌ها"), introductions), "home:matches"),
             button(loc.pick("Chats", "گفتگوها"), "home:chats")],
        vec![button(badge(loc.pick("Questionnaires", "پرسشنامه‌ها"), questionnaires), "home:q"),
             button(loc.pick("Activity", "فعالیت‌ها"), "home:inbox")],
        vec![button(loc.pick("Message my matchmaker", "پیام به مشاور"), "home:msg")],
        vec![button(loc.pick("Settings", "تنظیمات"), "home:settings")],
    ]
}

/// Open the home menu. `message_id` edits an existing menu in place; `None` sends a new one.
pub async fn open(pool: &SqlitePool, link: &Link, message_id: Option<i64>) -> R {
    let p = load_profile(pool, &link.profile_id).await?;
    let name = greeting_name(&p.profile, link.locale);
    let (introductions, questionnaires) = super::engine::waiting_counts(pool, link).await?;
    Ok(vec![Reply::menu(link.chat_id, message_id, render::home_menu_text(link.locale, &name), home_keyboard(link.locale, introductions, questionnaires))])
}

/// Turn the replies of an existing command screen into one in-place menu, adding a Back button.
pub(super) fn menu_from(mut replies: Vec<Reply>, link: &Link, message_id: Option<i64>) -> Vec<Reply> {
    if let Some(index) = replies.iter().rposition(|reply| matches!(reply, Reply::Send { .. })) {
        if let Reply::Send { text, keyboard, .. } = replies.remove(index) {
            replies.insert(index, Reply::menu(link.chat_id, message_id, text, keyboard.unwrap_or_default()));
        }
    }
    replies
}

pub(super) fn with_navigation(mut replies: Vec<Reply>, link: &Link, parent: &str) -> Vec<Reply> {
    if let Some(Reply::Send { keyboard, .. }) = replies.iter_mut().rev().find(|reply| matches!(reply, Reply::Send { .. })) {
        let keyboard = keyboard.get_or_insert_with(Vec::new);
        if !keyboard.iter().flatten().any(|button| button.callback_data == "home:menu") {
            keyboard.push(navigation(link.locale, parent));
        }
    }
    replies
}

pub(super) fn settings(link: &Link, message_id: Option<i64>) -> Reply {
    let loc = link.locale;
    let (label, action, state) = if link.notifications_enabled {
        (loc.pick("Turn notifications off", "خاموش کردن اعلان‌ها"), "set:n:off", loc.pick("on", "روشن"))
    } else {
        (loc.pick("Turn notifications on", "روشن کردن اعلان‌ها"), "set:n:on", loc.pick("off", "خاموش"))
    };
    let text = match loc {
        Locale::En => format!("<b>Settings</b>\nNotifications: {state}"),
        Locale::Fa => format!("<b>تنظیمات</b>\nاعلان‌ها: {state}"),
    };
    Reply::menu(link.chat_id, message_id, text, vec![
        vec![button(loc.pick("Language", "زبان"), "set:lang")],
        vec![button(label, action)],
        vec![button(loc.pick("Disconnect this chat", "قطع اتصال این گفتگو"), "set:unlink")],
        vec![button(loc.pick("Request data deletion", "درخواست حذف داده‌ها"), "set:forget")],
        back_row(loc),
    ])
}

pub(super) fn settings_detail(link: &Link, message_id: Option<i64>, action: &str) -> Reply {
    let loc = link.locale;
    let (text, mut keyboard) = match action {
        "unlink" => (
            loc.pick("Disconnect this chat? You’ll stop receiving messages here. Your matchmaker will keep your profile.",
                     "اتصال این گفتگو قطع شود؟ دیگر اینجا پیامی دریافت نمی‌کنید. پروفایل شما نزد مشاورتان می‌ماند.").to_owned(),
            vec![vec![danger(loc.pick("Disconnect chat", "قطع اتصال گفتگو"), "unlink:y")],
                 vec![button(loc.pick("Keep connected", "حفظ اتصال"), "unlink:n")]],
        ),
        "forget" => (
            loc.pick("Request data deletion? Your matchmaker will receive the request and confirm when your data is deleted.",
                     "درخواست حذف داده‌ها ارسال شود؟ مشاورتان درخواست را دریافت می‌کند و پس از حذف داده‌ها به شما خبر می‌دهد.").to_owned(),
            vec![vec![danger(loc.pick("Request deletion", "درخواست حذف"), "forget:y")],
                 vec![button(loc.pick("Keep my data", "حفظ داده‌ها"), "forget:n")]],
        ),
        _ => (render::language_prompt_text(), language_keyboard()),
    };
    keyboard.push(navigation(loc, "home:settings"));
    Reply::menu(link.chat_id, message_id, text, keyboard)
}

pub(super) async fn profile_screen(pool: &SqlitePool, link: &Link, message_id: Option<i64>) -> R {
    let loc = link.locale;
    let reg = MmRepository::registry(pool).await.map_err(err)?;
    let p = load_profile(pool, &link.profile_id).await?;
    let context = super::engine::completion_ctx(pool, &link.profile_id).await?;
    let text = render::profile_summary(loc, &p.profile, &reg, &context);
    let keyboard = vec![
        vec![button(loc.pick("Edit", "ویرایش"), "home:edit")],
        vec![button(loc.pick("Photos", "عکس‌ها"), "home:photos"), button(loc.pick("Preferences", "ترجیح‌ها"), "home:prefs")],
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
    if lines.len() == 1 {
        lines.push(locale.pick("You’re all caught up.", "فعالیت تازه‌ای ندارید.").into());
    }
    Ok(vec![Reply::menu(link.chat_id, message_id, lines.join("\n"), vec![back_row(locale)])])
}

/// The person's own photos, with one Remove button per photo. `send_media` is false after a removal, so the screen
/// is refreshed without re-sending every photo.
async fn photos_screen(pool: &SqlitePool, link: &Link, message_id: Option<i64>, send_media: bool, requested: usize) -> R {
    let loc = link.locale;
    let rows = PhotoRepo::list(pool, &link.profile_id).await.map_err(err)?;
    let page = Page::new(requested, rows.len());
    let mut out = vec![];
    if send_media && !rows.is_empty() {
        let ids: Vec<String> = rows.iter().enumerate().filter(|(index, _)| page.range().contains(index)).map(|(_, photo)| photo.id.clone()).collect();
        out.push(Reply::photos(link.chat_id, &link.profile_id, ids));
    }
    let mut keyboard: Keyboard = rows
        .iter()
        .enumerate()
        .filter(|(index, _)| page.range().contains(index))
        .map(|(index, photo)| {
            let n = matchmaking_core::localize_digits(loc, &(index + 1).to_string());
            vec![button(format!("{} {}", loc.pick("Remove", "حذف"), n), format!("ph:del:{}", photo.id))]
        })
        .collect();
    keyboard.extend(page.controls("photos", loc));
    keyboard.push(navigation(loc, "home:profile"));
    out.push(Reply::menu(link.chat_id, message_id, render::home_photos_text(loc, rows.len()), keyboard));
    Ok(out)
}

pub(super) async fn list(pool: &SqlitePool, link: &Link, name: &str, page: usize, message_id: Option<i64>) -> R {
    let replies = match name {
        "prefs" => super::engine::preferences_page(pool, link, page).await?,
        "photos" => return photos_screen(pool, link, message_id, true, page).await,
        "q" => show_questionnaires(pool, link, page).await?,
        "matches" => show_matches(pool, link, page).await?,
        "chats" => super::chat_targets::picker_page(pool, link, link.locale.pick("Chats", "گفتگوها"), page).await?,
        _ => return Err("Unknown candidate list".into()),
    };
    Ok(menu_from(replies, link, message_id))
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
        "edit" => out.extend(menu_from(with_navigation(start_edit(pool, link).await?, link, "home:profile"), link, message_id)),
        "prefs" | "photos" | "q" | "matches" | "chats" => out.extend(list(pool, link, rest, 0, message_id).await?),
        "settings" | "notify" => out.push(settings(link, message_id)),
        "msg" => {
            // A prompt only: clearing the state makes the next free text go straight to the inbox.
            repo::clear_state(pool, link.chat_id).await.map_err(err)?;
            out.extend(super::chat_targets::switch(pool, link, "mm").await?);
            out.push(Reply::menu(link.chat_id, message_id, render::home_message_prompt_text(loc), vec![back_row(loc)]));
        }
        "lang" => out.push(settings_detail(link, message_id, "lang")),
        "delete" => out.push(settings_detail(link, message_id, "forget")),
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
            out.extend(photos_screen(pool, link, message_id, false, 0).await?);
            Ok(out)
        }
        None => Ok(stale_reply(link.chat_id, message_id, cb_id, render::StaleKind::Button, loc)),
    }
}
