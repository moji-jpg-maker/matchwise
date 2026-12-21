use super::{chat_targets, engine, render, repo, types::{button, Keyboard, Message, Reply}};
use crate::mm::match_repo::MatchRepo;
use chrono::Utc;
use matchmaking_core::{autonomy::Actor, localize_digits, Locale, MatchStatus};
use sqlx::{SqliteConnection, SqlitePool};
use std::sync::{atomic::{AtomicU32, Ordering}, LazyLock};

static HOURS: AtomicU32 = AtomicU32::new(72);
const WAITING: &str = "زمان گفتگوی آزمایشی تمام شد. برای دریافت اطلاعات تماس، مشاورتان مراحل پرداخت را با شما هماهنگ می‌کند.";
const BLOCKED: &str = "برای امنیت هر دو نفر، اطلاعات تماس بعد از تکمیل مراحل به اشتراک گذاشته می‌شود؛ لطفاً فعلاً بدون شماره یا آیدی گفتگو کنید 🌷";

pub(crate) fn configure(hours: u32) {
    HOURS.store(hours.max(1), Ordering::Relaxed);
}

fn err(error: sqlx::Error) -> String { error.to_string() }

pub(crate) fn keyboard(id: &str, open: bool, loc: Locale) -> Keyboard {
    let mut buttons = Vec::new();
    if open {
        buttons.push(vec![button(loc.pick("Chat with the other person", "گفتگو با طرف مقابل"), format!("talk:{id}"))]);
    }
    buttons.push(vec![button(loc.pick("Not interested", "علاقه‌ای ندارم"), format!("outcome:no:{id}"))]);
    buttons
}

pub(crate) async fn is_open(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_match_chats WHERE match_id=? AND status='open' AND window_until>?)")
        .bind(id).bind(Utc::now().timestamp()).fetch_one(pool).await
}

async fn inbox(conn: &mut SqliteConnection, kind: &str, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_staff_inbox_events(kind,profile_id,ref_id,created_at) SELECT ?,profile_a,id,? FROM mm_matches WHERE id=?")
        .bind(kind).bind(Utc::now().to_rfc3339()).bind(id).execute(conn).await?;
    Ok(())
}

pub(crate) async fn hours(conn: &mut SqliteConnection) -> Result<u32, sqlx::Error> {
    let configured: Option<String> = sqlx::query_scalar("SELECT value FROM mm_settings_overrides WHERE key='introductions.chat_window_hours'")
        .fetch_optional(&mut *conn).await?;
    Ok(configured.and_then(|value| value.parse::<u32>().ok()).filter(|hours| *hours > 0)
        .unwrap_or_else(|| HOURS.load(Ordering::Relaxed)))
}

pub(crate) async fn open_on(conn: &mut SqliteConnection, id: &str) -> Result<(), sqlx::Error> {
    let hours = hours(conn).await?;
    let now = Utc::now();
    let sides: Option<(String, String)> = sqlx::query_as("SELECT profile_a,profile_b FROM mm_matches WHERE id=? AND status='both_interested'")
        .bind(id).fetch_optional(&mut *conn).await?;
    let Some((first, second)) = sides else { return Ok(()) };
    let result = sqlx::query("INSERT INTO mm_match_chats(match_id,window_until,status,created_at) VALUES (?,?,'open',?) ON CONFLICT(match_id) DO NOTHING")
        .bind(id).bind(now.timestamp() + i64::from(hours) * 3600).bind(now.to_rfc3339()).execute(&mut *conn).await?;
    if result.rows_affected() != 0 {
        for side in [&first, &second] {
            let locale: Option<String> = sqlx::query_scalar("SELECT language FROM mm_telegram_links WHERE profile_id=?").bind(side).fetch_optional(&mut *conn).await?;
            let loc = Locale::parse_or_default(locale.as_deref().unwrap_or("fa"));
            let text = render::both_interested_text(loc, hours);
            repo::enqueue_on_as(conn, Actor::System, side, "both_interested", &text, Some(&keyboard(id, true, loc)), Some(id)).await?;
        }
        inbox(conn, "mutual_interest", id).await?;
    }
    Ok(())
}

pub(crate) async fn end_on(conn: &mut SqliteConnection, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_match_chats SET status='ended' WHERE match_id=? AND status IN ('open','awaiting_payment')")
        .bind(id).execute(conn).await?;
    Ok(())
}

fn has_contact(text: &str) -> bool {
    static CONTACT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r"(?i)@[\p{L}\p{N}_]+|(?:https?://|tg:|www\.)|[\p{L}\p{N}][\p{L}\p{N}-]*[.][\p{L}]{2,}|(?:[0-9۰-۹٠-٩][\s()+.\-/]*){7,}|(?:تلگرام|واتس\s*اپ|اینستا(?:گرام)?)\s*(?:\p{P}\s*)?(?:آیدی|ایدی|id)|(?:آیدی|ایدی|id)\s*(?:\p{P}\s*)?(?:تلگرام|واتس\s*اپ|اینستا(?:گرام)?)"
    ).expect("contact pattern"));
    let normalized = text.replace(['\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{feff}'], "");
    CONTACT.is_match(&normalized)
}

pub(crate) async fn relay(pool: &SqlitePool, link: &repo::Link, msg: &Message, id: &str) -> Result<Vec<Reply>, String> {
    let chat = link.chat_id;
    let (kind, file) = if let Some(voice) = &msg.voice {
        ("voice", Some(voice.file_id.as_str()))
    } else if let Some(photo) = msg.photo.as_ref().and_then(|photos| photos.last()) {
        ("photo", Some(photo.file_id.as_str()))
    } else if msg.text.as_deref().is_some_and(|text| !text.trim().starts_with('/')) {
        ("text", None)
    } else {
        return Ok(vec![Reply::text(chat, link.locale.pick("Send text, a voice message, or a photo. To leave, send /cancel.", "لطفاً فقط متن، پیام صوتی یا عکس بفرستید. برای خروج /cancel را بزنید."))]);
    };
    let content = if file.is_some() { msg.caption.as_deref() } else { msg.text.as_deref() };
    let blocked = content.is_some_and(has_contact) || msg.entities.iter().chain(&msg.caption_entities)
        .any(|entity| matches!(entity.kind.as_str(), "url" | "text_link" | "email" | "phone_number" | "mention" | "text_mention"));
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let recipient: Option<i64> = sqlx::query_scalar(
        "SELECT l.chat_id FROM mm_match_chats c JOIN mm_matches m ON m.id=c.match_id
         JOIN mm_telegram_links l ON l.profile_id=CASE WHEN m.profile_a=? THEN m.profile_b ELSE m.profile_a END
         WHERE c.match_id=? AND c.status='open' AND c.window_until>? AND m.status='both_interested'
           AND m.hidden=0 AND m.hold_reason IS NULL AND ? IN (m.profile_a,m.profile_b)
           AND l.consented_at IS NOT NULL AND l.consent_version=?
           AND NOT EXISTS(SELECT 1 FROM mm_profiles p WHERE p.id IN (m.profile_a,m.profile_b) AND p.status!='active')")
        .bind(&link.profile_id).bind(id).bind(Utc::now().timestamp()).bind(&link.profile_id)
        .bind(repo::CONSENT_VERSION).fetch_optional(&mut *tx).await.map_err(err)?;
    let Some(recipient) = recipient else {
        tx.rollback().await.map_err(err)?;
        return chat_targets::choose_later(pool, link, msg, true).await;
    };
    let language: String = sqlx::query_scalar("SELECT language FROM mm_telegram_links WHERE chat_id=?")
        .bind(recipient).fetch_one(&mut *tx).await.map_err(err)?;
    sqlx::query("INSERT INTO mm_match_chat_messages(match_id,from_profile,kind,text,file_id,blocked,created_at) VALUES (?,?,?,?,?,?,?)")
        .bind(id).bind(&link.profile_id).bind(kind).bind(content).bind(file).bind(blocked).bind(Utc::now().to_rfc3339())
        .execute(&mut *tx).await.map_err(err)?;
    chat_targets::set_on(&mut tx, chat, Some(id)).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    if blocked { return Ok(vec![Reply::text(chat, link.locale.pick("Contact details are shared after the remaining steps. For now, chat without sharing phone numbers or usernames.", BLOCKED))]); }
    let loc = Locale::parse_or_default(&language);
    let label = chat_targets::label(pool, &link.profile_id, loc).await?;
    let text = format!("<b>{} {}</b>\n{}", loc.pick("Message from", "پیام از"), render::esc(&label), render::esc(content.unwrap_or("")));
    let keyboard = vec![vec![button(loc.pick("Chats", "گفتگوها"), "talk:list")]];
    Ok(vec![match file {
        Some(file) => Reply::RelayMedia { chat_id: recipient, sender: link.clone(), match_id: id.into(), voice: kind == "voice", file_id: file.into(), caption: text, keyboard },
        None => Reply::RelayText { chat_id: recipient, sender: link.clone(), match_id: id.into(), text, keyboard },
    }])
}

pub(crate) async fn expire(pool: &SqlitePool) -> Result<(), String> {
    let now = Utc::now().timestamp();
    let due: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_match_chats WHERE status='open' AND window_until<=?)")
        .bind(now).fetch_one(pool).await.map_err(err)?;
    if !due { return Ok(()); }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let rows: Vec<(String,String,String)> = sqlx::query_as(
        "SELECT m.id,m.profile_a,m.profile_b FROM mm_match_chats c JOIN mm_matches m ON m.id=c.match_id
         WHERE c.status='open' AND c.window_until<=? AND m.status='both_interested'")
        .bind(now).fetch_all(&mut *tx).await.map_err(err)?;
    for (id, first, second) in rows {
        sqlx::query("UPDATE mm_match_chats SET status='awaiting_payment' WHERE match_id=?")
            .bind(&id).execute(&mut *tx).await.map_err(err)?;
        for profile in [&first, &second] {
            let language: Option<String> = sqlx::query_scalar("SELECT language FROM mm_telegram_links WHERE profile_id=?")
                .bind(profile).fetch_optional(&mut *tx).await.map_err(err)?;
            let loc = language.as_deref().and_then(Locale::parse).unwrap_or(Locale::Fa);
            let text = loc.pick("The trial chat ended. Your matchmaker will contact you about payment before contact details are shared.", WAITING);
            repo::enqueue_on_as(&mut tx, Actor::System, profile, "chat_awaiting_payment", text, Some(&keyboard(&id, false, loc)), Some(&id)).await.map_err(err)?;
        }
        inbox(&mut tx, "awaiting_payment", &id).await.map_err(err)?;
    }
    tx.commit().await.map_err(err)
}

pub(crate) fn staff_keyboard(id: &str, hours: u32) -> Keyboard {
    vec![
        vec![button("پرداخت الف تأیید شد", format!("pc:a:{id}")), button("پرداخت ب تأیید شد", format!("pc:b:{id}"))],
        vec![button(format!("تمدید {} ساعت", matchmaking_core::localize_digits(Locale::Fa, &hours.to_string())), format!("pc:e:{id}")), button("مشاهده گفتگو", format!("pc:t:{id}"))],
    ]
}

pub(crate) async fn staff_action(pool: &SqlitePool, staff: i64, actor: Actor, id: &str, action: &str) -> Result<Vec<Reply>, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    let summary = match action {
        "t" => {
            let rows: Vec<(String, String, Option<String>, bool, String)> = sqlx::query_as(
                "SELECT CASE WHEN m.profile_a=p.from_profile THEN 'الف' ELSE 'ب' END,p.kind,p.text,p.blocked,p.created_at
                 FROM mm_match_chat_messages p JOIN mm_matches m ON m.id=p.match_id WHERE p.match_id=? ORDER BY p.id")
                .bind(id).fetch_all(&mut *tx).await.map_err(err)?;
            let mut transcript = String::from("گفتگوی معرفی\n");
            for (side, kind, content, blocked, at) in rows {
                transcript.push_str(&format!("{at} | {side} | {kind}{}: {}\n", if blocked { " (مسدود)" } else { "" }, content.as_deref().unwrap_or("")));
            }
            sqlx::query("SELECT match_id FROM mm_match_chats WHERE match_id=?").bind(id).fetch_one(&mut *tx).await.map_err(err)?;
            audit(&mut tx, actor, staff, id, "chat_transcript").await.map_err(err)?;
            tx.commit().await.map_err(err)?;
            return Ok(vec![Reply::Document { chat_id: staff, bytes: transcript.into_bytes(), filename: "transcript.txt".into(), caption: "گفتگوی معرفی".into() }]);
        }
        "e" => {
            let hours = hours(&mut tx).await.map_err(err)?;
            let result = sqlx::query("UPDATE mm_match_chats SET window_until=max(window_until,?)+?, status='open', extended_count=extended_count+1
                WHERE match_id=? AND status IN ('open','awaiting_payment') AND EXISTS (SELECT 1 FROM mm_matches WHERE id=? AND status='both_interested')")
                .bind(Utc::now().timestamp()).bind(i64::from(hours) * 3600).bind(id).bind(id).execute(&mut *tx).await.map_err(err)?;
            if result.rows_affected() == 0 { return Ok(vec![Reply::text(staff, "این گفتگو قابل تمدید نیست.")]); }
            let sides: (String, String) = sqlx::query_as("SELECT profile_a,profile_b FROM mm_matches WHERE id=?").bind(id).fetch_one(&mut *tx).await.map_err(err)?;
            for side in [&sides.0, &sides.1] {
                let language: Option<String> = sqlx::query_scalar("SELECT language FROM mm_telegram_links WHERE profile_id=?")
                    .bind(side).fetch_optional(&mut *tx).await.map_err(err)?;
                let loc = language.as_deref().and_then(Locale::parse).unwrap_or(Locale::Fa);
                let text = match loc {
                    Locale::En => format!("The chat was extended by {hours} hours."),
                    Locale::Fa => format!("زمان گفتگو {} ساعت تمدید شد.", localize_digits(loc, &hours.to_string())),
                };
                repo::enqueue_on_as(&mut tx, Actor::System, side, "chat_extended", &text, Some(&keyboard(id, true, loc)), Some(id)).await.map_err(err)?;
            }
            "زمان گفتگو تمدید شد."
        }
        "a" | "b" => {
            let statement = if action == "a" {
                "UPDATE mm_match_chats SET a_paid_at=?,a_paid_by=? WHERE match_id=? AND status='awaiting_payment' AND a_paid_at IS NULL"
            } else {
                "UPDATE mm_match_chats SET b_paid_at=?,b_paid_by=? WHERE match_id=? AND status='awaiting_payment' AND b_paid_at IS NULL"
            };
            let result = sqlx::query(statement).bind(Utc::now().to_rfc3339()).bind(staff).bind(id).execute(&mut *tx).await.map_err(err)?;
            let paid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM mm_match_chats WHERE match_id=? AND status='awaiting_payment' AND a_paid_at IS NOT NULL AND b_paid_at IS NOT NULL)")
                .bind(id).fetch_one(&mut *tx).await.map_err(err)?;
            if paid && share(&mut tx, id).await.map_err(err)? {
                "اطلاعات تماس در صف ارسال قرار گرفت."
            } else if paid {
                "هر دو پرداخت ثبت شده‌اند. برای ارسال اطلاعات تماس، هر دو حساب باید فعال، متصل و دارای رضایت باشند. پس از بررسی، دوباره این دکمه را بزنید."
            } else if result.rows_affected() > 0 {
                "پرداخت ثبت شد."
            } else {
                "در حال حاضر پرداخت جدیدی قابل ثبت نیست."
            }
        }
        _ => return Ok(vec![]),
    };
    let audit_action = match action { "a" => "chat_pay_a", "b" => "chat_pay_b", _ => "chat_extend" };
    audit(&mut tx, actor, staff, id, audit_action).await.map_err(err)?;
    tx.commit().await.map_err(err)?;
    Ok(vec![Reply::text(staff, summary)])
}

async fn audit(conn: &mut SqliteConnection, actor: Actor, staff: i64, id: &str, action: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO mm_audit_log (org_id,actor,action,entity,entity_id,staff_chat_id,at) VALUES ('default',?,?,'match',?,?,?)")
        .bind(actor.as_text()).bind(action).bind(id).bind(staff).bind(Utc::now().to_rfc3339()).execute(conn).await?;
    Ok(())
}

async fn share(conn: &mut SqliteConnection, id: &str) -> Result<bool, sqlx::Error> {
    let sides: Vec<(String, i64, Option<String>, String)> = sqlx::query_as(
        "SELECT l.profile_id,l.chat_id,l.username,l.language FROM mm_matches m
         JOIN mm_telegram_links l ON l.profile_id IN (m.profile_a,m.profile_b)
         JOIN mm_profiles p ON p.id=l.profile_id
         WHERE m.id=? AND m.status='both_interested' AND m.hidden=0 AND m.hold_reason IS NULL
            AND p.status='active' AND l.consented_at IS NOT NULL AND l.consent_version=?")
        .bind(id).bind(repo::CONSENT_VERSION).fetch_all(&mut *conn).await?;
    if sides.len() != 2 { return Ok(false); }
    let mut missing_username = false;
    for (mine, other) in [(&sides[0], &sides[1]), (&sides[1], &sides[0])] {
        let loc = Locale::parse_or_default(&mine.3);
        let name = other.2.as_deref().map(|name| name.trim_start_matches('@'))
            .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
        missing_username |= name.is_none();
        let username = name.map(|name| format!("@{name}\n")).unwrap_or_default();
        let text = format!("{username}<a href=\"tg://user?id={}\">{}</a>", other.1, loc.pick("Open Telegram profile", "باز کردن پروفایل تلگرام"));
        repo::enqueue_on_as(conn, Actor::System, &mine.0, "chat_contacts", &text, None, Some(id)).await?;
        let keyboard = engine::outcome_keyboard(loc, id);
        repo::enqueue_on_as(conn, Actor::System, &mine.0, "match_outcome", &render::outcome_prompt_text(loc), Some(&keyboard), Some(id)).await?;
    }
    if missing_username { inbox(conn, "contact_link_only", id).await?; }
    sqlx::query("UPDATE mm_match_chats SET status='shared' WHERE match_id=?").bind(id).execute(&mut *conn).await?;
    MatchRepo::record_transition_on(conn, Actor::System, id, MatchStatus::BothInterested, MatchStatus::ContactExchanged, None, None, Some("both payments confirmed")).await?;
    Ok(true)
}
