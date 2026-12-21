use super::{engine, match_chat, render, repo, types::{button, Message, Reply}};
use crate::mm::repository::MmRepository;
use chrono::Utc;
use matchmaking_core::{localize_digits, Locale};
use sqlx::{SqliteConnection, SqlitePool};

type Target = Option<(Option<String>, Option<String>)>;
type Replies = Result<Vec<Reply>, String>;

fn err(error: impl std::fmt::Display) -> String { error.to_string() }

pub(crate) async fn set_on(conn: &mut SqliteConnection, chat: i64, id: Option<&str>) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_telegram_chat_targets(chat_id,match_id,updated_at) VALUES(?,?,?)
        ON CONFLICT(chat_id) DO UPDATE SET match_id=excluded.match_id,pending=NULL,updated_at=excluded.updated_at")
        .bind(chat).bind(id).bind(repo::now_str()).execute(&mut *conn).await?;
    sqlx::query("DELETE FROM mm_telegram_ended_targets WHERE chat_id=?").bind(chat).execute(conn).await?;
    Ok(())
}

pub(crate) async fn migrate(pool: &SqlitePool, link: &repo::Link, state: &serde_json::Value) -> Result<(), String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    if let Some(id) = state["match_id"].as_str() {
        sqlx::query("INSERT OR IGNORE INTO mm_telegram_chat_targets(chat_id,match_id,updated_at)
            SELECT ?,c.match_id,? FROM mm_match_chats c JOIN mm_matches m ON m.id=c.match_id
            WHERE c.match_id=? AND ? IN (m.profile_a,m.profile_b)")
            .bind(link.chat_id).bind(repo::now_str()).bind(id).bind(&link.profile_id).execute(&mut *tx).await.map_err(err)?;
    }
    sqlx::query("DELETE FROM mm_telegram_state WHERE chat_id=? AND json_extract(state,'$.flow')='match_chat'")
        .bind(link.chat_id).execute(&mut *tx).await.map_err(err)?;
    tx.commit().await.map_err(err)
}

async fn target(pool: &SqlitePool, chat: i64) -> Result<Target, String> {
    sqlx::query_as("SELECT match_id,pending FROM mm_telegram_chat_targets WHERE chat_id=?")
        .bind(chat).fetch_optional(pool).await.map_err(err)
}

async fn chats(pool: &SqlitePool, link: &repo::Link) -> Result<Vec<(String, String, i64)>, String> {
    sqlx::query_as("SELECT m.id,l.profile_id,c.window_until FROM mm_match_chats c JOIN mm_matches m ON m.id=c.match_id
        JOIN mm_telegram_links l ON l.profile_id=CASE WHEN m.profile_a=? THEN m.profile_b ELSE m.profile_a END
        WHERE ? IN (m.profile_a,m.profile_b) AND c.status='open' AND c.window_until>? AND m.status='both_interested'
          AND m.hidden=0 AND m.hold_reason IS NULL AND l.consented_at IS NOT NULL AND l.consent_version=?
          AND NOT EXISTS(SELECT 1 FROM mm_profiles p WHERE p.id IN (m.profile_a,m.profile_b) AND p.status!='active')
        ORDER BY c.created_at,m.id")
        .bind(&link.profile_id).bind(&link.profile_id).bind(Utc::now().timestamp()).bind(repo::CONSENT_VERSION)
        .fetch_all(pool).await.map_err(err)
}

pub(super) async fn has_chats(pool: &SqlitePool, link: &repo::Link) -> Result<bool, String> {
    Ok(!chats(pool, link).await?.is_empty())
}

pub(crate) async fn label(pool: &SqlitePool, profile: &str, loc: Locale) -> Result<String, String> {
    let fallback = matchmaking_core::anonymous_name(loc);
    let Some(profile) = MmRepository::get_profile(pool, profile).await.map_err(err)? else { return Ok(fallback.into()) };
    if let Some(name) = matchmaking_core::first_name_opt(&profile.profile, repo::show_first_name(pool).await.map_err(err)?) {
        return Ok(name);
    }
    let registry = MmRepository::registry(pool).await.map_err(err)?;
    let fields = repo::introduction_fields(pool).await.map_err(err)?;
    let parts: Vec<_> = ["age", "city"].into_iter().filter(|key| fields.iter().any(|field| field == key))
        .filter_map(|key| {
            let value = profile.profile.get(key)?;
            let text = matchmaking_core::display_value_in(&registry, key, value, loc)?;
            Some(if key == "age" { format!("{text} {}", loc.pick("years old", "ساله")) } else { text })
        }).collect();
    Ok(if parts.is_empty() { fallback.into() } else { parts.join(loc.pick(", ", "، ")) })
}

pub(crate) async fn picker(pool: &SqlitePool, link: &repo::Link, prompt: &str) -> Replies {
    picker_page(pool, link, prompt, 0).await
}

pub(super) async fn picker_page(pool: &SqlitePool, link: &repo::Link, prompt: &str, requested: usize) -> Replies {
    let current = target(pool, link.chat_id).await?;
    let available = chats(pool, link).await?;
    let page = super::home::Page::new(requested, available.len());
    let mut keyboard = Vec::new();
    let title = link.locale.pick("Chats", "گفتگوها");
    let prompt = if prompt == title && current.as_ref().is_some_and(|row| row.1.is_some()) {
        link.locale.pick("Who should receive this message?", "این پیام را برای چه کسی بفرستم؟")
    } else if available.is_empty() && prompt == title {
        link.locale.pick("No introduction chats are open. You can still message your matchmaker here.", "گفتگوی معرفی بازی ندارید. همچنان می‌توانید اینجا به مشاورتان پیام بدهید.")
    } else {
        prompt
    };
    for (id, profile, deadline) in available.into_iter().skip(page.range().start).take(page.range().len()) {
        let name = label(pool, &profile, link.locale).await?;
        let hours = ((deadline - Utc::now().timestamp()).max(0) + 3599) / 3600;
        let hours = localize_digits(link.locale, &hours.to_string());
        let check = if current.as_ref().and_then(|row| row.0.as_deref()) == Some(&id) { "✅ " } else { "" };
        keyboard.push(vec![button(format!("{check}{name} · {hours} {}", link.locale.pick("hours left", "ساعت مانده")), format!("talk:{id}"))]);
    }
    keyboard.extend(page.controls("chats", link.locale));
    let check = if matches!(current, Some((None, None))) { "✅ " } else { "" };
    keyboard.push(vec![button(format!("{check}{}", link.locale.pick("Message my matchmaker", "پیام به مشاور")), "talk:mm")]);
    keyboard.push(super::home::back_row(link.locale));
    Ok(vec![Reply::with_keyboard(link.chat_id, prompt, keyboard)])
}

pub(crate) async fn choose_later(pool: &SqlitePool, link: &repo::Link, message: &Message, ended: bool) -> Replies {
    let pending = serde_json::to_string(message).map_err(err)?;
    sqlx::query("INSERT INTO mm_telegram_chat_targets(chat_id,pending,updated_at) VALUES(?,?,?)
        ON CONFLICT(chat_id) DO UPDATE SET match_id=NULL,pending=excluded.pending,updated_at=excluded.updated_at")
        .bind(link.chat_id).bind(pending).bind(repo::now_str()).execute(pool).await.map_err(err)?;
    picker(pool, link, if ended {
        link.locale.pick("This chat ended. Who should receive this message?", "این گفتگو به پایان رسیده است. این پیام را برای چه کسی بفرستم؟")
    } else {
        link.locale.pick("Who should receive this message?", "این پیام را برای چه کسی بفرستم؟")
    }).await
}

pub(crate) async fn reply_match(pool: &SqlitePool, chat: i64, message: &Message) -> Result<Option<String>, String> {
    let Some(reply) = &message.reply_to_message else { return Ok(None) };
    sqlx::query_scalar("SELECT match_id FROM mm_match_chat_deliveries WHERE chat_id=? AND message_id=?")
        .bind(chat).bind(reply.message_id).fetch_optional(pool).await.map_err(err)
}

pub(crate) async fn route(pool: &SqlitePool, link: &repo::Link, message: &Message) -> Result<Option<Vec<Reply>>, String> {
    match target(pool, link.chat_id).await? {
        Some((Some(id), None)) => return match_chat::relay(pool, link, message, &id).await.map(Some),
        Some((None, None)) => return Ok(None),
        Some((_, Some(_))) => return choose_later(pool, link, message, false).await.map(Some),
        None => {}
    }
    let ended: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_telegram_ended_targets WHERE chat_id=?)")
        .bind(link.chat_id).fetch_one(pool).await.map_err(err)?;
    if ended { return choose_later(pool, link, message, true).await.map(Some); }
    if message.text.as_deref().is_some_and(|text| !text.trim().is_empty()) || has_chats(pool, link).await? {
        return choose_later(pool, link, message, false).await.map(Some);
    }
    Ok(None)
}

pub(crate) async fn switch(pool: &SqlitePool, link: &repo::Link, choice: &str) -> Replies {
    let loc = link.locale;
    if choice == "list" { return picker(pool, link, loc.pick("Chats", "گفتگوها")).await; }
    let (id, name) = if choice == "mm" {
        (None, loc.pick("your matchmaker", "مشاور شما").to_string())
    } else {
        let Some((_, profile, _)) = chats(pool, link).await?.into_iter().find(|row| row.0 == choice) else {
            return picker(pool, link, loc.pick("This chat ended.", "این گفتگو به پایان رسیده است.")).await;
        };
        (Some(choice), label(pool, &profile, link.locale).await?)
    };
    let pending = target(pool, link.chat_id).await?.and_then(|row| row.1)
        .map(|json| serde_json::from_str::<Message>(&json)).transpose().map_err(err)?;
    let name = render::esc(&name);
    let mut actions = vec![button(loc.pick("Switch chat", "تغییر گفتگو"), "talk:list")];
    if id.is_some() {
        actions.push(button(loc.pick("Message my matchmaker", "پیام به مشاورم"), "talk:mm"));
    }
    let mut replies = vec![Reply::with_keyboard(link.chat_id, match loc {
        Locale::En => format!("You’re now chatting with {name}."),
        Locale::Fa => format!("اکنون با {name} گفتگو می‌کنید."),
    }, vec![actions])];
    if let (Some(message), Some(id)) = (&pending, id) {
        replies.extend(match_chat::relay(pool, link, message, id).await?);
        return Ok(replies);
    }
    if let Some(message) = pending {
        replies.extend(engine::matchmaker_message(pool, link, message).await?);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    set_on(&mut tx, link.chat_id, id).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(replies)
}

pub(crate) async fn cancel(pool: &SqlitePool, chat: i64) -> Result<bool, String> {
    if !matches!(target(pool, chat).await?, Some((Some(_), _))) { return Ok(false); }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    set_on(&mut tx, chat, None).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(true)
}
