use matchmaking_core::Locale;
use super::fields::normalize_digits;

use super::types::{Reply, ReplyButton, ReplyKeyboardMarkup};
use super::{api::{TelegramApi, TgError}, repo};
use sqlx::SqlitePool;
use std::collections::BTreeMap;

pub(crate) type Icons = BTreeMap<String, String>;

pub(crate) fn commands(loc: Locale, entries: impl IntoIterator<Item = &'static Entry>) -> Vec<(&'static str, &'static str)> {
    std::iter::once(("menu", loc.pick("Overview", "نمای کلی")))
        .chain(entries.into_iter().map(|entry| (entry.command, entry.label(loc))))
        .collect()
}

pub(crate) async fn icons(pool: &SqlitePool, bot: repo::Bot) -> Icons {
    repo::get_meta(pool, &format!("telegram_menu_icons_{}", bot.as_str())).await.ok().flatten()
        .and_then(|value| serde_json::from_str(&value).ok()).unwrap_or_default()
}

pub(crate) async fn refresh(
    pool: &SqlitePool, api: &dyn TelegramApi, bot: repo::Bot, chat_id: i64, loc: Locale,
    entries: Vec<&'static Entry>, force: bool,
) -> Result<(), TgError> {
    let icons = icons(pool, bot).await;
    let status_key = format!("telegram_menu_icon_status_{}", bot.as_str());
    let installed_key = format!("telegram_menu_installed_{}_{chat_id}", bot.as_str());
    let status = repo::get_meta(pool, &status_key).await.ok().flatten();
    let Reply::ReplyKeyboard { text, mut markup, .. } = keyboard(chat_id, loc, entries.iter().copied()) else { unreachable!() };
    if status.as_deref() != Some("unavailable") {
        for (button, entry) in markup.keyboard.iter_mut().flatten().zip(&entries) {
            button.icon_custom_emoji_id = icons.get(entry.key).cloned();
        }
    }
    let signature = serde_json::to_string(&markup).expect("serializable keyboard");
    if !force && repo::get_meta(pool, &installed_key).await.ok().flatten().as_deref() == Some(&signature) {
        return Ok(());
    }
    let has_icons = markup.keyboard.iter().flatten().any(|button| button.icon_custom_emoji_id.is_some());
    let signature = match api.send_reply_keyboard(chat_id, &text, &markup).await {
        Err(TgError::BadRequest(message)) if has_icons && {
            let message = message.to_ascii_lowercase();
            message.contains("custom_emoji") || (message.contains("emoji") && message.contains("custom"))
        } => {
            let _ = repo::set_meta(pool, &status_key, "unavailable").await;
            crate::runtime::metrics::inc_telegram_menu_icon_fallback(bot.as_str());
            for button in markup.keyboard.iter_mut().flatten() {
                button.icon_custom_emoji_id = None;
            }
            api.send_reply_keyboard(chat_id, &text, &markup).await?;
            serde_json::to_string(&markup).expect("serializable keyboard")
        }
        result => {
            result?;
            if has_icons {
                let _ = repo::set_meta(pool, &status_key, "available").await;
            }
            signature
        }
    };
    let commands = if bot == repo::Bot::Candidate { super::api::candidate_commands(loc) } else { commands(loc, entries) };
    if api.set_chat_commands(chat_id, &commands).await.is_ok() {
        let _ = repo::set_meta(pool, &installed_key, &signature).await;
    }
    Ok(())
}

pub(crate) async fn invalidate(pool: &SqlitePool, bot: repo::Bot, chat_id: i64) {
    let _ = repo::delete_meta(pool, &format!("telegram_menu_installed_{}_{chat_id}", bot.as_str())).await;
}

pub(crate) async fn installed(pool: &SqlitePool, bot: repo::Bot, chat_id: i64) -> Result<bool, sqlx::Error> {
    Ok(repo::get_meta(pool, &format!("telegram_menu_installed_{}_{chat_id}", bot.as_str())).await?.is_some())
}

pub(crate) async fn cleanup_candidate(pool: &SqlitePool, api: &dyn TelegramApi) -> Result<(), String> {
    let blocked = super::registration::blocked_chats(pool).await?;
    let blocked = serde_json::to_string(&blocked).map_err(|error| error.to_string())?;
    let chats: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT CAST(substr(meta.key, length('telegram_menu_installed_candidate_') + 1) AS INTEGER), link.language
         FROM mm_meta meta
         LEFT JOIN mm_telegram_links link ON link.chat_id = CAST(substr(meta.key, length('telegram_menu_installed_candidate_') + 1) AS INTEGER)
         WHERE meta.key GLOB 'telegram_menu_installed_candidate_*'
           AND (link.consented_at IS NULL OR link.consent_version IS NOT ?
                OR link.chat_id IN (SELECT value FROM json_each(?))) LIMIT 20",
    ).bind(repo::CONSENT_VERSION).bind(blocked).fetch_all(pool).await.map_err(|error| error.to_string())?;
    for (chat_id, locale) in chats {
        let loc = locale.as_deref().map(Locale::parse_or_default).unwrap_or(Locale::Fa);
        let text = loc.pick("This chat is disconnected.", "این گفتگو قطع شده است.");
        if matches!(api.send_remove_keyboard(chat_id, text).await, Ok(_) | Err(TgError::Forbidden)) {
            invalidate(pool, repo::Bot::Candidate, chat_id).await;
        }
    }
    Ok(())
}

pub(crate) struct Entry {
    pub key: &'static str,
    pub command: &'static str,
    pub en: &'static str,
    pub fa: &'static str,
    pub aliases: &'static [&'static str],
}

impl Entry {
    pub fn label(&self, loc: Locale) -> &'static str {
        loc.pick(self.en, self.fa)
    }
}

pub(crate) const CANDIDATE: &[Entry] = &[
    Entry { key: "matches", command: "introductions", en: "Open introductions", fa: "معرفی‌های باز", aliases: &["View introductions", "دیدن معرفی‌ها"] },
    Entry { key: "chats", command: "chats", en: "Open chats", fa: "گفتگوهای باز", aliases: &["باز کردن گفتگوها"] },
    Entry { key: "q", command: "questionnaires", en: "Questionnaires", fa: "پرسشنامه‌ها", aliases: &["Open questionnaires", "باز کردن پرسشنامه‌ها"] },
    Entry { key: "inbox", command: "inbox", en: "Activity", fa: "فعالیت‌ها", aliases: &["View activity", "دیدن فعالیت‌ها"] },
    Entry { key: "profile", command: "profile", en: "My profile", fa: "پروفایل من", aliases: &["View profile", "دیدن پروفایل"] },
    Entry { key: "settings", command: "settings", en: "Settings", fa: "تنظیمات", aliases: &["Open settings", "باز کردن تنظیمات"] },
];

pub(crate) fn find(entries: &'static [Entry], text: &str) -> Option<&'static Entry> {
    if text.chars().take(100).count() == 100 {
        return None;
    }
    let normalize = |value: &str| normalize_digits(value).split_whitespace().collect::<Vec<_>>().join(" ");
    let text = normalize(text);
    entries.iter().find(|entry| [entry.en, entry.fa].into_iter().chain(entry.aliases.iter().copied()).any(|label| normalize(label) == text))
}

pub(crate) fn keyboard(chat_id: i64, loc: Locale, entries: impl IntoIterator<Item = &'static Entry>) -> Reply {
    let buttons: Vec<_> = entries.into_iter().map(|entry| ReplyButton {
        text: entry.label(loc).into(), style: None, icon_custom_emoji_id: None,
    }).collect();
    Reply::ReplyKeyboard {
        chat_id,
        text: loc.pick("Choose a section from the menu below.", "از منوی پایین بخش مورد نظر را انتخاب کنید.").into(),
        markup: ReplyKeyboardMarkup {
            keyboard: buttons.chunks(2).map(|row| row.to_vec()).collect(),
            is_persistent: true,
            resize_keyboard: true,
            one_time_keyboard: false,
            input_field_placeholder: None,
        },
    }
}

pub(crate) fn remove_back(replies: &mut [Reply]) {
    for reply in replies {
        let keyboard = match reply {
            Reply::Send { keyboard: Some(keyboard), .. } | Reply::Menu { keyboard, .. } => keyboard,
            _ => continue,
        };
        for row in keyboard.iter_mut() {
            row.retain(|button| !matches!(button.callback_data.as_str(), "home:menu" | "home:back" | "nav:home:back"));
        }
        keyboard.retain(|row| !row.is_empty());
    }
}
