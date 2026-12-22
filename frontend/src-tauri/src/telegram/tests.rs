//! Conversation-level tests: real updates go through the engine against an in-memory database, with a test
//! double in place of Telegram. Nothing here needs a network.

use super::api::{BotInfo, FileInfo, HttpTelegramApi, TelegramApi, TgError};
use super::engine::{handle_update, handle_update_with_store};
use super::notify;
use super::repo;
use super::types::{Keyboard, Reply, Update};
use super::worker::{download_pending_photos, flush_outbox, send_farewells, RunGuard, RuntimeStatus, TelegramRuntime, MAX_ATTEMPTS, MAX_PHOTO_ATTEMPTS};
use crate::mm::photo_repo::{PhotoRepo, PhotoRow, PhotoStore};
use crate::mm::match_repo::MatchRepo;
use crate::mm::repository::MmRepository;
use async_trait::async_trait;
use matchmaking_core::{ConditionOp, Interest, Locale, MatchStatus, Profile, Provenance, Value};
use serde_json::json;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

async fn test_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

fn txt(s: &str) -> Value {
    Value::Text(s.into())
}

async fn make_profile(pool: &SqlitePool, id: &str, fields: &[(&str, Value)]) {
    let mut p = Profile::new(id);
    if matches!(id, "pa" | "pb") {
        p.set("gender", txt(if id == "pa" { "female" } else { "male" }), Provenance::Matchmaker);
    }
    for (k, v) in fields {
        p.set(k, v.clone(), Provenance::Matchmaker);
    }
    MmRepository::insert_profile(pool, &p).await.unwrap();
}

fn msg(chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({"update_id": 1, "message": {"message_id": 10, "from": {"id": chat, "is_bot": false, "username": "test_user"}, "chat": {"id": chat, "type": "private"}, "text": text}})).unwrap()
}

fn tap(chat: i64, data: &str) -> Update {
    serde_json::from_value(json!({"update_id": 2, "callback_query": {"id": "cb1", "from": {"id": chat, "is_bot": false}, "data": data,
        "message": {"message_id": 77, "chat": {"id": chat, "type": "private"}, "text": "x"}}})).unwrap()
}

/// One photo, as Telegram sends it: two sizes, smallest first.
fn photo(chat: i64, file_id: &str, group: Option<&str>) -> Update {
    serde_json::from_value(json!({"update_id": 3, "message": {"message_id": 20, "from": {"id": chat, "is_bot": false, "username": "test_user"},
        "chat": {"id": chat, "type": "private"}, "media_group_id": group, "caption": "this caption must be ignored",
        "photo": [{"file_id": format!("{file_id}-small"), "width": 90, "height": 90, "file_size": 900},
                  {"file_id": file_id, "width": 800, "height": 800, "file_size": 90_000}]}})).unwrap()
}

fn document(chat: i64, name: &str, mime: &str, size: i64) -> Update {
    serde_json::from_value(json!({"update_id": 4, "message": {"message_id": 21, "from": {"id": chat, "is_bot": false, "username": "test_user"},
        "chat": {"id": chat, "type": "private"},
        "document": {"file_id": format!("doc-{name}"), "file_name": name, "mime_type": mime, "file_size": size}}})).unwrap()
}

async fn say(pool: &SqlitePool, chat: i64, text: &str) -> Vec<Reply> {
    let replies = handle_update(pool, msg(chat, text)).await.unwrap();
    assert_reply_payloads(&replies);
    replies
}

async fn press(pool: &SqlitePool, chat: i64, data: &str) -> Vec<Reply> {
    handle_update(pool, tap(chat, data)).await.unwrap()
}

pub(crate) fn assert_keyboard_budget(keyboard: &Keyboard) {
    for button in keyboard.iter().flatten() {
        assert!((1..=64).contains(&button.callback_data.len()), "callback exceeds byte budget: {button:?}");
    }
}

pub(crate) fn assert_reply_payloads(replies: &[Reply]) {
    for reply in replies {
        let (text, keyboard) = match reply {
            Reply::Send { text, keyboard, .. }
            | Reply::Edit { text, keyboard, .. }
            | Reply::Receipt { text, keyboard, .. }
            | Reply::BatchReceipt { text, keyboard, .. }
            | Reply::JobStatus { text, keyboard, .. } => (Some(text), keyboard.as_ref()),
            Reply::Menu { text, keyboard, .. }
            | Reply::RelayText { text, keyboard, .. }
            | Reply::RelayMedia { caption: text, keyboard, .. } => (Some(text), Some(keyboard)),
            Reply::RemoveKeyboard { text, .. } | Reply::ReplyKeyboard { text, .. }
            | Reply::Document { caption: text, .. }
            | Reply::PhotoAck { text, .. }
            | Reply::CandidateJobStatus { text, .. }
            | Reply::Ephemeral { text, .. } => (Some(text), None),
            Reply::AnswerCallback { text, .. } => (text.as_ref(), None),
            Reply::EditMarkup { keyboard, .. } => (None, keyboard.as_ref()),
            Reply::Delete { .. } | Reply::SendPhotos { .. } => (None, None),
        };
        if let Some(text) = text {
            assert!(!text.trim().is_empty(), "empty text in {reply:?}");
        }
        if let Some(keyboard) = keyboard {
            assert_keyboard_budget(keyboard);
        }
    }
}

/// All visible text of a set of replies (messages and toasts).
fn texts(replies: &[Reply]) -> String {
    replies
        .iter()
        .filter_map(|r| match r {
            Reply::Send { text, .. } => Some(text.clone()),
            Reply::Menu { text, .. } | Reply::RemoveKeyboard { text, .. } => Some(text.clone()),
            Reply::AnswerCallback { text: Some(t), .. } => Some(t.clone()),
            Reply::PhotoAck { text, .. } => Some(text.clone()),
            Reply::BatchReceipt { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn first_keyboard(replies: &[Reply]) -> Option<Keyboard> {
    replies.iter().find_map(|r| match r {
        Reply::Send { keyboard: Some(k), .. } | Reply::Menu { keyboard: k, .. } => Some(k.clone()),
        _ => None,
    })
}

/// Link a profile to a chat through the real invitation + consent steps.
async fn link(pool: &SqlitePool, profile: &str, chat: i64) {
    let invite = repo::create_invite(pool, profile).await.unwrap();
    let r = say(pool, chat, &format!("/start {}", invite.code)).await;
    assert!(texts(&r).contains("Do you agree"), "{}", texts(&r));
    press(pool, chat, "consent:y").await;
    assert!(repo::link_by_chat(pool, chat).await.unwrap().unwrap().consented);
}

// ------------------------------------------------------------------ linking, consent, privacy

#[tokio::test]
async fn unlinked_chats_get_nothing_and_groups_bots_are_ignored() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi"))]).await;
    let start = start_onboarding(&pool, 500).await;
    assert_eq!(challenge_nonce(&start).len(), 32);
    assert!(repo::link_by_chat(&pool, 500).await.unwrap().is_none());
    for t in ["/profile", "/matches", "hello", "/edit"] {
        let r = texts(&say(&pool, 500, t).await);
        assert!(r.contains("invitation from your matchmaker"), "{t}: {r}");
        assert!(!r.contains("Sara"));
    }
    assert!(texts(&say(&pool, 500, "/help").await).contains("How this works"));
    // groups and bots are ignored entirely
    let group: Update = serde_json::from_value(json!({"update_id": 3, "message": {"message_id": 1, "from": {"id": 5, "is_bot": false}, "chat": {"id": -100, "type": "group"}, "text": "/start"}})).unwrap();
    assert!(handle_update(&pool, group).await.unwrap().is_empty());
    let bot: Update = serde_json::from_value(json!({"update_id": 3, "message": {"message_id": 1, "from": {"id": 6, "is_bot": true}, "chat": {"id": 6, "type": "private"}, "text": "/start"}})).unwrap();
    assert!(handle_update(&pool, bot).await.unwrap().is_empty());
    // a button pressed in an unlinked chat does nothing
    assert!(texts(&press(&pool, 500, "intro:y:whatever").await).contains("متصل نیست"));
}

#[tokio::test]
async fn invitation_consent_and_single_use() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi")), ("religion", txt("Secretive"))]).await;
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    assert_eq!(invite.code.len(), 10);
    // only a hash is stored
    let stored: String = sqlx::query_scalar("SELECT code_hash FROM mm_telegram_invites").fetch_one(&pool).await.unwrap();
    assert_ne!(stored, invite.code);
    assert_eq!(stored.len(), 64);

    // lowercase and dashes are tolerated
    let sloppy = format!("{}-{}", &invite.code[..5].to_lowercase(), &invite.code[5..]);
    let r = say(&pool, 100, &format!("/start {sloppy}")).await;
    assert!(texts(&r).contains("Please note:"));
    let kb = first_keyboard(&r).unwrap();
    assert_eq!(kb[0][0].callback_data, "consent:y");

    // until the person agrees nothing else works and nothing is shown
    for t in ["/profile", "/matches", "hello"] {
        let r = say(&pool, 100, t).await;
        assert!(texts(&r).contains("Do you agree"), "{t}");
        assert!(!texts(&r).contains("Sara"));
    }
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none());

    // the same code cannot be used by someone else
    let r = say(&pool, 200, &format!("/start {}", invite.code)).await;
    assert!(texts(&r).contains("not valid or has expired"));

    let r = press(&pool, 100, "consent:y").await;
    assert!(texts(&r).contains("Welcome, there"));
    assert!(r.iter().any(|x| matches!(x, Reply::EditMarkup { keyboard: None, message_id: 77, .. })), "buttons are removed");
    let l = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    assert!(l.consented && l.notifications_enabled);
    assert_eq!(l.profile_id, "p1");
    assert!(menu_keyboard(&press(&pool, 100, "consent:y").await).is_some());
    // a second chat cannot claim the same profile with a new invitation either
    let again = repo::create_invite(&pool, "p1").await.unwrap();
    assert!(texts(&say(&pool, 300, &format!("/start {}", again.code)).await).contains("already linked"));
}

#[tokio::test]
async fn declining_the_notice_unlinks() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    say(&pool, 100, &format!("/start {}", invite.code)).await;
    let r = press(&pool, 100, "consent:n").await;
    assert!(texts(&r).contains("unlinked this chat"));
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
    // /stop during the notice also unlinks
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    say(&pool, 100, &format!("/start {}", invite.code)).await;
    say(&pool, 100, "/stop").await;
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
}

#[tokio::test]
async fn guessing_is_limited_expired_and_revoked_codes_fail() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    let real = repo::create_invite(&pool, "p1").await.unwrap();
    for i in 0..5 {
        let r = texts(&say(&pool, 100, &format!("/start WRONGCODE{i}")).await);
        assert!(r.contains("not valid"), "{r}");
    }
    // after five failures even the right code is refused from that chat
    assert!(texts(&say(&pool, 100, &format!("/start {}", real.code)).await).contains("Too many attempts"));
    // another chat is unaffected
    assert!(texts(&say(&pool, 101, &format!("/start {}", real.code)).await).contains("Please note:"));

    // expired
    make_profile(&pool, "p2", &[]).await;
    let old = repo::create_invite(&pool, "p2").await.unwrap();
    sqlx::query("UPDATE mm_telegram_invites SET expires_at = ? WHERE profile_id = 'p2'").bind("2000-01-01T00:00:00+00:00").execute(&pool).await.unwrap();
    assert!(texts(&say(&pool, 102, &format!("/start {}", old.code)).await).contains("not valid or has expired"));
    // a newer invitation revokes the previous one
    make_profile(&pool, "p3", &[]).await;
    let first = repo::create_invite(&pool, "p3").await.unwrap();
    let second = repo::create_invite(&pool, "p3").await.unwrap();
    assert!(texts(&say(&pool, 103, &format!("/start {}", first.code)).await).contains("not valid"));
    assert!(texts(&say(&pool, 104, &format!("/start {}", second.code)).await).contains("Please note:"));
}

#[tokio::test]
async fn profile_view_hides_only_identity_fields_and_scores() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi")), ("age", Value::Num(29.0)), ("city", txt("Shiraz")), ("religion", txt("TopSecretFaith")), ("health_notes", txt("TopSecretDiagnosis")), ("phone", txt("+989000000"))]).await;
    link(&pool, "p1", 100).await;
    let r = texts(&say(&pool, 100, "/profile").await);
    assert!(r.contains("Age: 29") && r.contains("Current city: Shiraz"), "{r}");
    assert!(r.contains("TopSecretFaith") && r.contains("TopSecretDiagnosis"), "non-sensitive fields are shown now: {r}");
    assert!(!r.contains("+989") && !r.contains("Karimi"), "identity fields stay hidden: {r}");
    assert!(r.contains("Still needed"), "missing required fields are listed");
}

// ------------------------------------------------------------------ editing and preferences

#[tokio::test]
async fn editing_walks_through_missing_fields() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    let r = say(&pool, 100, "/edit").await;
    assert!(texts(&r).contains("Which section would you like to edit?"), "{}", texts(&r));
    let kb = first_keyboard(&r).unwrap();
    let sections: Vec<&str> = kb.iter().flatten().filter_map(|b| b.callback_data.strip_prefix("edit:sec:")).collect();
    assert_eq!(sections, vec!["0", "1", "2", "3", "4", "5"], "the picker offers exactly six sections");

    // Reopening the religion/lifestyle section re-asks its fields; a choice change is stored with display labels.
    let r = press(&pool, 100, "edit:sec:4").await;
    assert!(texts(&r).contains("Religion"), "{}", texts(&r));
    say(&pool, 100, "Islam").await;
    let r = press(&pool, 100, "edit:c:1").await; // religiosity = moderate
    assert!(texts(&r).contains("Smoking"), "{}", texts(&r));
    let r = press(&pool, 100, "edit:c:2").await; // smoking = regularly
    let text = texts(&r);
    assert!(text.contains("Health information"), "the next question follows: {text}");
    assert!(!text.contains("✓"), "answers are no longer echoed: {text}");
    let p = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(p.profile.get("smoking"), Some(&txt("regularly")));
}

#[tokio::test]
async fn answers_cannot_overwrite_what_the_matchmaker_set_and_skip_works() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara")), ("gender", txt("female")), ("city", txt("Shiraz"))]).await;
    link(&pool, "p1", 100).await;
    say(&pool, 100, "/edit").await;
    press(&pool, 100, "edit:sec:0").await; // re-asks the identity section
    press(&pool, 100, "edit:skip").await;
    let p = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert!(p.profile.get("full_name").is_some(), "skipping leaves the matchmaker's value in place");
    // Change a matchmaker-set field: refused, value kept.
    press(&pool, 100, "edit:f:city").await;
    let r = say(&pool, 100, "Tehran").await;
    assert!(texts(&r).contains("only they can change it"), "{}", texts(&r));
    let p = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(p.profile.get("city"), Some(&txt("Shiraz")));
    assert_eq!(p.profile.fields["city"].source, Provenance::Matchmaker);
}

#[tokio::test]
async fn preferences_can_be_added_listed_and_removed() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    assert!(texts(&say(&pool, 100, "/preferences").await).contains("Nothing set yet"));

    // choice field: smoking in [never, occasionally], deal-breaker wording via "Must have"
    let r = press(&pool, 100, "pref:add").await;
    assert!(first_keyboard(&r).unwrap().iter().flatten().any(|b| b.callback_data == "pref:f:smoking"));
    press(&pool, 100, "pref:f:smoking").await;
    press(&pool, 100, "pref:m:0").await; // never
    let r = press(&pool, 100, "pref:m:1").await; // occasionally
    assert!(r.iter().any(|x| matches!(x, Reply::EditMarkup { message_id: 77, keyboard: Some(_), .. })), "buttons are redrawn on the tapped message");
    let refusal = press(&pool, 100, "pref:s:required").await;
    assert!(menu_keyboard(&refusal).unwrap().iter().flatten().any(|button| button.callback_data == "home:prefs"));
    press(&pool, 100, "pref:done").await;
    let r = press(&pool, 100, "pref:s:required").await;
    assert!(texts(&r).contains("Smoking is never or occasionally (must have)"), "{}", texts(&r));

    // number field: age at least 25, no upper limit
    press(&pool, 100, "pref:add").await;
    let low = press(&pool, 100, "pref:f:age").await;
    let cancel = first_keyboard(&low).unwrap().into_iter().flatten()
        .find(|button| button.callback_data.starts_with("pref:cancel:")).unwrap().callback_data;
    press(&pool, 100, &cancel).await;
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none());
    press(&pool, 100, "pref:add").await;
    press(&pool, 100, "pref:f:age").await;
    assert!(texts(&say(&pool, 100, "banana").await).contains("Enter a number"));
    let high = say(&pool, 100, "25").await;
    let skip = first_keyboard(&high).unwrap().into_iter().flatten()
        .find(|button| button.callback_data.starts_with("pref:skip:")).unwrap().callback_data;
    let r = press(&pool, 100, &skip).await;
    assert!(first_keyboard(&r).is_some());
    let repeated = press(&pool, 100, &skip).await;
    assert_eq!(repeated.iter().filter(|reply| matches!(reply, Reply::AnswerCallback { .. })).count(), 1);
    let r = press(&pool, 100, "pref:s:preferred").await;
    assert!(texts(&r).contains("Age is at least 25 (preferred)"), "{}", texts(&r));

    let prefs = MmRepository::get_preferences(&pool, "p1").await.unwrap();
    assert_eq!(prefs.len(), 2);
    assert!(prefs[0].condition.op == ConditionOp::In && prefs[1].condition.op == ConditionOp::Ge);

    let r = say(&pool, 100, "/preferences").await;
    assert!(texts(&r).contains("1. Smoking") && texts(&r).contains("2. Age"));
    let kb = first_keyboard(&r).unwrap();
    let del = kb.iter().flatten().find(|b| b.text == "Remove 1").unwrap().callback_data.clone();
    let r = press(&pool, 100, &del).await;
    assert!(!texts(&r).contains("Smoking"));
    assert_eq!(MmRepository::get_preferences(&pool, "p1").await.unwrap().len(), 1);
    assert!(texts(&press(&pool, 100, &del).await).contains("preference question is no longer open"));
    let undo = r.iter().filter_map(|reply| first_keyboard(std::slice::from_ref(reply)))
        .flatten().flatten().find(|button| button.callback_data.starts_with("undo:")).unwrap().callback_data;
    assert!(texts(&press(&pool, 100, &undo).await).contains("Preference restored"));
    assert_eq!(MmRepository::get_preferences(&pool, "p1").await.unwrap()[0].id, prefs[0].id);
    // the matchmaker's engine reads exactly what the person entered
    assert!(matchmaking_core::validate_preference(&MmRepository::get_preferences(&pool, "p1").await.unwrap()[0], &MmRepository::registry(&pool).await.unwrap()).is_ok());
}

// ------------------------------------------------------------------ introductions

async fn new_match(pool: &SqlitePool, a: &str, b: &str) -> String {
    let card = json!({"eligible": true, "ranking_score": 70.0});
    let set_id = MmRepository::create_rule_set(pool, &format!("rs-{a}-{b}"), "", &matchmaking_core::default_ruleset(), None).await.unwrap();
    MatchRepo::create(pool, a, b, None, &set_id, 1, None, None, MatchStatus::Approved, &card).await.unwrap()
}

/// What the matchmaker's "Propose introduction" does, minus the Tauri wrapper.
async fn propose(pool: &SqlitePool, id: &str) {
    MatchRepo::record_transition(pool, id, MatchStatus::Approved, MatchStatus::IntroductionProposed, None, None, None).await.unwrap();
    notify::after_status_change(pool, id, MatchStatus::Approved, MatchStatus::IntroductionProposed).await;
}

async fn outbox(pool: &SqlitePool, profile: &str) -> Vec<repo::OutboxRow> {
    repo::outbox_for_profile(pool, profile, 50).await.unwrap().into_iter().rev().collect()
}

#[tokio::test]
async fn gender_edit_blocks_replies_and_cancels_queued_introductions() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    let mut edited = MmRepository::get_profile(&pool, "pb").await.unwrap().unwrap().profile;
    assert!(edited.set("gender", txt("female"), Provenance::Matchmaker));
    MmRepository::update_profile_data(&pool, &edited).await.unwrap();
    assert!(texts(&press(&pool, 100, &format!("intro:y:{id}")).await).contains("no longer available"));
    assert!(crate::mm::match_commands::set_response_inner(&pool, &id, "a", Interest::Interested, Locale::En).await.is_err());
    let dir = tempfile::tempdir().unwrap();
    let stats = flush_outbox(&pool, &MockApi::default(), &PhotoStore::new(dir.path().to_path_buf())).await.unwrap();
    assert_eq!(stats.cancelled, 2);
    assert_eq!(stats.sent, 0);
}

#[tokio::test]
async fn introduction_flow_both_say_yes() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara Karimi")), ("age", Value::Num(29.0)), ("city", txt("Shiraz")), ("religion", txt("PrivateFaith")), ("health_notes", txt("PrivateHealth")), ("phone", txt("+989111")), ("telegram_username", txt("sara_k"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali Rezaei")), ("age", Value::Num(33.0)), ("city", txt("Shiraz")), ("occupation", txt("Doctor"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;

    let a_msgs = outbox(&pool, "pa").await;
    let b_msgs = outbox(&pool, "pb").await;
    assert_eq!(a_msgs.len(), 1);
    assert_eq!(b_msgs.len(), 1);
    // pa is introduced to "Someone", pb to "Someone": anonymous titles and shared facts only
    assert!(a_msgs[0].text.contains("Someone") && a_msgs[0].text.contains("Doctor") && a_msgs[0].text.contains("33"));
    assert!(b_msgs[0].text.contains("Someone") && b_msgs[0].text.contains("Shiraz") && b_msgs[0].text.contains("29"));
    for t in [&a_msgs[0].text, &b_msgs[0].text] {
        for secret in ["Karimi", "Rezaei", "PrivateFaith", "PrivateHealth", "+989111", "sara_k"] {
            assert!(!t.contains(secret), "introduction leaked {secret}: {t}");
        }
    }
    assert_eq!(a_msgs[0].keyboard.as_ref().unwrap()[0][0].callback_data, format!("intro:y:{m}"));

    // /matches shows only what a person may know
    let r = texts(&say(&pool, 100, "/matches").await);
    assert!(r.contains("1. Someone - Waiting for your answer"), "{r}");
    assert!(!r.contains("Doctor"), "the list does not repeat the card");
    let r = texts(&say(&pool, 100, "/match 1").await);
    assert!(r.contains("Doctor") && r.contains("Would you like to be introduced"));

    // pa says yes: still waiting for Ali; the match has not moved
    let r = press(&pool, 100, &format!("intro:y:{m}")).await;
    assert!(texts(&r).contains("I will let you know when Someone has answered"), "{}", texts(&r));
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::IntroductionProposed);
    assert!(texts(&press(&pool, 100, &format!("intro:y:{m}")).await).contains("no longer available"));
    assert!(texts(&say(&pool, 100, "/matches").await).contains("Waiting for Someone to answer"));

    // pb says yes: both interested, both told through the outbox, without contact details
    let r = press(&pool, 200, &format!("intro:y:{m}")).await;
    assert!(!texts(&r).contains("will let you know"), "no duplicate chatter");
    let row = MatchRepo::get(&pool, &m).await.unwrap().unwrap();
    assert_eq!(row.status, MatchStatus::BothInterested);
    for who in ["pa", "pb"] {
        let msgs = outbox(&pool, who).await;
        let good = msgs.iter().find(|r| r.kind == "both_interested").expect("both-interested notice");
        assert!(good.text.contains("anonymously") && !good.text.contains("+989") && !good.text.contains("sara_k"));
    }
    // a person may still change their mind before contact is exchanged: that ends the introduction, neutrally for the other
    let r = press(&pool, 100, &format!("intro:n:{m}")).await;
    assert!(texts(&r).contains("Decline this introduction?"));
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::BothInterested);
    let r = press(&pool, 100, &format!("cf:d:{m}:both_interested")).await;
    assert!(texts(&r).contains("noted that you are not interested"));
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::Declined);
    let note = outbox(&pool, "pb").await.into_iter().find(|r| r.kind == "not_going_ahead").expect("neutral notice for the other person");
    assert!(!note.text.contains("Sara"));
    // once the introduction is over, buttons do nothing more
    assert!(texts(&press(&pool, 200, &format!("intro:n:{m}")).await).contains("no longer available"));
}

#[tokio::test]
async fn a_decline_is_neutral_and_private() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;
    let r = press(&pool, 200, &format!("intro:n:{m}")).await;
    assert!(texts(&r).contains("Decline this introduction?"));
    let r = press(&pool, 200, &format!("cf:d:{m}:introduction_proposed")).await;
    assert!(texts(&r).contains("noted that you are not interested"));
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::Declined);
    let a = outbox(&pool, "pa").await;
    let note = a.iter().find(|r| r.kind == "not_going_ahead").expect("neutral notice for the other person");
    assert!(!note.text.contains("Ali") && !note.text.to_lowercase().contains("declin") && !note.text.to_lowercase().contains("not interested"), "{}", note.text);
    // the person who declined gets no further message
    assert!(outbox(&pool, "pb").await.iter().all(|r| r.kind != "not_going_ahead"));
    assert!(texts(&say(&pool, 200, "/matches").await).contains("No introductions"));
}

#[tokio::test]
async fn buttons_are_checked_against_the_database() {
    let pool = test_pool().await;
    for (id, name) in [("pa", "Sara"), ("pb", "Ali"), ("pc", "Mina")] {
        make_profile(&pool, id, &[("full_name", txt(name))]).await;
    }
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    link(&pool, "pc", 300).await;
    let m = new_match(&pool, "pa", "pb").await;
    // before the introduction is proposed nobody can answer, and the pair is invisible
    assert!(texts(&press(&pool, 100, &format!("intro:y:{m}")).await).contains("no longer available"));
    assert!(texts(&say(&pool, 100, "/matches").await).contains("No introductions"));
    propose(&pool, &m).await;
    // an outsider pressing someone else's button learns nothing and changes nothing
    let r = press(&pool, 300, &format!("intro:y:{m}")).await;
    assert!(texts(&r).contains("no longer valid"));
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().a_response, Interest::Unknown);
    // malformed and unknown data is harmless
    for data in ["intro:y", "intro:maybe:xyz", "intro:y:does-not-exist", "match:open:nope", "bogus:1", "", "pref:s:required", "edit:c:0"] {
        let r = press(&pool, 100, data).await;
        assert!(!texts(&r).is_empty(), "{data} gets a polite answer");
    }
    // a profile with no link cannot be reached by a stale button
    repo::delete_link(&pool, "pb").await.unwrap();
    assert!(texts(&press(&pool, 200, &format!("intro:y:{m}")).await).contains("متصل نیست"));
}

#[tokio::test]
async fn unreachable_people_are_skipped() {
    let pool = test_pool().await;
    for (id, name) in [("pa", "Sara"), ("pb", "Ali")] {
        make_profile(&pool, id, &[("full_name", txt(name))]).await;
    }
    link(&pool, "pa", 100).await;
    // pb is not on Telegram; pa switches notifications off
    say(&pool, 100, "/stop").await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;
    assert!(outbox(&pool, "pa").await.is_empty() && outbox(&pool, "pb").await.is_empty());
    let row = MatchRepo::get(&pool, &m).await.unwrap().unwrap();
    assert_eq!(notify::reachable_sides(&pool, &row).await.unwrap(), (false, false));
    say(&pool, 100, "/resume").await;
    assert_eq!(notify::reachable_sides(&pool, &row).await.unwrap(), (true, false));
    // /match still works, so a person who turned notifications off can look
    assert!(texts(&say(&pool, 100, "/matches").await).contains("1. Someone"));
}

#[tokio::test]
async fn withdrawn_introductions_are_announced_neutrally() {
    let pool = test_pool().await;
    for (id, name) in [("pa", "Sara"), ("pb", "Ali")] {
        make_profile(&pool, id, &[("full_name", txt(name))]).await;
    }
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;
    MatchRepo::record_transition(&pool, &m, MatchStatus::IntroductionProposed, MatchStatus::Rejected, None, None, Some("internal reason")).await.unwrap();
    notify::after_status_change(&pool, &m, MatchStatus::IntroductionProposed, MatchStatus::Rejected).await;
    for who in ["pa", "pb"] {
        let w = outbox(&pool, who).await.into_iter().find(|r| r.kind == "withdrawn").expect("withdrawal notice");
        assert!(!w.text.contains("internal reason"));
    }
}

#[tokio::test]
async fn rejecting_a_pair_that_was_never_introduced_tells_nobody() {
    let pool = test_pool().await;
    for (id, name) in [("pa", "Sara"), ("pb", "Ali")] {
        make_profile(&pool, id, &[("full_name", txt(name))]).await;
    }
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let m = new_match(&pool, "pa", "pb").await;
    MatchRepo::record_transition(&pool, &m, MatchStatus::Approved, MatchStatus::Rejected, None, None, None).await.unwrap();
    notify::after_status_change(&pool, &m, MatchStatus::Approved, MatchStatus::Rejected).await;
    assert!(outbox(&pool, "pa").await.is_empty() && outbox(&pool, "pb").await.is_empty());
}

// ------------------------------------------------------------------ messages, settings, requests

#[tokio::test]
async fn free_text_reaches_the_matchmaker_and_settings_work() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    let picker = say(&pool, 100, "Can we talk on Friday?").await;
    assert!(texts(&picker).contains("Who should receive this message?"));
    let r = press(&pool, 100, "talk:mm").await;
    assert!(texts(&r).contains("Sent to your matchmaker"));
    assert_eq!(repo::unread_counts(&pool).await.unwrap().get("p1"), Some(&1));
    let msgs = repo::messages(&pool, "p1", 10).await.unwrap();
    assert_eq!(msgs[0].text, "Can we talk on Friday?");
    assert_eq!(msgs[0].direction, "in");
    repo::mark_read(&pool, "p1").await.unwrap();
    assert!(repo::unread_counts(&pool).await.unwrap().is_empty());
    // over-long and non-text messages are refused politely
    assert!(texts(&say(&pool, 100, &"x".repeat(2500)).await).contains("too long"));
    let photo: Update = serde_json::from_value(json!({"update_id": 5, "message": {"message_id": 1, "from": {"id": 100, "is_bot": false}, "chat": {"id": 100, "type": "private"}}})).unwrap();
    assert!(texts(&handle_update(&pool, photo).await.unwrap()).contains("Type your message"));
    // settings toggle
    let r = press(&pool, 100, "set:n:off").await;
    assert!(texts(&r).contains("Notifications: off"));
    assert!(!repo::link_by_chat(&pool, 100).await.unwrap().unwrap().notifications_enabled);
    // /cancel and unknown commands
    assert!(texts(&say(&pool, 100, "/cancel").await).contains("Canceled."));
    assert!(texts(&say(&pool, 100, "/dance").await).contains("command isn’t recognized"));
    // a reply to an information request keeps its match
    repo::set_state(&pool, 100, &json!({"flow": "reply", "match_id": "m-1"})).await.unwrap();
    say(&pool, 100, "I studied at Shiraz University").await;
    let msgs = repo::messages(&pool, "p1", 10).await.unwrap();
    assert_eq!(msgs[0].match_id.as_deref(), Some("m-1"));
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none());
}

#[tokio::test]
async fn agent_inbound_reply_triggers_only_with_an_open_gate_and_a_built_step() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{AutonomyPolicy, Level};
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    // L0 keeps the message with the matchmaker and never queues it for the agent.
    press(&pool, 100, "talk:mm").await;
    assert!(texts(&say(&pool, 100, "Hello there").await).contains("Sent to your matchmaker"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_agent_inbound")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    // With a built reply step and an open local gate, the same free text is queued exactly once.
    save_config(&pool, &AiConfig { provider: "ollama".into(), model: "scripted".into(), base_url: "http://localhost:11434".into(), local_include_sensitive: false }).await.unwrap();
    AutonomyRepo::save_policy(&pool, &AutonomyPolicy::preset(Level::L2Supervised))
        .await
        .unwrap();
    assert!(texts(&say(&pool, 100, "Can we talk Friday?").await).contains("Sent to your matchmaker"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_agent_inbound WHERE profile_id='p1'")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    // The everyday conversation is stored for the matchmaker either way.
    assert_eq!(repo::unread_counts(&pool).await.unwrap().get("p1"), Some(&2));
}

#[tokio::test]
async fn unlink_and_forget_are_confirmed_and_complete() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    repo::enqueue(&pool, "p1", "profile_reminder", "hi", None, None).await.unwrap();
    // asking is not doing
    assert!(first_keyboard(&say(&pool, 100, "/forget").await).is_some());
    assert!(repo::open_requests(&pool).await.unwrap().is_empty());
    press(&pool, 100, "forget:n").await;
    assert!(repo::open_requests(&pool).await.unwrap().is_empty());
    press(&pool, 100, "forget:y").await;
    press(&pool, 100, "forget:y").await; // idempotent
    assert_eq!(repo::open_requests(&pool).await.unwrap().len(), 1);
    repo::resolve_request(&pool, repo::open_requests(&pool).await.unwrap()[0].0).await.unwrap();
    assert!(repo::open_requests(&pool).await.unwrap().is_empty());

    assert!(first_keyboard(&say(&pool, 100, "/unlink").await).is_some());
    press(&pool, 100, "unlink:y").await;
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
    assert_eq!(outbox(&pool, "p1").await[0].status, "cancelled", "queued messages are not sent after unlinking");
    assert!(texts(&say(&pool, 100, "/profile").await).contains("invitation"));
    // deleting the profile removes everything attached to it
    link(&pool, "p1", 101).await;
    say(&pool, 101, "hello matchmaker").await;
    MmRepository::delete_profile(&pool, "p1").await.unwrap();
    for table in ["mm_telegram_links", "mm_telegram_messages", "mm_outbox", "mm_telegram_invites", "mm_data_requests"] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0, "{table} still has rows after the profile was deleted");
    }
}

// ------------------------------------------------------------------ delivery

// ------------------------------------------------------------------ photos

async fn photo_rows(pool: &SqlitePool, profile: &str) -> Vec<(Option<String>, String, String)> {
    sqlx::query_as("SELECT telegram_file_id, status, mime FROM mm_profile_photos WHERE profile_id = ? ORDER BY position")
        .bind(profile).fetch_all(pool).await.unwrap()
}

async fn inbox(pool: &SqlitePool, profile: &str) -> Vec<String> {
    repo::messages(pool, profile, 20).await.unwrap().into_iter().map(|m| m.text).collect()
}

#[tokio::test]
async fn a_consented_photo_waits_for_download_and_is_noted_in_the_inbox() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;

    let r = texts(&handle_update(&pool, photo(100, "file-a", None)).await.unwrap());
    assert!(r.contains("saving it now"), "{r}");
    let rows = photo_rows(&pool, "p1").await;
    assert_eq!(rows.len(), 1);
    // the largest size is asked for, and nothing is downloaded yet
    assert_eq!(rows[0].0.as_deref(), Some("file-a"));
    assert_eq!(rows[0].1, "pending");
    assert_eq!(rows[0].2, "image/jpeg");
    assert_eq!(inbox(&pool, "p1").await, vec!["📷".to_string()]);
    // the caption is not stored or read
    let stored: String = sqlx::query_scalar("SELECT group_concat(text, ' ') FROM mm_telegram_messages").fetch_one(&pool).await.unwrap();
    assert!(!stored.contains("ignored"), "{stored}");
    // a file name never reaches the audit log: the entry counts the photos and says nothing else
    let audit: Vec<String> = sqlx::query_scalar("SELECT detail FROM mm_audit_log WHERE action = 'telegram_photo'").fetch_all(&pool).await.unwrap();
    assert_eq!(audit, vec!["1 photo".to_string()]);

    // an image sent as a document is a photo too
    let r = texts(&handle_update(&pool, document(100, "portrait.png", "image/png", 4_000)).await.unwrap());
    assert!(r.contains("saving it now"), "{r}");
    let rows = photo_rows(&pool, "p1").await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].2, "image/png");
    // a repeat of the same Telegram file adds nothing
    handle_update(&pool, photo(100, "file-a", None)).await.unwrap();
    assert_eq!(photo_rows(&pool, "p1").await.len(), 2);
}

#[tokio::test]
async fn a_photo_before_consent_stores_nothing() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    say(&pool, 100, &format!("/start {}", invite.code)).await;
    // linked but not yet agreed: the notice, and no photo
    let r = texts(&handle_update(&pool, photo(100, "file-a", None)).await.unwrap());
    assert!(r.contains("Do you agree"), "{r}");
    assert!(photo_rows(&pool, "p1").await.is_empty());
    // an unlinked chat only hears how to get an invitation
    let r = texts(&handle_update(&pool, photo(555, "file-b", None)).await.unwrap());
    assert!(r.contains("invitation"), "{r}");
    assert!(photo_rows(&pool, "p1").await.is_empty());
    press(&pool, 100, "consent:y").await;
    handle_update(&pool, photo(100, "file-a", None)).await.unwrap();
    assert_eq!(photo_rows(&pool, "p1").await.len(), 1);
}

#[tokio::test]
async fn consent_from_before_photos_existed_is_asked_again() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    // the notice gained the photo line, so an older agreement does not cover a photo
    sqlx::query("UPDATE mm_telegram_links SET consent_version = 1 WHERE profile_id = 'p1'").execute(&pool).await.unwrap();
    let r = texts(&handle_update(&pool, photo(100, "file-a", None)).await.unwrap());
    assert!(r.contains("your photos") || r.contains("عکس‌های شما"), "{r}");
    assert!(photo_rows(&pool, "p1").await.is_empty());
}

#[tokio::test]
async fn an_album_is_answered_and_noted_once() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    for (n, id) in ["g1-a", "g1-b", "g1-c"].iter().enumerate() {
        let r = handle_update(&pool, photo(100, id, Some("group-1"))).await.unwrap();
        // the first photo of the album speaks; the rest arrive silently
        assert_eq!(r.len(), usize::from(n == 0), "photo {n} of the album");
    }
    assert_eq!(photo_rows(&pool, "p1").await.len(), 3);
    assert_eq!(inbox(&pool, "p1").await, vec!["📷".to_string()]);
    // a different album is answered again
    let r = handle_update(&pool, photo(100, "g2-a", Some("group-2"))).await.unwrap();
    assert!(texts(&r).contains("saving it now"));
    assert_eq!(inbox(&pool, "p1").await.len(), 2);
}

#[tokio::test]
async fn an_album_is_answered_once_even_from_an_unlinked_chat() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    for (n, id) in ["u-a", "u-b"].iter().enumerate() {
        let r = handle_update(&pool, photo(555, id, Some("group-9"))).await.unwrap();
        assert_eq!(r.len(), usize::from(n == 0), "photo {n} of the album");
    }
    assert!(photo_rows(&pool, "p1").await.is_empty());
}

#[tokio::test]
async fn an_album_that_starts_with_a_resend_still_leaves_one_line() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    // the album's first photo is one the profile already has, so nothing is stored for it, it leaves no line, and
    // it is not the photo that answers for the album
    handle_update(&pool, photo(100, "old", None)).await.unwrap();
    let r = handle_update(&pool, photo(100, "old", Some("group-3"))).await.unwrap();
    assert!(r.is_empty(), "a resent photo is not the album's answer");
    assert_eq!(inbox(&pool, "p1").await.len(), 1, "and adds no line of its own");
    // the first photo kept answers for the album and leaves its single line
    let r = handle_update(&pool, photo(100, "new-b", Some("group-3"))).await.unwrap();
    assert_eq!(r.len(), 1, "the first kept photo answers for the album");
    assert!(texts(&r).contains("saving it now"), "{:?}", texts(&r));
    assert_eq!(inbox(&pool, "p1").await, vec!["📷".to_string(), "📷".to_string()]);
    assert_eq!(photo_rows(&pool, "p1").await.len(), 2);
}

#[tokio::test]
async fn non_images_and_oversize_files_are_refused_without_a_row() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let r = texts(&handle_update(&pool, document(100, "cv.pdf", "application/pdf", 2_000)).await.unwrap());
    assert!(r.contains("only take photos"), "{r}");
    let r = texts(&handle_update(&pool, document(100, "huge.jpg", "image/jpeg", 11 * 1024 * 1024)).await.unwrap());
    assert!(r.contains("too large"), "{r}");
    assert!(photo_rows(&pool, "p1").await.is_empty());
    assert!(inbox(&pool, "p1").await.is_empty());
}

#[tokio::test]
async fn the_tenth_photo_is_the_limit() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    for i in 0..10 {
        handle_update(&pool, photo(100, &format!("file-{i}"), None)).await.unwrap();
    }
    assert_eq!(photo_rows(&pool, "p1").await.len(), 10);
    let r = texts(&handle_update(&pool, photo(100, "file-11", None)).await.unwrap());
    assert!(r.contains("10 photos, which is the limit"), "{r}");
    assert_eq!(photo_rows(&pool, "p1").await.len(), 10);
    // resending one that is already there is not the limit again
    let r = texts(&handle_update(&pool, photo(100, "file-0", None)).await.unwrap());
    assert!(!r.contains("which is the limit"), "a resend is never the limit message: {r}");
    assert_eq!(photo_rows(&pool, "p1").await.len(), 10);
}

#[derive(Default)]
struct MockApi {
    reply_keyboards: Mutex<Vec<super::types::ReplyKeyboardMarkup>>,
    removed_keyboards: Mutex<Vec<i64>>,
    reject_menu_icons: bool,
    command_menus: Mutex<Vec<(i64, Vec<(String, String)>)>>,
    sent: Mutex<Vec<(i64, String)>>,
    photos: Mutex<Vec<(i64, String)>>,
    albums: Mutex<Vec<(i64, Vec<String>)>>,
    edits: Mutex<Vec<(i64, i64, String)>>,
    next: Mutex<Vec<Result<i64, TgError>>>,
    files: Mutex<HashMap<String, Result<Vec<u8>, TgError>>>,
}

impl MockApi {
    fn script(&self, results: Vec<Result<i64, TgError>>) {
        *self.next.lock().unwrap() = results;
    }
    fn serve(&self, file_id: &str, outcome: Result<Vec<u8>, TgError>) {
        self.files.lock().unwrap().insert(file_id.to_string(), outcome);
    }
}

#[async_trait]
impl TelegramApi for MockApi {
    async fn send_remove_keyboard(&self, chat_id: i64, html: &str) -> Result<i64, TgError> {
        self.removed_keyboards.lock().unwrap().push(chat_id);
        self.send_message(chat_id, html, None).await
    }
    async fn send_reply_keyboard(&self, _chat_id: i64, _html: &str, markup: &super::types::ReplyKeyboardMarkup) -> Result<i64, TgError> {
        self.reply_keyboards.lock().unwrap().push(markup.clone());
        if self.reject_menu_icons && markup.keyboard.iter().flatten().any(|button| button.icon_custom_emoji_id.is_some()) {
            return Err(TgError::BadRequest("BUTTON_CUSTOM_EMOJI_INVALID".into()));
        }
        Ok(1)
    }
    async fn set_chat_commands(&self, chat_id: i64, commands: &[(&str, &str)]) -> Result<(), TgError> {
        self.command_menus.lock().unwrap().push((chat_id, commands.iter().map(|(name, description)| (name.to_string(), description.to_string())).collect()));
        Ok(())
    }

    async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError> {
        match self.files.lock().unwrap().get(file_id) {
            Some(Ok(bytes)) => Ok(FileInfo { file_id: file_id.into(), file_path: file_id.into(), file_size: Some(bytes.len() as i64) }),
            Some(Err(e)) => Err(e.clone()),
            None => Err(TgError::BadRequest("no such file".into())),
        }
    }
    async fn download_file(&self, file: &FileInfo) -> Result<Vec<u8>, TgError> {
        match self.files.lock().unwrap().get(&file.file_id) {
            Some(Ok(bytes)) => Ok(bytes.clone()),
            Some(Err(e)) => Err(e.clone()),
            None => Err(TgError::BadRequest("no such file".into())),
        }
    }
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 1, username: "matchwise_test_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
        Ok(vec![])
    }
    async fn send_message(&self, chat_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        let r = { let mut n = self.next.lock().unwrap(); if n.is_empty() { Ok(1) } else { n.remove(0) } };
        if r.is_ok() {
            self.sent.lock().unwrap().push((chat_id, html.to_string()));
        }
        r
    }
    async fn send_photo(&self, chat_id: i64, file_id: &str) -> Result<(), TgError> {
        self.photos.lock().unwrap().push((chat_id, file_id.to_string()));
        Ok(())
    }
    async fn send_photo_bytes(&self, chat_id: i64, _bytes: Vec<u8>, mime: &str) -> Result<(), TgError> {
        self.photos.lock().unwrap().push((chat_id, format!("bytes:{mime}")));
        Ok(())
    }
    async fn send_media_group(&self, chat_id: i64, file_ids: &[String]) -> Result<(), TgError> {
        self.albums.lock().unwrap().push((chat_id, file_ids.to_vec()));
        Ok(())
    }
    async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<(), TgError> {
        self.edits.lock().unwrap().push((chat_id, message_id, html.to_string()));
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
}

#[tokio::test]
async fn outbox_delivery_retries_and_respects_recipients() {
    let pool = test_pool().await;
    for id in ["p1", "p2", "p3"] {
        make_profile(&pool, id, &[("full_name", txt(id))]).await;
    }
    link(&pool, "p1", 100).await;
    link(&pool, "p2", 200).await;
    link(&pool, "p3", 300).await;
    let api = MockApi::default();

    // success
    let id1 = repo::enqueue(&pool, "p1", "x", "hello p1", None, None).await.unwrap();
    let st = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!((st.sent, st.failed), (1, 0));
    assert_eq!(api.sent.lock().unwrap()[0], (100, "hello p1".to_string()));
    assert!(repo::due(&pool, 10).await.unwrap().iter().all(|r| r.id != id1));

    // a person who withdrew in the meantime is never messaged
    repo::enqueue(&pool, "p2", "x", "late news", None, None).await.unwrap();
    repo::set_notifications(&pool, "p2", false).await.unwrap();
    let st = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(st.cancelled, 1);
    assert_eq!(api.sent.lock().unwrap().len(), 1);

    // blocked bot: given up, notifications switched off
    repo::enqueue(&pool, "p3", "x", "blocked", None, None).await.unwrap();
    api.script(vec![Err(TgError::Forbidden)]);
    let st = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(st.failed, 1);
    assert!(!repo::link_by_profile(&pool, "p3").await.unwrap().unwrap().notifications_enabled);

    // rate limit: kept for later; transient errors: backoff, then give up after the maximum
    repo::set_notifications(&pool, "p3", true).await.unwrap();
    let rl = repo::enqueue(&pool, "p3", "x", "rate", None, None).await.unwrap();
    api.script(vec![Err(TgError::RateLimited { retry_after_secs: 7 })]);
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().retried, 1);
    assert!(repo::due(&pool, 10).await.unwrap().iter().all(|r| r.id != rl), "not due again immediately");
    let net = repo::enqueue(&pool, "p1", "x", "flaky", None, None).await.unwrap();
    for attempt in 0..MAX_ATTEMPTS {
        sqlx::query("UPDATE mm_outbox SET next_attempt_at = '2000-01-01T00:00:00+00:00' WHERE id = ?").bind(net).execute(&pool).await.unwrap();
        api.script(vec![Err(TgError::Network("down".into()))]);
        flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
        let row = repo::outbox_for_profile(&pool, "p1", 20).await.unwrap().into_iter().find(|r| r.id == net).unwrap();
        assert_eq!(row.attempts, attempt + 1);
        assert_eq!(row.status, if attempt + 1 >= MAX_ATTEMPTS { "failed" } else { "pending" });
    }
    // a bad token stops the run with an error
    repo::enqueue(&pool, "p1", "x", "auth", None, None).await.unwrap();
    api.script(vec![Err(TgError::Unauthorized)]);
    assert!(flush_outbox(&pool, &api, &outbox_store()).await.is_err());
}

async fn insert_photo(pool: &SqlitePool, id: &str, profile: &str, file_id: Option<&str>, status: &str, position: i64) {
    sqlx::query("INSERT INTO mm_profile_photos (id, profile_id, org_id, mime, size_bytes, position, source, status, telegram_file_id, created_at) VALUES (?, ?, 'default', 'image/jpeg', 10, ?, 'telegram', ?, ?, ?)")
        .bind(id)
        .bind(profile)
        .bind(position)
        .bind(status)
        .bind(file_id)
        .bind(repo::now_str())
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn introduction_photos_go_before_the_card_and_are_not_sent_twice() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    insert_photo(&pool, "ph1", "pb", Some("file-1"), "ready", 0).await;
    insert_photo(&pool, "ph2", "pb", Some("file-2"), "ready", 1).await;
    let api = MockApi::default();

    let media = repo::shareable_photo_ids(&pool, "pb").await.unwrap();
    assert_eq!(media, vec!["ph1".to_string(), "ph2".to_string()]);
    let id = repo::enqueue_with_media(&pool, "pa", "introduction", "card", None, None, &media).await.unwrap();
    let stats = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(stats.sent, 1);
    assert_eq!(api.albums.lock().unwrap().as_slice(), &[(100, vec!["file-1".to_string(), "file-2".to_string()])]);
    assert_eq!(api.sent.lock().unwrap().as_slice(), &[(100, "card".to_string())]);

    // A retry after the text failed must not send the album again.
    sqlx::query("UPDATE mm_outbox SET status='pending', next_attempt_at='2000-01-01T00:00:00+00:00' WHERE id=?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(api.albums.lock().unwrap().len(), 1, "photos are not sent twice");
    assert_eq!(api.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_single_photo_is_sent_as_a_photo_and_pending_photos_are_deferred() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    insert_photo(&pool, "ph1", "pb", Some("file-1"), "ready", 0).await;
    let api = MockApi::default();

    let id = repo::enqueue_with_media(&pool, "pa", "introduction", "card", None, None, &["ph1".to_string()]).await.unwrap();
    flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(api.photos.lock().unwrap().as_slice(), &[(100, "file-1".to_string())]);
    assert!(api.albums.lock().unwrap().is_empty());

    // A photo still downloading keeps the card back for a while.
    insert_photo(&pool, "ph2", "pb", None, "pending", 1).await;
    let pending = repo::enqueue_with_media(&pool, "pa", "introduction", "card2", None, None, &["ph2".to_string()]).await.unwrap();
    let stats = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(stats.retried, 1);
    assert_eq!(api.sent.lock().unwrap().len(), 1, "the card waits for its photo");
    let row = repo::outbox_for_profile(&pool, "pa", 20).await.unwrap().into_iter().find(|r| r.id == pending).unwrap();
    assert_eq!(row.status, "pending");
    assert!(row.media_sent_at.is_none());

    // After six waits the ready photos go out alone.
    sqlx::query("UPDATE mm_outbox SET attempts=6, next_attempt_at='2000-01-01T00:00:00+00:00' WHERE id=?")
        .bind(pending)
        .execute(&pool)
        .await
        .unwrap();
    flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!(api.sent.lock().unwrap().len(), 2);
    let _ = id;
}

#[tokio::test]
async fn open_match_sends_the_other_profiles_photos_first() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    insert_photo(&pool, "ph1", "pb", Some("file-1"), "ready", 0).await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;
    let replies = say(&pool, 100, &format!("/match 1")).await;
    match &replies[0] {
        Reply::SendPhotos { chat_id, profile_id, photo_ids } => {
            assert_eq!(*chat_id, 100);
            assert_eq!(profile_id, "pb");
            assert_eq!(photo_ids, &vec!["ph1".to_string()]);
        }
        other => panic!("expected photos first, got {other:?}"),
    }
    assert!(matches!(replies.last(), Some(Reply::Send { .. })));
}

/// A mock that rejects the first poll with 401 and then blocks, so the loop does not spin.
#[derive(Default)]
struct RevokedApi {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl TelegramApi for RevokedApi {
    async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> {
        Err(TgError::Unauthorized)
    }
    async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> {
        Err(TgError::Unauthorized)
    }
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 1, username: "matchwise_test_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            return Err(TgError::Unauthorized);
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(vec![])
    }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_revoked_token_does_not_block_restarting() {
    let pool = test_pool().await;
    let api: Arc<dyn TelegramApi> = Arc::new(RevokedApi::default());
    let rt = TelegramRuntime::default();

    rt.start(pool.clone(), api.clone(), std::env::temp_dir().join("mm_photos_test")).await.unwrap();
    assert!(rt.status().running);
    // the 401 ends the poll loop and says so, without anyone pressing Stop
    let mut stopped = false;
    for _ in 0..200 {
        if !rt.status().running {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(stopped, "a 401 should leave the bot marked as stopped");
    assert!(rt.status().last_error.unwrap_or_default().contains("rejected the bot token"));

    // Start must work again rather than claiming a bot is already running
    rt.start(pool.clone(), api, std::env::temp_dir().join("mm_photos_test")).await.expect("a dead run must not block a new start");
    assert!(rt.status().running);
    rt.stop().await;
    assert!(!rt.status().running);
}

/// A mock that panics on its first poll and then blocks, so a restarted run does not spin.
#[derive(Default)]
struct PanickingApi {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl TelegramApi for PanickingApi {
    async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> {
        Err(TgError::Unauthorized)
    }
    async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> {
        Err(TgError::Unauthorized)
    }
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 1, username: "matchwise_test_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            panic!("boom: simulated failure inside the poll loop");
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(vec![])
    }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_panicking_worker_does_not_block_restarting() {
    let pool = test_pool().await;
    let api: Arc<dyn TelegramApi> = Arc::new(PanickingApi::default());
    let rt = TelegramRuntime::default();

    rt.start(pool.clone(), api.clone(), std::env::temp_dir().join("mm_photos_test")).await.unwrap();
    assert!(rt.status().running);
    // A panicking task leaves no running bot behind, even though nothing wrote running = false
    let mut stopped = false;
    for _ in 0..200 {
        if !rt.status().running {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(stopped, "a crashed worker must not stay marked as running");
    let status = rt.status();
    assert!(status.last_error.unwrap_or_default().contains("stopped unexpectedly"), "the operator is told what happened");

    // Start must work again rather than claiming a bot is already running
    rt.start(pool.clone(), api, std::env::temp_dir().join("mm_photos_test")).await.expect("a crashed run must not block a new start");
    assert!(rt.status().running);
    rt.stop().await;
    assert!(!rt.status().running);
}

#[tokio::test]
async fn a_stale_guard_does_not_touch_a_newer_run() {
    // run 1's tasks outlived their join timeout; by the time they drop, run 2 owns the status
    let status = Arc::new(Mutex::new(RuntimeStatus { running: true, run: 2, ..Default::default() }));
    drop(RunGuard::new(status.clone(), 1, tokio_util::sync::CancellationToken::new()));
    let s = status.lock().unwrap();
    assert!(s.running, "an old run must not mark a newer one as stopped");
    assert!(s.last_error.is_none());
}

#[tokio::test]
async fn reminders_are_patient_and_limited() {
    let pool = test_pool().await;
    for (id, name) in [("pa", "Sara"), ("pb", "Ali")] {
        make_profile(&pool, id, &[("full_name", txt(name))]).await;
    }
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    // right after linking nobody is nagged
    assert_eq!(notify::queue_reminders(&pool).await.unwrap(), 0);
    // three days later incomplete profiles get a reminder, at most three times
    sqlx::query("UPDATE mm_telegram_links SET linked_at = '2000-01-01T00:00:00+00:00'").execute(&pool).await.unwrap();
    assert_eq!(notify::queue_reminders(&pool).await.unwrap(), 2);
    assert_eq!(notify::queue_reminders(&pool).await.unwrap(), 0, "not again straight away");
    for _ in 0..4 {
        sqlx::query("UPDATE mm_outbox SET created_at = '2000-01-01T00:00:00+00:00'").execute(&pool).await.unwrap();
        notify::queue_reminders(&pool).await.unwrap();
    }
    assert_eq!(repo::count_kind(&pool, "pa", "profile_reminder", None).await.unwrap(), 3);

    // introductions waiting for an answer: reminded after three days, twice at most, never once answered
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;
    assert_eq!(notify::queue_reminders(&pool).await.unwrap(), 0);
    press(&pool, 100, &format!("intro:y:{m}")).await; // pa answers
    sqlx::query("UPDATE mm_outbox SET created_at = '2000-01-01T00:00:00+00:00' WHERE kind IN ('introduction','intro_reminder')").execute(&pool).await.unwrap();
    notify::queue_reminders(&pool).await.unwrap();
    assert_eq!(repo::count_kind(&pool, "pa", "intro_reminder", Some(&m)).await.unwrap(), 0, "pa already answered");
    assert_eq!(repo::count_kind(&pool, "pb", "intro_reminder", Some(&m)).await.unwrap(), 1);
    for _ in 0..3 {
        sqlx::query("UPDATE mm_outbox SET created_at = '2000-01-01T00:00:00+00:00' WHERE kind IN ('introduction','intro_reminder')").execute(&pool).await.unwrap();
        notify::queue_reminders(&pool).await.unwrap();
    }
    assert_eq!(repo::count_kind(&pool, "pb", "intro_reminder", Some(&m)).await.unwrap(), 2);
    // a hold (waiting for information) pauses reminders
    MatchRepo::set_hold(&pool, &m, Some("need info")).await.unwrap();
    sqlx::query("UPDATE mm_outbox SET created_at = '2000-01-01T00:00:00+00:00'").execute(&pool).await.unwrap();
    let before = repo::count_kind(&pool, "pb", "intro_reminder", Some(&m)).await.unwrap();
    notify::queue_reminders(&pool).await.unwrap();
    assert_eq!(repo::count_kind(&pool, "pb", "intro_reminder", Some(&m)).await.unwrap(), before);
}

// ------------------------------------------------------------------ the HTTP layer against a local stand-in server

async fn stand_in_server(replies: Vec<(u16, String)>) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(Mutex::new(vec![]));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        for (status, body) in replies {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let mut total = 0;
            loop {
                let n = sock.read(&mut buf[total..]).await.unwrap();
                total += n;
                let text = String::from_utf8_lossy(&buf[..total]).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    if total >= split + 4 + len || n == 0 {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            seen2.lock().unwrap().push(String::from_utf8_lossy(&buf[..total]).to_string());
            let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn http_api_builds_requests_and_maps_errors() {
    let token = "123456:SECRET-token_value";
    let (base, seen) = stand_in_server(vec![
        (200, r#"{"ok":true,"result":{"id":42,"is_bot":true,"username":"matchwise_bot"}}"#.into()),
        (200, r#"{"ok":true,"result":{"message_id":9}}"#.into()),
        (200, r#"{"ok":true,"result":[{"update_id":5,"message":{"message_id":1,"from":{"id":7,"is_bot":false},"chat":{"id":7,"type":"private"},"text":"hi"}},{"update_id":6,"weird":true},{"update_id":"bad"}]}"#.into()),
        (401, r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#.into()),
        (403, r#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#.into()),
        (429, r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":13}}"#.into()),
        (400, r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#.into()),
    ])
    .await;
    let api = HttpTelegramApi::with_base(&base, token);
    assert_eq!(api.get_me().await.unwrap(), BotInfo { id: 42, username: "matchwise_bot".into() });
    let kb: Keyboard = vec![vec![super::types::button("Yes", "intro:y:m1")]];
    assert_eq!(api.send_message(7, "<b>Hi</b>", Some(&kb)).await.unwrap(), 9);
    let ups = api.get_updates(5, 25).await.unwrap();
    // an update with an unreadable id is skipped; an update of a kind we do not use is kept (and ignored by the engine)
    assert_eq!(ups.iter().map(|u| u.update_id).collect::<Vec<_>>(), vec![5, 6]);
    assert_eq!(api.get_me().await.unwrap_err(), TgError::Unauthorized);
    assert_eq!(api.send_message(7, "x", None).await.unwrap_err(), TgError::Forbidden);
    assert_eq!(api.send_message(7, "x", None).await.unwrap_err(), TgError::RateLimited { retry_after_secs: 13 });
    assert!(matches!(api.send_message(7, "<", None).await.unwrap_err(), TgError::BadRequest(_)));

    let reqs = seen.lock().unwrap().clone();
    assert!(reqs[0].starts_with(&format!("POST /bot{token}/getMe ")), "{}", reqs[0]);
    assert!(reqs[1].contains("/sendMessage") && reqs[1].contains("\"parse_mode\":\"HTML\"") && reqs[1].contains("\"callback_data\":\"intro:y:m1\"") && reqs[1].contains("\"chat_id\":7"));
    assert!(reqs[2].contains("/getUpdates") && reqs[2].contains("\"offset\":5") && reqs[2].contains("\"timeout\":25"));
}

#[tokio::test]
async fn errors_never_contain_the_token() {
    let token = "999999:VERY-SECRET-TOKEN";
    // nothing is listening on this port: the connection error text includes the request URL, which includes the token
    let api = HttpTelegramApi::with_base("http://127.0.0.1:9", token);
    let e = api.send_message(1, "x", None).await.unwrap_err();
    let shown = format!("{e} / {e:?}");
    assert!(matches!(e, TgError::Network(_)), "{shown}");
    assert!(!shown.contains("VERY-SECRET-TOKEN") && !shown.contains(token), "token leaked: {shown}");
}

#[tokio::test]
async fn sharing_settings_round_trip() {
    let pool = test_pool().await;
    assert_eq!(repo::introduction_fields(&pool).await.unwrap(), matchmaking_core::DEFAULT_INTRODUCTION_FIELDS.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(repo::show_first_name(&pool).await.unwrap());
    repo::set_sharing(&pool, &["city".to_string()], false).await.unwrap();
    assert_eq!(repo::introduction_fields(&pool).await.unwrap(), vec!["city".to_string()]);
    assert!(!repo::show_first_name(&pool).await.unwrap());
    // the first-name setting changes what an introduction says
    make_profile(&pool, "pa", &[("full_name", txt("Sara Karimi")), ("city", txt("Shiraz")), ("age", Value::Num(29.0))]).await;
    let card = notify::card_for(&pool, &MmRepository::get_profile(&pool, "pa").await.unwrap().unwrap(), Locale::En).await.unwrap();
    assert_eq!(card.title, "Someone");
    assert_eq!(card.lines, vec![("Current city".to_string(), "Shiraz".to_string())], "only the one shared field appears");
}

// ------------------------------------------------------------------ Persian

fn has_persian(text: &str) -> bool {
    text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c))
}

fn msg_in(chat: i64, text: &str, language: &str) -> Update {
    serde_json::from_value(json!({"update_id": 1, "message": {"message_id": 10, "from": {"id": chat, "is_bot": false, "username": "test_user", "language_code": language}, "chat": {"id": chat, "type": "private"}, "text": text}})).unwrap()
}

#[tokio::test]
async fn telegram_language_selects_the_notice_and_can_be_switched() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi"))]).await;
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    let r = handle_update(&pool, msg_in(100, &format!("/start {}", invite.code), "fa")).await.unwrap();
    assert!(has_persian(&texts(&r)) && !texts(&r).contains("Do you agree"), "{}", texts(&r));
    assert_eq!(repo::link_by_chat(&pool, 100).await.unwrap().unwrap().locale, Locale::Fa);

    let r = press(&pool, 100, "lang:en").await;
    assert!(texts(&r).contains("Language set to English"));
    assert!(texts(&r).contains("Do you agree"), "consent is asked again in the new language");
    assert_eq!(repo::link_by_chat(&pool, 100).await.unwrap().unwrap().locale, Locale::En);

    press(&pool, 100, "consent:y").await;
    let r = say(&pool, 100, "/language").await;
    let kb = first_keyboard(&r).unwrap();
    assert!(kb.iter().flatten().any(|b| b.callback_data == "lang:fa"));
    let r = press(&pool, 100, "lang:fa").await;
    assert!(has_persian(&texts(&r)));
    assert!(!texts(&r).contains("Do you agree"));
    assert!(has_persian(&texts(&say(&pool, 100, "/help").await)));
    assert!(texts(&press(&pool, 100, "lang:xx").await).contains("معتبر نیست"));
}

#[tokio::test]
async fn persian_input_and_sensitive_values() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi")), ("religion", txt("Secretive"))]).await;
    link(&pool, "p1", 100).await;
    press(&pool, 100, "lang:fa").await;

    let r = texts(&say(&pool, 100, "/profile").await);
    assert!(has_persian(&r) && r.contains("Secretive"), "non-sensitive religion is shown now: {r}");

    press(&pool, 100, "pref:add").await;
    press(&pool, 100, "pref:f:age").await;
    assert!(texts(&say(&pool, 100, "موز").await).contains("یک عدد، مثلاً ۳۰"));
    say(&pool, 100, "۲۵").await;
    let r = say(&pool, 100, "رد").await;
    assert!(first_keyboard(&r).is_some());
    press(&pool, 100, "pref:s:preferred").await;
    let prefs = MmRepository::get_preferences(&pool, "p1").await.unwrap();
    assert_eq!(prefs.len(), 1);
    assert_eq!(prefs[0].condition.value, Some(Value::Num(25.0)));
    assert!(prefs[0].condition.op == ConditionOp::Ge);

    let r = texts(&say(&pool, 100, "/preferences").await);
    assert!(r.contains('۱') && has_persian(&r), "{r}");
}

#[tokio::test]
async fn introductions_are_written_in_each_recipients_language() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara Karimi")), ("city", txt("Shiraz")), ("phone", txt("+989111"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali Rezaei")), ("city", txt("Shiraz"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    press(&pool, 100, "lang:fa").await;
    let m = new_match(&pool, "pa", "pb").await;
    propose(&pool, &m).await;

    let to_a = outbox(&pool, "pa").await;
    let to_b = outbox(&pool, "pb").await;
    assert!(has_persian(&to_a[0].text), "{}", to_a[0].text);
    assert!(!has_persian(&to_b[0].text), "{}", to_b[0].text);
    assert!(to_a[0].text.contains("یک نفر") && !to_a[0].text.contains("Ali") && !to_a[0].text.contains("Rezaei") && !to_a[0].text.contains("+989"));
    assert!(to_a[0].keyboard.as_ref().unwrap()[0][0].text.contains("علاقه‌مندم"));
    assert_eq!(to_a[0].keyboard.as_ref().unwrap()[0][0].callback_data, format!("intro:y:{m}"));
}

#[tokio::test]
async fn validation_messages_follow_the_language() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    press(&pool, 100, "lang:fa").await;
    let reg = MmRepository::registry(&pool).await.unwrap();
    let error = reg.validate_value_for("age", &txt("x"), Locale::Fa).unwrap_err();
    assert!(has_persian(&error), "{error}");
    assert!(reg.validate_value("age", &txt("x")).unwrap_err().starts_with("expected"));
}

// ------------------------------------------------------------------ photo download worker

fn jpeg_bytes(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.extend(std::iter::repeat(tag).take(32));
    bytes
}

fn png_bytes(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend(std::iter::repeat(tag).take(32));
    bytes
}

fn webp_bytes(tag: u8) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
    bytes.extend(std::iter::repeat(tag).take(32));
    bytes
}

async fn pending_photo(pool: &SqlitePool, file_ids: &[&str]) {
    make_profile(pool, "p1", &[]).await;
    link(pool, "p1", 100).await;
    for file_id in file_ids {
        handle_update(pool, photo(100, file_id, None)).await.unwrap();
    }
}

async fn photo_state(pool: &SqlitePool, file_id: &str) -> (String, i64, Option<String>, Option<String>) {
    sqlx::query_as("SELECT status, download_attempts, stored_name, sha256 FROM mm_profile_photos WHERE telegram_file_id = ?")
        .bind(file_id).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn pending_photos_are_downloaded_through_the_api_and_stored() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-jpg", "f-png", "f-webp"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-jpg", Ok(jpeg_bytes(1)));
    api.serve("f-png", Ok(png_bytes(2)));
    api.serve("f-webp", Ok(webp_bytes(3)));

    let stats = download_pending_photos(&pool, &api, &store).await.unwrap();
    assert_eq!(stats.stored, 3);
    for (file_id, mime) in [("f-jpg", "image/jpeg"), ("f-png", "image/png"), ("f-webp", "image/webp")] {
        let (status, _, stored_name, sha) = photo_state(&pool, file_id).await;
        assert_eq!(status, "ready", "{file_id}");
        assert!(sha.is_some());
        let stored_name = stored_name.unwrap();
        assert!(store.path_for("p1", &stored_name).unwrap().is_file());
        let row_mime: String = sqlx::query_scalar("SELECT mime FROM mm_profile_photos WHERE telegram_file_id = ?").bind(file_id).fetch_one(&pool).await.unwrap();
        assert_eq!(row_mime, mime);
    }
    // nothing is left to do, and a second round changes nothing
    assert_eq!(download_pending_photos(&pool, &api, &store).await.unwrap(), Default::default());
}

#[tokio::test]
async fn a_saved_photo_edits_its_acknowledgment_to_saved() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-1"]).await;
    sqlx::query("UPDATE mm_profile_photos SET ack_message_id = 900 WHERE telegram_file_id = 'f-1'")
        .execute(&pool)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-1", Ok(jpeg_bytes(1)));

    download_pending_photos(&pool, &api, &store).await.unwrap();
    let edits = api.edits.lock().unwrap();
    assert_eq!(edits.len(), 1, "the one acknowledgment is edited once: {edits:?}");
    assert_eq!((edits[0].0, edits[0].1), (100, 900));
    assert!(edits[0].2.contains("saved"), "{:?}", edits[0].2);
}

#[tokio::test]
async fn later_album_photos_join_the_first_acknowledgment() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    // the album's first kept photo is answered, and its acknowledgment id is recorded (as the worker would)
    handle_update(&pool, photo(100, "album-join-a", Some("album-join"))).await.unwrap();
    sqlx::query("UPDATE mm_profile_photos SET ack_message_id = 777 WHERE telegram_file_id = 'album-join-a'")
        .execute(&pool)
        .await
        .unwrap();
    // a later photo of the same album joins that one message instead of asking for its own
    handle_update(&pool, photo(100, "album-join-b", Some("album-join"))).await.unwrap();
    let ack: Option<i64> = sqlx::query_scalar("SELECT ack_message_id FROM mm_profile_photos WHERE telegram_file_id = 'album-join-b'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ack, Some(777));
}

#[tokio::test]
async fn a_photo_that_never_downloads_edits_its_acknowledgment_to_resend() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-bad"]).await;
    sqlx::query("UPDATE mm_profile_photos SET ack_message_id = 901 WHERE telegram_file_id = 'f-bad'")
        .execute(&pool)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-bad", Ok(b"<html>not a picture</html>".to_vec()));

    for _ in 0..MAX_PHOTO_ATTEMPTS {
        download_pending_photos(&pool, &api, &store).await.unwrap();
    }
    let edits = api.edits.lock().unwrap();
    assert!(
        edits.last().is_some_and(|(_, id, text)| *id == 901 && text.contains("wasn’t saved") && text.contains("Send it again")),
        "the acknowledgment asks for a resend after the last attempt: {edits:?}"
    );
}

#[tokio::test]
async fn bytes_that_are_not_an_image_end_up_failed_after_three_attempts() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-bad"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-bad", Ok(b"<html>not a picture</html>".to_vec()));

    for round in 1..MAX_PHOTO_ATTEMPTS {
        let stats = download_pending_photos(&pool, &api, &store).await.unwrap();
        assert_eq!(stats.failed, 0);
        let (status, attempts, stored_name, _) = photo_state(&pool, "f-bad").await;
        assert_eq!((status.as_str(), attempts), ("pending", round));
        assert!(stored_name.is_none());
    }
    let stats = download_pending_photos(&pool, &api, &store).await.unwrap();
    assert_eq!(stats.failed, 1);
    let (status, attempts, stored_name, _) = photo_state(&pool, "f-bad").await;
    assert_eq!((status.as_str(), attempts), ("failed", MAX_PHOTO_ATTEMPTS));
    assert!(stored_name.is_none());
    // a failed photo is not tried again
    assert_eq!(download_pending_photos(&pool, &api, &store).await.unwrap(), Default::default());
    assert_eq!(photo_state(&pool, "f-bad").await.1, MAX_PHOTO_ATTEMPTS);
    assert!(!dir.path().join("p1").exists() || std::fs::read_dir(dir.path().join("p1")).unwrap().next().is_none());
}

#[tokio::test]
async fn a_transient_error_is_retried_and_can_still_succeed() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-1"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-1", Err(TgError::Network("connection reset".into())));

    download_pending_photos(&pool, &api, &store).await.unwrap();
    let (status, attempts, ..) = photo_state(&pool, "f-1").await;
    assert_eq!((status.as_str(), attempts), ("pending", 1));

    api.serve("f-1", Ok(jpeg_bytes(7)));
    assert_eq!(download_pending_photos(&pool, &api, &store).await.unwrap().stored, 1);
    assert_eq!(photo_state(&pool, "f-1").await.0, "ready");
}

#[tokio::test]
async fn a_rate_limit_stops_the_round_without_using_an_attempt() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-1", "f-2"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-1", Err(TgError::RateLimited { retry_after_secs: 30 }));
    api.serve("f-2", Ok(jpeg_bytes(2)));

    for _ in 0..5 {
        let stats = download_pending_photos(&pool, &api, &store).await.unwrap();
        assert_eq!((stats.stored, stats.deferred), (0, 1));
    }
    let (status, attempts, ..) = photo_state(&pool, "f-1").await;
    assert_eq!((status.as_str(), attempts), ("pending", 0));
    assert_eq!(photo_state(&pool, "f-2").await.0, "pending", "the rest of the queue waits for the next round");
}

#[tokio::test]
async fn a_photo_the_profile_already_has_does_not_take_a_second_slot() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-1", "f-2"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    api.serve("f-1", Ok(jpeg_bytes(9)));
    api.serve("f-2", Ok(jpeg_bytes(9)));

    let stats = download_pending_photos(&pool, &api, &store).await.unwrap();
    assert_eq!((stats.stored, stats.duplicates), (1, 1));
    assert_eq!(PhotoRepo::count(&pool, "p1").await.unwrap(), 1);
    assert_eq!(std::fs::read_dir(dir.path().join("p1")).unwrap().count(), 1);
}

#[tokio::test]
async fn an_oversized_file_is_refused_without_being_stored() {
    let pool = test_pool().await;
    pending_photo(&pool, &["f-big"]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = PhotoStore::new(dir.path());
    let api = MockApi::default();
    let mut big = jpeg_bytes(1);
    big.resize(10 * 1024 * 1024 + 1, 0);
    api.serve("f-big", Ok(big));

    for _ in 0..MAX_PHOTO_ATTEMPTS {
        download_pending_photos(&pool, &api, &store).await.unwrap();
    }
    let (status, _, stored_name, _) = photo_state(&pool, "f-big").await;
    assert_eq!(status, "failed");
    assert!(stored_name.is_none());
}

#[tokio::test]
async fn the_token_never_appears_in_file_errors() {
    let token = "999999:VERY-SECRET-TOKEN";
    let api = HttpTelegramApi::with_base("http://127.0.0.1:9", token);
    let e = api.get_file("some-file").await.unwrap_err();
    let shown = format!("{e} / {e:?}");
    assert!(matches!(e, TgError::Network(_)), "{shown}");
    assert!(!shown.contains("VERY-SECRET-TOKEN") && !shown.contains(token), "token leaked: {shown}");

    let info = FileInfo { file_id: "some-file".into(), file_path: "photos/file_1.jpg".into(), file_size: None };
    let e = api.download_file(&info).await.unwrap_err();
    let shown = format!("{e} / {e:?}");
    assert!(matches!(e, TgError::Network(_)), "{shown}");
    assert!(!shown.contains("VERY-SECRET-TOKEN") && !shown.contains(token), "token leaked: {shown}");
}

#[tokio::test]
async fn files_are_located_and_fetched_from_the_right_urls() {
    let token = "999999:VERY-SECRET-TOKEN";
    let (base, seen) = stand_in_server(vec![
        (200, json!({"ok": true, "result": {"file_id": "f1", "file_path": "photos/file_1.jpg", "file_size": 36}}).to_string()),
        (200, "image-bytes".to_string()),
        (404, json!({"ok": false, "error_code": 404, "description": format!("Not Found {token}")}).to_string()),
        (500, json!({"ok": false, "description": format!("broken {token}")}).to_string()),
    ])
    .await;
    let api = HttpTelegramApi::with_base(&base, token);
    let info = api.get_file("f1").await.unwrap();
    assert_eq!((info.file_path.as_str(), info.file_size), ("photos/file_1.jpg", Some(36)));
    assert_eq!(api.download_file(&info).await.unwrap(), b"image-bytes".to_vec());
    for _ in 0..2 {
        let e = api.download_file(&info).await.unwrap_err();
        let shown = format!("{e} / {e:?}");
        assert!(!shown.contains("VERY-SECRET-TOKEN"), "token leaked: {shown}");
    }
    let reqs = seen.lock().unwrap().clone();
    assert!(reqs[0].starts_with(&format!("POST /bot{token}/getFile ")), "{}", reqs[0]);
    assert!(reqs[1].starts_with(&format!("GET /file/bot{token}/photos/file_1.jpg ")), "{}", reqs[1]);
}

#[tokio::test]
async fn agent_template_conversations_accept_with_buttons_or_decline_neutrally_in_both_languages() {
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    for locale in [Locale::En, Locale::Fa] {
        for accept in [true, false] {
            let pool = test_pool().await;
            make_profile(
                &pool,
                "pa",
                &[
                    ("full_name", txt("Sara <Karimi>")),
                    ("age", Value::Num(30.0)),
                    ("city", txt("Shiraz & <city>")),
                    ("phone", txt("+989123456789")),
                    ("religion", txt("PrivateFaith")),
                ],
            )
            .await;
            make_profile(
                &pool,
                "pb",
                &[
                    ("full_name", txt("Ali Rezaei")),
                    ("age", Value::Num(30.0)),
                    ("city", txt("Shiraz & <city>")),
                    ("telegram_username", txt("private_handle")),
                ],
            )
            .await;
            link(&pool, "pa", 100).await;
            link(&pool, "pb", 200).await;
            for profile in ["pa", "pb"] {
                repo::set_language(&pool, profile, locale).await.unwrap();
            }
            let mut policy = AutonomyPolicy::default();
            policy.steps.insert(Step::SendIntroduction, StepMode::Auto);
            AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
            let m = new_match(&pool, "pa", "pb").await;
            assert_eq!(
                notify::queue_agent_introduction(
                    &pool,
                    Actor::Agent { run_id: 51 },
                    &m,
                    None,
                    locale
                )
                .await
                .unwrap(),
                2
            );
            for profile in ["pa", "pb"] {
                let messages = outbox(&pool, profile).await;
                assert_eq!(messages.len(), 1);
                assert!(
                    messages[0].text.contains("&amp;") && messages[0].text.contains("&lt;city&gt;")
                );
                assert!(
                    messages[0]
                        .text
                        .contains(locale.pick("Would you like", "مایل به معرفی")),
                    "{}",
                    messages[0].text
                );
                for private in [
                    "Karimi",
                    "Rezaei",
                    "+989123456789",
                    "private_handle",
                    "PrivateFaith",
                    "ranking_score",
                ] {
                    assert!(!messages[0].text.contains(private));
                }
                assert_eq!(
                    messages[0].keyboard.as_ref().unwrap()[0][0].callback_data,
                    format!("intro:y:{m}")
                );
            }
            // A free-text yes cannot set Interest.
            say(&pool, 100, "yes").await;
            assert_eq!(
                MatchRepo::get(&pool, &m).await.unwrap().unwrap().a_response,
                Interest::Unknown
            );
            press(&pool, 100, &format!("intro:y:{m}")).await;
            assert_eq!(
                MatchRepo::get(&pool, &m).await.unwrap().unwrap().status,
                MatchStatus::IntroductionProposed
            );
            press(
                &pool,
                200,
                &format!("intro:{}:{m}", if accept { "y" } else { "n" }),
            )
            .await;
            if !accept { press(&pool, 200, &format!("cf:d:{m}:introduction_proposed")).await; }
            let row = MatchRepo::get(&pool, &m).await.unwrap().unwrap();
            if accept {
                assert_eq!(row.status, MatchStatus::BothInterested);
                assert_eq!(
                    (row.a_response, row.b_response),
                    (Interest::Interested, Interest::Interested)
                );
                for profile in ["pa", "pb"] {
                    let messages = outbox(&pool, profile).await;
                    assert_eq!(
                        messages
                            .iter()
                            .filter(|m| m.kind == "both_interested")
                            .count(),
                        1
                    );
                    assert!(!messages
                        .iter()
                        .any(|m| m.text.contains("+989123456789")
                            || m.text.contains("private_handle")));
                }
                let events = MatchRepo::events(&pool, &m).await.unwrap();
                assert!(events
                    .iter()
                    .any(|e| e.to_status.as_deref() == Some("introduction_proposed")
                        && e.actor == "agent:51"));
                assert!(events
                    .iter()
                    .any(|e| e.to_status.as_deref() == Some("both_interested")
                        && e.actor == "system"));
                press(&pool, 200, &format!("intro:y:{m}")).await;
                let pa_messages = outbox(&pool, "pa").await;
                assert_eq!(pa_messages.len(), 2);
                assert!(pa_messages.iter().all(|msg| msg.kind != "match_outcome"));
                assert!(super::match_chat::is_open(&pool, &m).await.unwrap());
            } else {
                assert_eq!(row.status, MatchStatus::Declined);
                let notice = outbox(&pool, "pa")
                    .await
                    .into_iter()
                    .find(|m| m.kind == "not_going_ahead")
                    .unwrap();
                assert_eq!(notice.text, super::render::not_going_ahead_text(locale));
                assert!(!notice.text.contains("Ali"));
                assert!(outbox(&pool, "pb")
                    .await
                    .iter()
                    .all(|m| m.kind != "not_going_ahead"));
            }
        }
    }
}

#[tokio::test]
async fn agent_outbox_waits_for_open_gate_and_unpause_and_cancels_stale_buttons() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    let pool = test_pool().await;
    for (profile, chat) in [("pa", 100), ("pb", 200)] {
        make_profile(&pool, profile, &[("city", txt("Shiraz"))]).await;
        link(&pool, profile, chat).await;
    }
    let mut policy = AutonomyPolicy::default();
    policy.steps.insert(Step::SendIntroduction, StepMode::Auto);
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    let m = new_match(&pool, "pa", "pb").await;
    notify::queue_agent_introduction(&pool, Actor::Agent { run_id: 51 }, &m, None, Locale::En)
        .await
        .unwrap();
    let api = MockApi::default();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 0);
    assert!(repo::due(&pool, 20)
        .await
        .unwrap()
        .iter()
        .all(|r| r.attempts == 0));
    save_config(
        &pool,
        &AiConfig {
            provider: "ollama".into(),
            model: "scripted".into(),
            base_url: "http://localhost:11434".into(),
            local_include_sensitive: false,
        },
    )
    .await
    .unwrap();
    policy.paused = true;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    repo::enqueue(&pool, "pa", "test", "System notice", None, None)
        .await
        .unwrap();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 1);
    assert_eq!(api.sent.lock().unwrap()[0].1, "System notice");
    policy.paused = false;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 2);
    // A same-day resend is refused by the per-day receipt dedupe; age the
    // introduction receipts so this test still exercises outbox cancellation.
    sqlx::query("UPDATE mm_agent_messages SET day=date(reserved_at-86401,'unixepoch')")
        .execute(&pool)
        .await
        .unwrap();
    notify::queue_agent_introduction(
        &pool,
        Actor::Agent { run_id: 51 },
        &m,
        Some("pa"),
        Locale::En,
    )
    .await
    .unwrap();
    MatchRepo::record_transition(
        &pool,
        &m,
        MatchStatus::IntroductionProposed,
        MatchStatus::Stopped,
        None,
        None,
        Some("Stopped by matchmaker"),
    )
    .await
    .unwrap();
    let stats = flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
    assert_eq!((stats.sent, stats.cancelled), (0, 1));
    assert_eq!(api.sent.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn agent_follow_up_templates_deliver_and_buttons_preserve_candidate_authority() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    for locale in [Locale::En, Locale::Fa] {
        for accept in [true, false] {
            let pool = test_pool().await;
            for (profile, chat) in [("pa", 100), ("pb", 200)] {
                make_profile(
                    &pool,
                    profile,
                    &[
                        ("full_name", txt("Sara <Private>")),
                        ("age", Value::Num(30.0)),
                        ("city", txt("Shiraz")),
                        ("phone", txt("+989123456789")),
                    ],
                )
                .await;
                link(&pool, profile, chat).await;
                repo::set_language(&pool, profile, locale).await.unwrap();
            }
            save_config(
                &pool,
                &AiConfig {
                    provider: "ollama".into(),
                    model: "scripted".into(),
                    base_url: "http://localhost:11434".into(),
                    local_include_sensitive: false,
                },
            )
            .await
            .unwrap();
            let mut policy = AutonomyPolicy::default();
            policy.steps.insert(Step::SendFollowUp, StepMode::Auto);
            AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
            let id = new_match(&pool, "pa", "pb").await;
            notify::queue_agent_introduction(&pool, Actor::Agent { run_id: 52 }, &id, None, locale).await.unwrap();
            sqlx::query("UPDATE mm_reminder_history SET created_at='2020-01-01T00:00:00+00:00'")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE mm_telegram_links SET linked_at='2020-01-01T00:00:00+00:00'")
                .execute(&pool)
                .await
                .unwrap();
            let actor = Actor::Agent { run_id: 52 };
            for recipient in ["pa", "pb"] {
                super::follow_up::queue(&pool, actor, "pa", recipient, Some(&id))
                    .await
                    .unwrap();
                let message = outbox(&pool, recipient).await.pop().unwrap();
                assert_eq!(message.kind, "intro_reminder");
                assert_eq!(message.actor, "agent:52");
                assert_eq!(
                    message.text,
                    super::render::reminder_intro_text(locale, matchmaking_core::anonymous_name(locale))
                );
                assert_eq!(
                    message.keyboard.unwrap()[0][0].callback_data,
                    format!("intro:y:{id}")
                );
                assert!(!message.text.contains("Private") && !message.text.contains("+989"));
            }
            super::follow_up::queue(&pool, actor, "pa", "pa", None)
                .await
                .unwrap();
            let profile_message = outbox(&pool, "pa").await.pop().unwrap();
            let registry = MmRepository::registry(&pool).await.unwrap();
            let profile = MmRepository::get_profile(&pool, "pa")
                .await
                .unwrap()
                .unwrap();
            let context = super::engine::completion_ctx(&pool, "pa").await.unwrap();
            let report = profile.profile.completion_report(&registry, &context);
            assert_eq!(
                profile_message.text,
                super::render::reminder_profile_text(locale, &report, &registry)
            );
            let api = MockApi::default();
            assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 5);
            say(&pool, 100, locale.pick("yes", "بله")).await;
            assert_eq!(
                MatchRepo::get(&pool, &id)
                    .await
                    .unwrap()
                    .unwrap()
                    .a_response,
                Interest::Unknown
            );
            press(&pool, 100, &format!("intro:y:{id}")).await;
            press(
                &pool,
                200,
                &format!("intro:{}:{id}", if accept { "y" } else { "n" }),
            )
            .await;
            if !accept { press(&pool, 200, &format!("cf:d:{id}:introduction_proposed")).await; }
            let m = MatchRepo::get(&pool, &id).await.unwrap().unwrap();
            if accept {
                assert_eq!(m.status, MatchStatus::BothInterested);
                assert_eq!(
                    (m.a_response, m.b_response),
                    (Interest::Interested, Interest::Interested)
                );
            } else {
                assert_eq!(m.status, MatchStatus::Declined);
                assert_eq!(
                    outbox(&pool, "pa")
                        .await
                        .into_iter()
                        .find(|r| r.kind == "not_going_ahead")
                        .unwrap()
                        .text,
                    super::render::not_going_ahead_text(locale)
                );
            }
            assert!(super::follow_up::check(&pool, "pa", "pb", Some(&id))
                .await
                .is_err());
        }
    }
}

#[tokio::test]
async fn agent_profile_follow_up_delivery_rechecks_gate_pause_and_profile_need() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    let pool = test_pool().await;
    make_profile(&pool, "p", &[]).await;
    link(&pool, "p", 100).await;
    sqlx::query("UPDATE mm_telegram_links SET linked_at='2020-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    let mut policy = AutonomyPolicy::default();
    policy.steps.insert(Step::SendFollowUp, StepMode::Auto);
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    super::follow_up::queue(&pool, Actor::Agent { run_id: 52 }, "p", "p", None)
        .await
        .unwrap();
    let api = MockApi::default();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 0);
    save_config(
        &pool,
        &AiConfig {
            provider: "ollama".into(),
            model: "scripted".into(),
            base_url: "http://localhost:11434".into(),
            local_include_sensitive: false,
        },
    )
    .await
    .unwrap();
    policy.paused = true;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 0);
    policy.paused = false;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    MmRepository::set_status(&pool, "p", "inactive")
        .await
        .unwrap();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().cancelled, 1);
    assert!(api.sent.lock().unwrap().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_agent_messages")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn screened_messages_deliver_escaped_and_block_private_or_stale_content() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    for locale in [Locale::En, Locale::Fa] {
        let pool = test_pool().await;
        for (profile, chat) in [("pa", 100), ("pb", 200)] {
            make_profile(&pool, profile, &[("full_name", txt("Sara Private")), ("health_notes", txt("PrivateHealth"))]).await;
            link(&pool, profile, chat).await;
            sqlx::query("UPDATE mm_telegram_links SET username='private_handle' WHERE profile_id=?").bind(profile).execute(&pool).await.unwrap();
            repo::set_language(&pool, profile, locale).await.unwrap();
        }
        save_config(&pool, &AiConfig { provider: "ollama".into(), model: "scripted".into(), base_url: "http://localhost:11434".into(), local_include_sensitive: false }).await.unwrap();
        let mut policy = AutonomyPolicy::default();
        policy.steps.insert(Step::SendMessage, StepMode::Auto);
        AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
        let id = new_match(&pool, "pa", "pb").await;
        propose(&pool, &id).await;
        let api = MockApi::default();
        flush_outbox(&pool, &api, &outbox_store()).await.unwrap();
        api.sent.lock().unwrap().clear();
        let actor = Actor::Agent { run_id: 61 };
        for blocked in ["۰۹۱۲۱۲۳۴۵۶۷", "a@example.com", "@candidate", "https://example.org", "Sara Private", "private_handle", "۲۰۰", "70", "Your score is high", &id] {
            assert!(super::agent_message::queue(&pool, actor, "pa", "pb", &id, blocked).await.is_err(), "{blocked}");
        }
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_outbox WHERE kind='agent_message'").fetch_one(&pool).await.unwrap(), 0);
        let text = match locale { Locale::En => "How was your conversation? <hello> & welcome", Locale::Fa => "گفتگوی شما چطور بود؟ <سلام> & خوش آمدید" };
        super::agent_message::queue(&pool, actor, "pa", "pb", &id, text).await.unwrap();
        let message = outbox(&pool, "pb").await.pop().unwrap();
        assert_eq!(message.text, super::render::agent_message_text(locale, text));
        assert!(message.text.contains("&lt;") && message.text.contains("&amp;"));
        assert!(message.keyboard.is_none());
        assert_eq!(message.actor, "agent:61");
        policy.paused = true;
        AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
        assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 0);
        policy.paused = false;
        AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
        assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 1);
        assert_eq!(api.sent.lock().unwrap()[0].1, message.text);
        // One screened message per (profile, match, kind, day): age the receipt
        // so this test can still verify stale-button cancellation.
        sqlx::query("UPDATE mm_agent_messages SET day=date(reserved_at-86401,'unixepoch')")
            .execute(&pool)
            .await
            .unwrap();
        super::agent_message::queue(&pool, actor, "pa", "pb", &id, "How did your conversation go?").await.unwrap();
        make_profile(&pool, "unrelated", &[("full_name", txt("conversation"))]).await;
        assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().cancelled, 1);
        assert_eq!(api.sent.lock().unwrap().len(), 1);
        assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::IntroductionProposed);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_audit_log WHERE action='send_message' AND (actor!='agent:61' OR detail IS NOT NULL)").fetch_one(&pool).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn request_info_delivers_escaped_and_answers_follow_extraction_policy() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy, Step, StepMode};
    for locale in [Locale::En, Locale::Fa] {
        for accept in [StepMode::Suggest, StepMode::Auto] {
            let pool = test_pool().await;
            MmRepository::registry(&pool).await.unwrap();
            make_profile(&pool, "candidate", &[]).await;
            link(&pool, "candidate", 100).await;
            sqlx::query("UPDATE mm_telegram_links SET username=NULL WHERE profile_id='candidate'").execute(&pool).await.unwrap();
            repo::set_language(&pool, "candidate", locale).await.unwrap();
            save_config(&pool, &AiConfig { provider: "ollama".into(), model: "scripted".into(), base_url: "http://localhost:11434".into(), local_include_sensitive: false }).await.unwrap();
            let mut policy = AutonomyPolicy::default();
            policy.steps.insert(Step::RequestInfo, StepMode::Auto);
            policy.steps.insert(Step::AcceptExtraction, accept);
            AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
            let question = locale.pick("What is your occupation? <answer> & /cancel", "شغل شما چیست؟ <پاسخ> & /cancel");
            super::agent_message::queue_info(&pool, Actor::Agent { run_id: 62 }, "candidate", "occupation", question).await.unwrap();
            assert!(super::agent_message::queue_info(&pool, Actor::Agent { run_id: 62 }, "candidate", "city", "Where do you live?").await.is_err());
            say(&pool, 100, "Before delivery").await;
            assert!(crate::ai::repo::pending_suggestions(&pool, "candidate").await.unwrap().is_empty());
            let message = outbox(&pool, "candidate").await.pop().unwrap();
            assert_eq!(message.text, super::render::agent_message_text(locale, question));
            assert!(message.text.contains("&lt;") && message.text.contains("&amp;"));
            assert_eq!(message.actor, "agent:62");
            assert!(message.match_id.is_none() && message.keyboard.is_none());
            let api = MockApi::default();
            assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 1);
            let answer = locale.pick("Engineer", "مهندس");
            assert!(!say(&pool, 100, answer).await.is_empty());
            assert!(repo::get_state(&pool, 100).await.unwrap().is_none());
            let suggestion = crate::ai::repo::latest_profile_run(&pool, "candidate").await.unwrap().unwrap();
            let suggestions = crate::ai::repo::suggestions_for_run(&pool, suggestion.id).await.unwrap();
            assert_eq!(suggestions.len(), 1);
            assert_eq!(suggestions[0].field, "occupation");
            let profile = MmRepository::get_profile(&pool, "candidate").await.unwrap().unwrap().profile;
            if accept == StepMode::Auto {
                assert_eq!(suggestions[0].status, "accepted");
                assert_eq!(profile.get("occupation"), Some(&txt(answer)));
                assert_eq!(profile.fields["occupation"].source, Provenance::RuleExtracted);
            } else {
                assert_eq!(suggestions[0].status, "pending");
                assert!(profile.get("occupation").is_none());
            }
            assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_audit_log WHERE action IN ('request_info','request_info_answer') AND detail IS NOT NULL").fetch_one(&pool).await.unwrap(), 0);
        }
    }
}

#[tokio::test]
async fn request_info_cancellation_validation_and_budget() {
    use crate::ai::settings::{save_config, AiConfig};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{Actor, AutonomyPolicy};
    let pool = test_pool().await;
    MmRepository::registry(&pool).await.unwrap();
    make_profile(&pool, "candidate", &[]).await;
    link(&pool, "candidate", 100).await;
    sqlx::query("UPDATE mm_telegram_links SET username=NULL").execute(&pool).await.unwrap();
    save_config(&pool, &AiConfig { provider: "ollama".into(), model: "scripted".into(), base_url: "http://localhost:11434".into(), local_include_sensitive: false }).await.unwrap();
    let actor = Actor::Agent { run_id: 62 };
    super::agent_message::queue_info(&pool, actor, "candidate", "age", "How old are you?").await.unwrap();
    say(&pool, 100, "/cancel").await;
    let api = MockApi::default();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().cancelled, 1);
    assert!(api.sent.lock().unwrap().is_empty());
    let mut policy = AutonomyPolicy::default();
    policy.budgets.messages_per_candidate_per_day = 1;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    assert_eq!(super::agent_message::queue_info(&pool, actor, "candidate", "age", "How old are you?").await.unwrap_err(), "message_limit");
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none());
    policy.budgets.messages_per_candidate_per_day = 3;
    AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    super::agent_message::queue_info(&pool, actor, "candidate", "age", "How old are you?").await.unwrap();
    assert_eq!(flush_outbox(&pool, &api, &outbox_store()).await.unwrap().sent, 1);
    say(&pool, 100, "not a number").await;
    assert!(repo::get_state(&pool, 100).await.unwrap().is_some());
    assert!(crate::ai::repo::pending_suggestions(&pool, "candidate").await.unwrap().is_empty());
    say(&pool, 100, "29").await;
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none());
    let suggestions = crate::ai::repo::pending_suggestions(&pool, "candidate").await.unwrap();
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].field, "age");
}

// ------------------------------------------------------------------ phase 2: supervision and idempotency

use super::supervisor::{next_backoff, Supervisor, SupervisorConfig};
use super::worker::{Ctx, SupState};

#[derive(Default)]
struct ScriptApi {
    sent: Mutex<Vec<(i64, String)>>,
    me: Mutex<Vec<Result<BotInfo, TgError>>>,
    polls: Mutex<Vec<Result<Vec<Update>, TgError>>>,
    send_error: Mutex<Option<TgError>>,
}

#[async_trait]
impl TelegramApi for ScriptApi {
    async fn send_reply_keyboard(&self, _chat_id: i64, _html: &str, _markup: &super::types::ReplyKeyboardMarkup) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        let mut me = self.me.lock().unwrap();
        if me.is_empty() { Ok(BotInfo { id: 1, username: "script_bot".into() }) } else { me.remove(0) }
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
        let next = { let mut p = self.polls.lock().unwrap(); if p.is_empty() { None } else { Some(p.remove(0)) } };
        match next {
            Some(r) => r,
            None => { tokio::time::sleep(Duration::from_millis(50)).await; Ok(vec![]) }
        }
    }
    async fn send_message(&self, chat_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        if let Some(e) = self.send_error.lock().unwrap().clone() { return Err(e); }
        self.sent.lock().unwrap().push((chat_id, html.to_string()));
        Ok(1)
    }
    async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> { Ok(()) }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> { Ok(()) }
    async fn set_commands(&self) -> Result<(), TgError> { Ok(()) }
    async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> { Err(TgError::BadRequest("none".into())) }
    async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> { Err(TgError::BadRequest("none".into())) }
}

fn ctx(admin: i64) -> Ctx {
    Ctx { status: Default::default(), admin_chat_id: admin, state: Default::default(), store: outbox_store(), bot: crate::telegram::repo::Bot::Candidate, staff: None, jobs: None, pump: None }
}

fn outbox_store() -> PhotoStore {
    PhotoStore::new(std::env::temp_dir().join("mm_outbox_test_photos"))
}

fn numbered(update_id: i64, chat: i64, text: &str) -> Update {
    let mut u = msg(chat, text);
    u.update_id = update_id;
    u
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..400 {
        if ok() { return; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn fast(admin: i64) -> SupervisorConfig {
    let mut c = SupervisorConfig::new(admin, true);
    c.backoff_initial = Duration::from_millis(10);
    c.backoff_max = Duration::from_millis(40);
    c.watch_interval = Duration::from_millis(10);
    c.check_interval = Duration::from_millis(10);
    c
}

fn test_alerter(pool: &SqlitePool, api: Arc<ScriptApi>, chat: i64) -> Arc<super::alerts::Alerter> {
    Arc::new(super::alerts::Alerter::new(pool.clone(), api, vec![chat], true, Duration::from_secs(3600)))
}

#[test]
fn backoff_doubles_to_the_cap() {
    let max = Duration::from_secs(60);
    let mut d = Duration::from_secs(1);
    let mut seen = vec![];
    for _ in 0..8 { seen.push(d.as_secs()); d = next_backoff(d, max); }
    assert_eq!(seen, vec![1, 2, 4, 8, 16, 32, 60, 60]);
}

#[tokio::test]
async fn an_update_is_handled_once_even_if_delivered_again() {
    let pool = test_pool().await;
    let api = ScriptApi::default();
    let c = ctx(0);
    super::worker::process_update(&pool, &api, numbered(500, 100, "hello"), &c).await.unwrap();
    super::worker::process_update(&pool, &api, numbered(500, 100, "hello"), &c).await.unwrap();
    assert_eq!(api.sent.lock().unwrap().len(), 1, "the replay must not answer again");
}

#[tokio::test]
async fn an_update_claimed_but_never_finished_is_retried_then_set_aside() {
    let pool = test_pool().await;
    assert_eq!(repo::claim_update(&pool, 7).await.unwrap(), repo::Claim::Fresh);
    assert_eq!(repo::claim_update(&pool, 7).await.unwrap(), repo::Claim::Retry);
    assert_eq!(repo::claim_update(&pool, 7).await.unwrap(), repo::Claim::Retry);
    assert_eq!(repo::claim_update(&pool, 7).await.unwrap(), repo::Claim::Done, "a poison update stops replaying");
    assert_eq!(repo::claim_update(&pool, 8).await.unwrap(), repo::Claim::Fresh);
    repo::finish_update(&pool, 8).await.unwrap();
    assert_eq!(repo::claim_update(&pool, 8).await.unwrap(), repo::Claim::Done);
}

#[tokio::test]
async fn each_bot_keeps_its_own_ledger_and_outbox() {
    let pool = test_pool().await;
    // The same update id from both bots is two separate ledger rows, each handled once.
    assert_eq!(repo::claim_update_bot(&pool, repo::Bot::Candidate, 42).await.unwrap(), repo::Claim::Fresh);
    assert_eq!(repo::claim_update_bot(&pool, repo::Bot::Staff, 42).await.unwrap(), repo::Claim::Fresh);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_telegram_updates WHERE update_id = 42").fetch_one(&pool).await.unwrap();
    assert_eq!(rows, 2);
    repo::finish_update_bot(&pool, repo::Bot::Candidate, 42).await.unwrap();
    repo::finish_update_bot(&pool, repo::Bot::Staff, 42).await.unwrap();
    assert_eq!(repo::claim_update_bot(&pool, repo::Bot::Candidate, 42).await.unwrap(), repo::Claim::Done);
    assert_eq!(repo::claim_update_bot(&pool, repo::Bot::Staff, 42).await.unwrap(), repo::Claim::Done);

    // The last handled id is tracked per bot.
    repo::set_last_update_id_bot(&pool, repo::Bot::Candidate, 7).await.unwrap();
    repo::set_last_update_id_bot(&pool, repo::Bot::Staff, 9).await.unwrap();
    assert_eq!(repo::last_update_id_bot(&pool, repo::Bot::Candidate).await.unwrap(), 7);
    assert_eq!(repo::last_update_id_bot(&pool, repo::Bot::Staff).await.unwrap(), 9);

    // A staff outbox row carries a chat and no profile, and only the staff bot sees it.
    let id = repo::enqueue_staff(&pool, 321, "digest", "hello", None).await.unwrap();
    let staff_due = repo::due_bot(&pool, repo::Bot::Staff, 10).await.unwrap();
    assert!(staff_due.iter().any(|r| r.id == id && r.chat_id == Some(321) && r.profile_id.is_none()), "{staff_due:?}");
    assert!(repo::due_bot(&pool, repo::Bot::Candidate, 10).await.unwrap().iter().all(|r| r.id != id));

    // The schema refuses a staff row without a chat.
    let bad = sqlx::query("INSERT INTO mm_outbox (bot, kind, text, status, attempts, next_attempt_at, created_at, actor) VALUES ('staff','x','y','pending',0,'2000-01-01T00:00:00+00:00','2000-01-01T00:00:00+00:00','system')").execute(&pool).await;
    assert!(bad.is_err(), "a staff outbox row needs a chat_id");
}

#[tokio::test]
async fn the_candidate_admin_fallback_is_off_when_staff_is_on() {
    let pool = test_pool().await;
    let api = ScriptApi::default();
    // With the staff bot on, the daemon gives the candidate bot admin_chat_id 0, so the legacy /ops intercept never fires.
    let c = ctx(0);
    super::worker::process_update(&pool, &api, numbered(700, 900, "/ops pause"), &c).await.unwrap();
    assert!(!crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool).await.unwrap().paused);
    let audited: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_audit_log WHERE actor='operator' AND action='agent_paused'").fetch_one(&pool).await.unwrap();
    assert_eq!(audited, 0);
}

#[tokio::test]
async fn only_the_admin_chat_can_pause_and_resume() {
    let pool = test_pool().await;
    let api = ScriptApi::default();
    let c = ctx(900);
    super::worker::process_update(&pool, &api, numbered(1, 100, "/ops pause"), &c).await.unwrap();
    assert!(!crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool).await.unwrap().paused, "a stranger cannot pause");
    super::worker::process_update(&pool, &api, numbered(2, 900, "/ops pause"), &c).await.unwrap();
    assert!(crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool).await.unwrap().paused);
    super::worker::process_update(&pool, &api, numbered(3, 900, "/ops resume"), &c).await.unwrap();
    assert!(!crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool).await.unwrap().paused);
    let audited: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_audit_log WHERE actor='operator' AND action IN ('agent_paused','agent_resumed')").fetch_one(&pool).await.unwrap();
    assert_eq!(audited, 2);
}

#[tokio::test]
async fn bare_status_serves_the_candidate_and_never_ops_data() {
    let pool = test_pool().await;
    let api = ScriptApi::default();
    let c = ctx(900);
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;

    // Bare /status in a candidate chat is the person's own status, not the operator summary.
    super::worker::process_update(&pool, &api, numbered(1, 100, "/status"), &c).await.unwrap();
    let sent = api.sent.lock().unwrap().clone();
    let candidate = &sent.last().expect("a candidate status reply").1;
    assert!(!candidate.contains("Paused:") && !candidate.contains("Outbox pending"), "ops data leaked: {candidate}");
    assert!(candidate.contains("Status") && candidate.contains("Profile"), "{candidate}");

    // /ops status is honoured only in the admin chat.
    crate::staff::state::set_locale(&pool, 900, Locale::En).await.unwrap();
    super::worker::process_update(&pool, &api, numbered(2, 900, "/ops status"), &c).await.unwrap();
    let sent = api.sent.lock().unwrap().clone();
    assert!(sent.last().unwrap().1.contains("Paused:"), "{}", sent.last().unwrap().1);
    super::worker::process_update(&pool, &api, numbered(3, 100, "/ops status"), &c).await.unwrap();
    let sent = api.sent.lock().unwrap().clone();
    assert!(!sent.last().unwrap().1.contains("Paused:"), "candidate chat must not run ops commands");
}

#[tokio::test]
async fn a_reply_to_a_user_who_blocked_the_bot_stops_further_messages() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("A"))]).await;
    link(&pool, "p1", 100).await;
    let api = ScriptApi::default();
    *api.send_error.lock().unwrap() = Some(TgError::Forbidden);
    let c = ctx(0);
    super::worker::process_update(&pool, &api, numbered(10, 100, "/status"), &c).await.unwrap();
    assert!(!repo::link_by_profile(&pool, "p1").await.unwrap().unwrap().notifications_enabled);
    assert_eq!(c.status.lock().unwrap().blocked_users, 1);
}

#[tokio::test]
async fn the_supervisor_restarts_after_a_failed_start_and_reaches_running() {
    let pool = test_pool().await;
    let api = Arc::new(ScriptApi::default());
    api.me.lock().unwrap().extend([Err(TgError::Network("down".into())), Err(TgError::Network("down".into()))]);
    let alerter = test_alerter(&pool, api.clone(), 0);
    let sup = Supervisor::spawn(pool, api.clone(), std::env::temp_dir().join("mm_photos_sup"), fast(0), alerter);
    wait_for("running", || sup.state() == SupState::Running).await;
    sup.stop().await;
    assert_eq!(sup.state(), SupState::Stopped);
}

#[tokio::test]
async fn the_supervisor_restarts_a_worker_that_died_and_alerts_once_for_a_conflict_flood() {
    let pool = test_pool().await;
    let api = Arc::new(ScriptApi::default());
    api.polls.lock().unwrap().push(Err(TgError::Conflict));
    let alerter = test_alerter(&pool, api.clone(), 900);
    let sup = Supervisor::spawn(pool, api.clone(), std::env::temp_dir().join("mm_photos_sup2"), fast(900), alerter);
    wait_for("conflict alert", || api.sent.lock().unwrap().iter().any(|(c, t)| *c == 900 && t.contains("polling this bot"))).await;
    assert_eq!(sup.runtime().status().conflicts, 1);
    sup.stop().await;
    let alerts = api.sent.lock().unwrap().iter().filter(|(_, t)| t.contains("polling this bot")).count();
    assert_eq!(alerts, 1);
}

#[tokio::test]
async fn a_revoked_token_is_fatal_and_alerts_exactly_once() {
    let pool = test_pool().await;
    let api = Arc::new(ScriptApi::default());
    api.polls.lock().unwrap().push(Err(TgError::Unauthorized));
    let alerter = test_alerter(&pool, api.clone(), 900);
    let sup = Supervisor::spawn(pool, api.clone(), std::env::temp_dir().join("mm_photos_sup3"), fast(900), alerter);
    wait_for("fatal", || sup.state() == SupState::Fatal).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alerts = api.sent.lock().unwrap().iter().filter(|(c, t)| *c == 900 && t.contains("rejected the bot token")).count();
    assert_eq!(alerts, 1, "no retry storm, one alert");
    sup.stop().await;
}

#[tokio::test]
async fn admin_pause_stops_the_agent_tick_before_any_model_call_and_resume_keeps_the_work() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara Karimi"))]).await;
    sqlx::query("UPDATE mm_profiles SET status='active' WHERE id='p1'").execute(&pool).await.unwrap();
    let policy = matchmaking_core::autonomy::AutonomyPolicy::preset(matchmaking_core::autonomy::Level::L4Autonomous);
    crate::mm::autonomy_repo::AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
    MmRepository::create_rule_set(&pool, "pause rules", "", &matchmaking_core::default_ruleset(), None).await.unwrap();
    crate::agent::scheduler::scan(&pool).await.unwrap();
    let api = ScriptApi::default();
    let c = ctx(900);
    super::worker::process_update(&pool, &api, numbered(1, 900, "/pause"), &c).await.unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    crate::agent::scheduler::tick_once(&pool, &cancel).await.unwrap();
    let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls").fetch_one(&pool).await.unwrap();
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs").fetch_one(&pool).await.unwrap();
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work").fetch_one(&pool).await.unwrap();
    assert_eq!((calls, runs, work), (0, 0, 1));
    super::worker::process_update(&pool, &api, numbered(2, 900, "/resume"), &c).await.unwrap();
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work").fetch_one(&pool).await.unwrap();
    assert_eq!(work, 1);
}

async fn sandbox_pool() -> (crate::database::manager::DatabaseManager, SqlitePool) {
    let path = std::env::var("MW_SANDBOX_CONFIG").expect("MW_SANDBOX_CONFIG");
    let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let loaded = crate::runtime::config::load(Some(std::path::Path::new(&path)), &env);
    let config = loaded.config;
    crate::runtime::config::export_db_key_from_file(&config.server.data_dir, &env).unwrap();
    let manager = crate::runtime::provision::open_and_seed(&config).await.unwrap();
    let pool = manager.pool().clone();
    (manager, pool)
}

#[tokio::test]
#[ignore]
async fn sandbox_seed_blocked_bot_candidate() {
    let (manager, pool) = sandbox_pool().await;
    make_profile(&pool, "blocktest", &[("full_name", txt("Block Test"))]).await;
    let invite = repo::create_invite(&pool, "blocktest").await.unwrap();
    println!("INVITE {}", invite.code);
    let _ = manager.cleanup().await;
}

#[tokio::test]
#[ignore]
async fn sandbox_enqueue_for_blocked_bot_candidate() {
    let (manager, pool) = sandbox_pool().await;
    for n in 0..3 {
        repo::enqueue(&pool, "blocktest", "note", &format!("blocked-bot check {n}"), None, None).await.unwrap();
    }
    println!("ENQUEUED 3");
    let _ = manager.cleanup().await;
}

#[tokio::test]
#[ignore]
async fn sandbox_show_blocked_bot_candidate_link() {
    let (manager, pool) = sandbox_pool().await;
    let link = repo::link_by_profile(&pool, "blocktest").await.unwrap();
    println!("LINK chat={:?} consented={:?}", link.as_ref().map(|l| l.chat_id), link.as_ref().map(|l| l.consented));
    let _ = manager.cleanup().await;
}

#[tokio::test]
#[ignore]
async fn sandbox_seed_agent_work() {
    let (manager, pool) = sandbox_pool().await;
    let probe = std::env::var("MW_PROBE_ID").unwrap_or_else(|_| "agentprobe".into());
    let mut profile = Profile::new(&probe);
    profile.set("full_name", txt("Synthetic Probe"), Provenance::Matchmaker);
    crate::mm::intake_repo::IntakeRepo::insert_profile_with_note(&pool, &profile, &format!("{probe}-batch"), "Synthetic test person, 30 years old, likes hiking and cooking, looking for a calm partner.", "probe").await.unwrap();
    crate::agent::scheduler::enqueue_batch(&pool, &format!("{probe}-batch")).await.unwrap();
    println!("SEEDED");
    let _ = manager.cleanup().await;
}

#[tokio::test]
#[ignore]
async fn sandbox_count_model_calls() {
    let (manager, pool) = sandbox_pool().await;
    let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls").fetch_one(&pool).await.unwrap();
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_runs").fetch_one(&pool).await.unwrap();
    println!("CALLS {calls} RUNS {runs}");
    let _ = manager.cleanup().await;
}

#[tokio::test]
#[ignore]
async fn sandbox_show_run_state() {
    let (manager, pool) = sandbox_pool().await;
    let paused = crate::mm::autonomy_repo::AutonomyRepo::load_policy(&pool).await.unwrap().paused;
    let rows: Vec<(String, Option<String>)> = sqlx::query_as("SELECT status, stop_reason FROM mm_agent_runs ORDER BY rowid").fetch_all(&pool).await.unwrap_or_default();
    println!("STATE paused={paused} runs={rows:?}");
    let _ = manager.cleanup().await;
}

/// Operator-only probe for the Phase 5 contact-exchange gap: move a match one matchmaker transition forward.
#[tokio::test]
#[ignore]
async fn sandbox_transition_match() {
    let (manager, pool) = sandbox_pool().await;
    let id = std::env::var("MW_MATCH_ID").expect("MW_MATCH_ID");
    let wanted = std::env::var("MW_TO_STATUS").expect("MW_TO_STATUS");
    let status: MatchStatus = serde_json::from_value(json!(wanted)).expect("MW_TO_STATUS is a match status");
    let result = crate::mm::match_commands::transition_match_as(
        &pool,
        matchmaking_core::autonomy::Actor::Matchmaker,
        &id,
        status,
        None,
        None,
        None,
        Locale::En,
    )
    .await;
    println!("TRANSITION {id} -> {wanted}: {result:?}");
    let _ = manager.cleanup().await;
}

// ------------------------------------------------------------------ self-service registration
//
// The wizard lives in `registration.rs`. These tests drive it through real updates, exactly as Telegram would, and
// cover admission, the happy path, resuming, stopping, guard rails, draft isolation and reminders.

/// Open registration for the test, send a bare `/start`, and return the draft profile id.
async fn start_registration(pool: &SqlitePool, chat: i64) -> String {
    repo::set_meta(pool, "telegram_open_registration", "1").await.unwrap();
    let profile_id = uuid::Uuid::new_v4().to_string();
    MmRepository::insert_profile_with_status(pool, &matchmaking_core::Profile::new(&profile_id), "draft").await.unwrap();
    repo::create_link(pool, &profile_id, chat, chat, Some("candidate"), matchmaking_core::Locale::Fa).await.unwrap();
    sqlx::query("INSERT INTO mm_registrations (chat_id, telegram_user_id, profile_id, state, locale, challenge, started_at, updated_at)
        VALUES (?, ?, ?, 'awaiting_challenge', 'fa', '00000000000000000000000000000000', ?, ?)
        ON CONFLICT(chat_id) DO UPDATE SET profile_id=excluded.profile_id, state=excluded.state, challenge=excluded.challenge, started_at=excluded.started_at, updated_at=excluded.updated_at")
        .bind(chat).bind(chat).bind(&profile_id).bind(repo::now_str()).bind(repo::now_str()).execute(pool).await.unwrap();
    profile_id
}

async fn start_onboarding(pool: &SqlitePool, chat: i64) -> Vec<Reply> {
    say(pool, chat, "/start").await;
    press(pool, chat, "lang:fa").await
}

/// The nonce carried by the "I am a person" button.
fn challenge_nonce(replies: &[Reply]) -> String {
    first_keyboard(replies)
        .unwrap()
        .iter()
        .flatten()
        .find_map(|b| b.callback_data.strip_prefix("reg:human:").map(str::to_string))
        .expect("a registration challenge button")
}

/// Answer the current registration question according to the field's kind: text for text/number, a button otherwise.
async fn answer(pool: &SqlitePool, chat: i64, key: &str, value: Value) -> Vec<Reply> {
    // Answering a long registration instantly would trip the per-minute anti-abuse limit; reset its window.
    sqlx::query("DELETE FROM mm_registration_events WHERE chat_id = ? AND kind = 'message'").bind(chat).execute(pool).await.unwrap();
    let reg = MmRepository::registry(pool).await.unwrap();
    let def = reg.get(key).unwrap().clone();
    match &def.kind {
        matchmaking_core::FieldKind::Bool => {
            let on = matches!(value, Value::Bool(true));
            press(pool, chat, &format!("edit:b:{}", if on { 1 } else { 0 })).await
        }
        matchmaking_core::FieldKind::Choice(opts) => {
            let Value::Text(chosen) = &value else { panic!("choice needs text") };
            let i = opts.iter().position(|o| o == chosen).unwrap();
            press(pool, chat, &format!("edit:c:{i}")).await
        }
        matchmaking_core::FieldKind::MultiChoice(opts) => {
            let Value::List(chosen) = &value else { panic!("multi-choice needs a list") };
            for item in chosen {
                let i = opts.iter().position(|o| o == item).unwrap();
                press(pool, chat, &format!("edit:m:{i}")).await;
            }
            press(pool, chat, "edit:done").await
        }
        _ => match value {
            Value::Text(s) => say(pool, chat, &s).await,
            Value::Num(n) => say(pool, chat, &n.to_string()).await,
            _ => panic!("unsupported answer value"),
        },
    }
}

/// Every required top-level field that applies (no children, no Big Five) in registry order, as a candidate
/// would answer it. `age` and `children_count` are derived and never asked.
fn required_answers() -> Vec<(&'static str, Value)> {
    vec![
        ("full_name", txt("Sara Karimi")),
        ("gender", txt("female")),
        ("date_of_birth", txt("1370/10/12")),
        ("province", txt("Fars")),
        ("city", txt("Shiraz")),
        ("birth_province", txt("Fars")),
        ("birth_city", txt("Shiraz")),
        ("family_origin", txt("Shiraz")),
        ("phone", txt("09123456789")),
        ("height_cm", Value::Num(165.0)),
        ("weight_kg", Value::Num(60.0)),
        ("marital_status", txt("never_married")),
        ("has_children", Value::Bool(false)),
        ("accepts_children", Value::Bool(true)),
        ("siblings_count", Value::Num(2.0)),
        ("father_occupation", txt("Teacher")),
        ("mother_occupation", txt("Nurse")),
        ("education", txt("master")),
        ("employment_status", txt("employed")),
        ("occupation", txt("Engineer")),
        ("financial_situation", txt("stable")),
        ("religion", txt("Islam")),
        ("religiosity", txt("moderate")),
        ("smoking", txt("never")),
        ("health_notes", txt("None")),
        ("lifestyle_notes", txt("Active")),
        ("about", txt("I love hiking.")),
    ]
}

/// The candidate profile template, filled in, as a person would paste it.
fn candidate_template_text() -> String {
    r#"🌷نام و نام خانوادگی : مهسا قویمی
🌷سن: ۳۷
🌷تاریخ تولد: ۱/۱/۶۸
🌷تحصیلات: کارشناسی مهندسی صنایع
🌷وضعیت و نوع شغل: شرکت خصوصی نفتی
🌷قد: ۱۶۵
🌷وزن: ۶۴
🌷اعتقادات مذهبی: معمولی
🌷سابقه ازدواج: ندارم
🌷تعداد فرزند: ۰
🌷تعداد خواهر و برادر: ۲ خواهر و ۱ برادر
🌷شغل پدر: بازنشسته
🌷شغل مادر: خانه دار
🌷محل تولد: تهران
🌷اصالت: تهران
🌷وضعیت سلامتی شما: سالم
🌷میزان استفاده از سیگار: خیر
🌷توضیحاتی در مورد شرایط مالی خودم: شاغل هستم و درآمد قابل قبول
🌷استان و شهر محل سکونت خودم: تهران
🌷مشخصات روانشناختی خودم: مسئولیت پذیر و مهربان
🌸مشخصاتی که تمایل دارم همسرم داشته باشد: فردی مهربان و صادق
🌷شماره خط اصلی من: ۰۹۱۲۳۴۵۶۷۸۹
🌷شماره تلگرام من: ۰۹۱۲۳۴۵۶۷۸۹
🌷آی دی من در تلگرام: @mahsa
🌷تاریخ تکمیل این پروفایل: ۱۴۰۳/۰۵/۱۲
🌷عکس من 👇"#
        .to_string()
}

/// Answer every required question, skip the optional partner-preference section, and stop on the review gate.
async fn answer_to_review(pool: &SqlitePool, chat: i64) -> Vec<Reply> {
    for (key, value) in required_answers() {
        answer(pool, chat, key, value).await;
    }
    skip_partner_and_review(pool, chat).await
}

/// Skip the optional partner section (the wizard is already on it) and stop on the review gate.
async fn skip_partner_and_review(pool: &SqlitePool, chat: i64) -> Vec<Reply> {
    let mut review = press(pool, chat, "edit:skipsec").await;
    let has_confirm = |r: &[Reply]| {
        first_keyboard(r).map_or(false, |kb| {
            kb.iter()
                .flatten()
                .any(|b| b.callback_data == "edit:finish" || b.callback_data.ends_with(":finish"))
        })
    };
    if !has_confirm(&review) {
        // The required photo step sits between the last section and the review.
        handle_update(pool, photo(chat, &format!("review-photo-{chat}"), None)).await.unwrap();
        review = press(pool, chat, "reg:photo:done").await;
    }
    assert!(has_confirm(&review), "the review gate offers a confirm button: {}", texts(&review));
    review
}

/// Walk the whole registration through the review gate and confirm it.
async fn finish_registration(pool: &SqlitePool, chat: i64) -> Vec<Reply> {
    answer_to_review(pool, chat).await;
    press(pool, chat, "edit:finish").await
}

/// Confirm the review gate after the required answers were already supplied.
async fn confirm_review(pool: &SqlitePool, chat: i64) -> Vec<Reply> {
    skip_partner_and_review(pool, chat).await;
    press(pool, chat, "edit:finish").await
}

/// Start a registration and walk it through language, challenge and consent, stopping at the first question.
async fn registration_through_consent(pool: &SqlitePool, chat: i64) -> String {
    registration_through_consent_in(pool, chat, "en").await
}

async fn registration_through_consent_in(pool: &SqlitePool, chat: i64, lang: &str) -> String {
    repo::set_meta(pool, "telegram_open_registration", "1").await.unwrap();
    let start = start_onboarding(pool, chat).await;
    let nonce = challenge_nonce(&start);
    press(pool, chat, &format!("reg:human:{nonce}")).await;
    let consent = press(pool, chat, "reg:consent:y").await;
    assert!(first_keyboard(&consent).is_none());
    assert!(repo::link_by_chat(pool, chat).await.unwrap().is_none());
    let registration = say(pool, chat, "09351234567").await;
    let rendered = texts(&registration);
    let welcome = rendered.find("پاسخ به پرسش‌ها").expect("welcome offers the wizard");
    let template = rendered.find(&super::render::profile_template_text(Locale::Fa)).expect("welcome supplies the template");
    assert!(welcome < template);
    assert!(rendered[..template].contains("ارسال پروفایل کامل"));
    let link = repo::link_by_chat(pool, chat).await.unwrap().unwrap();
    repo::set_language(pool, &link.profile_id, matchmaking_core::Locale::parse(lang).unwrap()).await.unwrap();
    link.profile_id
}

/// A message with no `from.username`, as Telegram sends for accounts that never set one.
fn msg_no_username(chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({"update_id": 11, "message": {"message_id": 12, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"}, "text": text}})).unwrap()
}

/// A shared contact, as Telegram sends after the request-contact button is tapped.
fn contact_update(chat: i64, phone: &str) -> Update {
    serde_json::from_value(json!({"update_id": 12, "message": {"message_id": 30, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"},
        "contact": {"phone_number": phone, "user_id": chat, "first_name": "Sara"}}})).unwrap()
}

async fn share_contact(pool: &SqlitePool, chat: i64, phone: &str) -> Vec<Reply> {
    handle_update(pool, contact_update(chat, phone)).await.unwrap()
}

#[tokio::test]
async fn identity_review_notifies_unlinked_candidates_with_retry() {
    let pool = test_pool().await;
    let api = MockApi::default();
    let context = ctx(0);
    for (chat_id, action) in [(100_i64, "new"), (200, "code")] {
        sqlx::query("INSERT INTO mm_onboarding_sessions (chat_id, telegram_user_id, state, challenge, created_at, updated_at)
            VALUES (?, ?, 'review', 'test', datetime('now'), datetime('now'))")
            .bind(chat_id).bind(chat_id).execute(&pool).await.unwrap();
        super::registration::resolve_identity_review(&pool, chat_id, action, None, Some(900)).await.unwrap();
    }
    api.script(vec![Err(TgError::Network("offline".into())), Ok(1)]);
    let first = super::worker::flush_outbox(&pool, &api, &context.store).await.unwrap();
    assert_eq!((first.sent, first.retried), (1, 1));
    sqlx::query("UPDATE mm_onboarding_notices SET next_attempt_at = '2000-01-01' WHERE status = 'pending'")
        .execute(&pool).await.unwrap();
    assert_eq!(super::worker::flush_outbox(&pool, &api, &context.store).await.unwrap().sent, 1);
    assert_eq!(super::worker::flush_outbox(&pool, &api, &context.store).await.unwrap().sent, 0);
    let sent = api.sent.lock().unwrap();
    assert!(sent.contains(&(100, super::registration::identity_decision_text("approved_new", Locale::Fa).to_owned())));
    assert!(sent.contains(&(200, super::registration::identity_decision_text("code_required", Locale::Fa).to_owned())));
}

#[tokio::test]
async fn identity_review_links_once_and_saves_the_notice() {
    let pool = test_pool().await;
    make_profile(&pool, "existing", &[]).await;
    sqlx::query("INSERT INTO mm_onboarding_sessions (chat_id, telegram_user_id, state, challenge, candidate_profile_ids, created_at, updated_at)
        VALUES (100, 100, 'review', 'test', '[\"existing\"]', datetime('now'), datetime('now'))")
        .execute(&pool).await.unwrap();
    super::registration::resolve_identity_review(&pool, 100, "link", Some("existing"), Some(900)).await.unwrap();
    assert!(super::registration::resolve_identity_review(&pool, 100, "link", Some("existing"), Some(900)).await.is_err());
    let linked = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    assert!(linked.consented);
    assert_eq!(linked.profile_id, "existing");
    assert_eq!(repo::outbox_for_profile(&pool, "existing", 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn reconnect_replays_delivery_without_resaving_a_template() {
    let pool = test_pool().await;
    make_profile(&pool, "existing", &[]).await;
    link(&pool, "existing", 100).await;
    let context = ctx(0);
    let api = MockApi::default();
    api.script(vec![Err(TgError::Network("offline".into()))]);
    let template = candidate_template_text();
    let first = numbered(500, 100, &template);
    super::worker::process_update(&pool, &api, first.clone(), &context).await.unwrap();
    super::worker::process_update(&pool, &api, first, &context).await.unwrap();
    super::worker::process_update(&pool, &api, numbered(501, 100, &template), &context).await.unwrap();
    let applications: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_template_applications")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(applications, 1);
    let rows = repo::outbox_for_profile(&pool, "existing", 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.kind == "direct_reply").count(), 1);
    sqlx::query("UPDATE mm_outbox SET next_attempt_at = '2000-01-01' WHERE kind = 'direct_reply'").execute(&pool).await.unwrap();
    assert_eq!(super::worker::flush_outbox(&pool, &api, &context.store).await.unwrap().sent, 1);
    let inbox = texts(&say(&pool, 100, "/start").await);
    assert!(inbox.contains("Profile template saved"), "{inbox}");
}

#[tokio::test]
async fn failed_template_continuation_is_queued_once_per_job_reply() {
    let pool = test_pool().await;
    make_profile(&pool, "existing", &[]).await;
    link(&pool, "existing", 100).await;
    let api = MockApi::default();
    api.script(vec![Err(TgError::Network("offline".into())); 2]);
    let replies = [Reply::text(100, "Continue your profile")];
    for _ in 0..2 {
        super::candidate_jobs::deliver_continuation(&pool, &api, 42, &replies).await.unwrap();
    }
    let rows = repo::outbox_for_profile(&pool, "existing", 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "Continue your profile");
}

#[tokio::test]
async fn direct_reply_retry_is_deduplicated_for_the_original_chat() {
    let pool = test_pool().await;
    make_profile(&pool, "existing", &[]).await;
    link(&pool, "existing", 100).await;
    for _ in 0..2 {
        repo::enqueue_reply_retry(&pool, repo::Bot::Candidate, 20, 0, 100, "Saved", None).await.unwrap();
    }
    let rows = repo::outbox_for_profile(&pool, "existing", 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].chat_id, Some(100));
    assert_eq!(rows[0].text, "Saved");
}

#[tokio::test]
async fn weak_or_ambiguous_identity_matches_go_to_review() {
    for (input, profile_count, already_linked, match_type) in [
        ("09121234567", 2, false, "Multiple matches"),
        ("09351234567", 1, false, "Telegram username"),
        ("Full name: Private Name\nDate of birth: 1992-07-19", 1, false, "Name and birth date"),
        ("09121234567", 1, true, "Phone and Telegram username"),
    ] {
        let pool = test_pool().await;
        for id in ["existing", "duplicate"].into_iter().take(profile_count) {
            let mut fields = vec![("full_name", txt("Private Name")), ("date_of_birth", txt("1992-07-19"))];
            if !input.contains('\n') {
                fields.push(("telegram_username", txt("test_user")));
            }
            if input == "09121234567" {
                fields.push(("phone", txt("+989121234567")));
            }
            make_profile(&pool, id, &fields).await;
        }
        if already_linked {
            link(&pool, "existing", 200).await;
        }
        let start = start_onboarding(&pool, 100).await;
        press(&pool, 100, &format!("reg:human:{}", challenge_nonce(&start))).await;
        press(&pool, 100, "reg:consent:y").await;
        let replies = texts(&say(&pool, 100, input).await);
        assert!(replies.contains("درخواست شما را بررسی می‌کند"), "{input}: {replies}");
        assert!(!replies.contains("Private Name"));
        assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
        let review = super::registration::identity_reviews(&pool).await.unwrap().pop().unwrap();
        assert_eq!(review.match_type, match_type);
        assert_eq!(review.profile_ids.len(), profile_count);
    }
}

#[tokio::test]
async fn failed_candidate_write_is_reported_without_saving() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    let api = MockApi::default();
    let context = ctx(0);
    sqlx::query("CREATE TRIGGER reject_profile_write BEFORE UPDATE OF data ON mm_profiles BEGIN SELECT RAISE(ABORT, 'write refused'); END")
        .execute(&pool).await.unwrap();
    let update = numbered(800, 100, "Test Candidate");
    super::worker::process_update(&pool, &api, update.clone(), &context).await.unwrap();
    super::worker::process_update(&pool, &api, update, &context).await.unwrap();
    let sent = api.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].1.contains("Couldn’t save"));
    assert!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().profile.get("full_name").is_none());

    sqlx::query("DROP TABLE mm_profile_photos").execute(&pool).await.unwrap();
    super::worker::process_update(&pool, &api, numbered(801, 100, "/profile"), &context).await.unwrap();
    let sent = api.sent.lock().unwrap();
    assert!(sent.last().unwrap().1.contains("Couldn’t finish that."));
    assert!(sent.last().unwrap().1.contains(&format!("Ref {}", super::user_error::reference_id(801))));
    assert!(!sent.last().unwrap().1.contains("Not saved"));
}

#[tokio::test]
async fn menu_resumes_phone_onboarding_and_pauses_registration_questions() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let start = start_onboarding(&pool, 100).await;
    press(&pool, 100, &format!("reg:human:{}", challenge_nonce(&start))).await;
    let phone_prompt = press(&pool, 100, "reg:consent:y").await;
    assert_eq!(texts(&say(&pool, 100, "/menu").await), texts(&phone_prompt));
    let question = say(&pool, 100, "09351234567").await;
    let before = repo::get_state(&pool, 100).await.unwrap().unwrap();
    let menu = texts(&say(&pool, 100, "/menu").await);
    assert!(menu.starts_with("<b>منو</b>"), "{menu}");
    assert!(!menu.contains('؟') && !menu.contains("پیش‌نویس"), "{menu}");
    let after = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(after["paused"], true);
    assert_ne!(before["rev"], after["rev"]);
    assert_eq!(before["queue"], after["queue"]);
    let resumed = say(&pool, 100, "/start").await;
    assert!(texts(&question).ends_with(&texts(&resumed)), "{}", texts(&resumed));
    let pause = first_keyboard(&resumed).unwrap().into_iter().flatten()
        .find(|button| button.text == "توقف موقت").unwrap();
    assert!(texts(&press(&pool, 100, &pause.callback_data).await)
        .contains("پیش‌نویس شما ذخیره شد. برای ادامه این دستور را بفرستید:\n/start"));
    assert_eq!(texts(&say(&pool, 100, "/menu").await), menu);
}

#[tokio::test]
async fn legacy_phone_keyboard_is_cleared_once() {
    let pool = test_pool().await;
    let api = MockApi::default();
    sqlx::query("INSERT INTO mm_onboarding_sessions (chat_id, telegram_user_id, state, challenge, created_at, updated_at)
        VALUES (100, 100, 'contact', 'test', datetime('now'), datetime('now'))")
        .execute(&pool).await.unwrap();
    api.script(vec![Err(TgError::Network("offline".into()))]);
    super::worker::clear_legacy_phone_keyboards(&pool, &api).await.unwrap();
    let context = ctx(0);
    super::worker::process_update(&pool, &api, numbered(801, 100, "/menu"), &context).await.unwrap();
    super::worker::process_update(&pool, &api, numbered(802, 100, "/menu"), &context).await.unwrap();
    let cleared: i64 = sqlx::query_scalar("SELECT keyboard_cleared FROM mm_onboarding_sessions WHERE chat_id = 100")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(cleared, 1);
    assert_eq!(api.sent.lock().unwrap().iter().filter(|(_, text)| text.ends_with("\n/menu")).count(), 1);
}

#[tokio::test]
async fn onboarding_checks_phone_and_private_answers_before_linking() {
    for (chat, last_answer, expected_link) in [(100, "۲", true), (200, "۱", false)] {
        let pool = test_pool().await;
        make_profile(&pool, "existing", &[
            ("full_name", txt("Hidden Name")),
            ("phone", txt("+989121234567")),
            ("city", txt("کرج")),
            ("birth_city", txt("تهران")),
            ("siblings_count", Value::Num(2.0)),
        ]).await;
        let start = start_onboarding(&pool, chat).await;
        press(&pool, chat, &format!("reg:human:{}", challenge_nonce(&start))).await;
        press(&pool, chat, "reg:consent:y").await;
        let challenge = texts(&say(&pool, chat, "۰۹۱۲۱۲۳۴۵۶۷").await);
        assert!(challenge.contains("محل سکونت"), "{challenge}");
        assert!(!challenge.contains("کرج") && !challenge.contains("Hidden"));
        assert!(repo::link_by_chat(&pool, chat).await.unwrap().is_none());
        say(&pool, chat, "كر ج").await;
        say(&pool, chat, "تهران").await;
        say(&pool, chat, last_answer).await;
        assert_eq!(repo::link_by_chat(&pool, chat).await.unwrap().is_some(), expected_link);
        if !expected_link {
            let rest = say(&pool, chat, "/start").await;
            assert!(texts(&rest).contains("درخواست شما را بررسی می‌کند"));
            let lock: String = sqlx::query_scalar("SELECT locked_until FROM mm_onboarding_sessions WHERE chat_id = ?")
                .bind(chat).fetch_one(&pool).await.unwrap();
            assert!(lock > repo::now_str());
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_profiles").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
    }
}

#[tokio::test]
async fn onboarding_relinks_a_verified_account_without_creating_a_profile() {
    let pool = test_pool().await;
    make_profile(&pool, "existing", &[]).await;
    link(&pool, "existing", 100).await;
    repo::delete_link(&pool, "existing").await.unwrap();
    let start = start_onboarding(&pool, 100).await;
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
    press(&pool, 100, &format!("reg:human:{}", challenge_nonce(&start))).await;
    let consent = press(&pool, 100, "reg:consent:y").await;
    assert!(first_keyboard(&consent).is_none());
    say(&pool, 100, "09351234567").await;
    let attached = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    assert_eq!(attached.profile_id, "existing");
    assert!(attached.consented);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_profiles").fetch_one(&pool).await.unwrap();
    assert_eq!(count, 1);
}

async fn registration_state(pool: &SqlitePool, chat: i64) -> String {
    sqlx::query_scalar("SELECT state FROM mm_registrations WHERE chat_id = ?").bind(chat).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn registration_is_off_until_the_operator_opens_it() {
    let pool = test_pool().await;
    let start = start_onboarding(&pool, 100).await;
    press(&pool, 100, &format!("reg:human:{}", challenge_nonce(&start))).await;
    press(&pool, 100, "reg:consent:y").await;
    let replies = say(&pool, 100, "09351234567").await;
    assert_eq!(texts(&replies), super::render::unlinked_text(matchmaking_core::Locale::Fa));
    let registrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations").fetch_one(&pool).await.unwrap();
    assert_eq!(registrations, 0);
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());

    let profile = registration_through_consent(&pool, 100).await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "draft");
    assert_eq!(registration_state(&pool, 100).await, "collecting");
    let link = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    assert_eq!(link.profile_id, profile);
    assert!(link.consented);
}

#[tokio::test]
async fn registration_happy_path_activates_the_profile_and_queues_work() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    assert_eq!(registration_state(&pool, 100).await, "collecting");

    let last = finish_registration(&pool, 100).await;
    let done = texts(&last);
    assert!(done.contains("profile was saved"), "{done}");

    let (state, completed): (String, Option<String>) = sqlx::query_as("SELECT state, completed_at FROM mm_registrations WHERE chat_id = ?")
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "complete");
    assert!(completed.is_some(), "completed_at is stamped");
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none(), "the wizard state is cleared");

    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "active");
    for (key, _) in required_answers() {
        assert_eq!(stored.profile.fields.get(key).map(|f| f.source), Some(Provenance::User), "{key} came from the candidate");
    }
    let dob = match stored.profile.get("date_of_birth") {
        Some(Value::Text(dob)) => dob.clone(),
        other => panic!("expected a stored birth date, got {other:?}"),
    };
    assert_eq!(dob, "1992-01-02", "Jalali input is stored as canonical ISO");
    assert_eq!(
        stored.profile.get("age"),
        Some(&Value::Num(matchmaking_core::age_from_date(&dob).unwrap() as f64)),
        "age is derived from the birth date"
    );
    assert_eq!(stored.profile.get("children_count"), Some(&Value::Num(0.0)));
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_one(&pool).await.unwrap();
    assert_eq!(work, 1);

    let (actor, detail): (String, Option<String>) = sqlx::query_as("SELECT actor, detail FROM mm_audit_log WHERE action = 'register_profile' AND entity_id = ?")
        .bind(&profile)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(actor, "candidate");
    assert!(detail.is_none());
    let consent_detail: Option<String> = sqlx::query_scalar("SELECT detail FROM mm_audit_log WHERE action = 'telegram_consent' AND entity_id = ?")
        .bind(&profile)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(consent_detail.as_deref(), Some("v4"));
}

#[tokio::test]
async fn editing_mid_registration_activates_the_profile_and_queues_registration() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    // Answer a couple of fields through the wizard, then switch to `/edit`.
    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;
    answer(&pool, 100, "gender", txt("female")).await;
    say(&pool, 100, "/edit").await;
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(super::engine::state_str(&st, "current").as_deref(), Some("date_of_birth"), "the edit continues the same queue");

    for (key, value) in required_answers().into_iter().skip(2) {
        answer(&pool, 100, key, value).await;
    }
    let last = confirm_review(&pool, 100).await;
    let done = texts(&last);
    assert!(done.contains("profile was saved"), "{done}");

    let (state, completed): (String, Option<String>) = sqlx::query_as("SELECT state, completed_at FROM mm_registrations WHERE chat_id = ?")
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "complete");
    assert!(completed.is_some(), "completed_at is stamped");
    assert!(repo::get_state(&pool, 100).await.unwrap().is_none(), "the wizard state is cleared");

    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "active");
    for (key, _) in required_answers() {
        assert_eq!(stored.profile.fields.get(key).map(|f| f.source), Some(Provenance::User), "{key} came from the candidate");
    }
    let work: Vec<String> = sqlx::query_scalar("SELECT reason FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_all(&pool).await.unwrap();
    assert_eq!(work, vec!["registration".to_string()], "exactly one registration work row");
    let actor: String = sqlx::query_scalar("SELECT actor FROM mm_audit_log WHERE action = 'register_profile' AND entity_id = ?")
        .bind(&profile)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(actor, "candidate");

    // A second `/edit` shows the change menu and does not activate or enqueue again.
    let again = texts(&say(&pool, 100, "/edit").await);
    assert!(again.contains("Which section would you like to edit?"), "{again}");
    let work_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_one(&pool).await.unwrap();
    assert_eq!(work_after, 1);
}

#[tokio::test]
async fn editing_mid_registration_with_a_skip_keeps_the_draft() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    // Skip the first required field, then answer the rest: the wizard ends incomplete but stays collecting.
    press(&pool, 100, "edit:skip").await;
    for (key, value) in required_answers().into_iter().skip(1) {
        answer(&pool, 100, key, value).await;
    }
    skip_partner_and_review(&pool, 100).await;
    // Confirming the review cannot finish an incomplete profile.
    let msg = texts(&press(&pool, 100, "edit:finish").await);
    assert!(msg.contains("Full name: missing"), "{msg}");
    assert_eq!(registration_state(&pool, 100).await, "collecting");

    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "draft");
    assert!(stored.profile.get("full_name").is_none(), "the skipped field stays empty");
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_one(&pool).await.unwrap();
    assert_eq!(work, 0);
}

#[tokio::test]
async fn registration_sweep_activates_a_complete_draft() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    // A complete profile whose registration row is still stuck in collecting.
    let mut stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    for (key, value) in required_answers() {
        stored.profile.set(key, value, Provenance::User);
    }
    stored.profile.set("telegram_username", txt("test_user"), Provenance::User);
    stored.profile.set("date_of_birth", txt("1992-01-02"), Provenance::User);
    stored.profile.set("age", Value::Num(matchmaking_core::age_from_date("1992-01-02").unwrap() as f64), Provenance::User);
    stored.profile.set("children_count", Value::Num(0.0), Provenance::User);
    MmRepository::update_profile_data(&pool, &stored.profile).await.unwrap();
    assert_eq!(registration_state(&pool, 100).await, "collecting");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "draft");

    // A photo is required for completion; give the draft one.
    handle_update(&pool, photo(100, "sweep-photo", None)).await.unwrap();
    // Simulate a crash after the review confirm: the state is stamped `confirmed` but the row was never completed.
    repo::set_state(&pool, 100, &json!({"flow": "register", "step": "confirmed", "section": 5, "sections": [], "queue": [], "multi": []}))
        .await
        .unwrap();
    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 1);

    let (state, completed): (String, Option<String>) = sqlx::query_as("SELECT state, completed_at FROM mm_registrations WHERE chat_id = ?")
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "complete");
    assert!(completed.is_some(), "completed_at is stamped");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "active");
    let work: Vec<String> = sqlx::query_scalar("SELECT reason FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_all(&pool).await.unwrap();
    assert_eq!(work, vec!["registration".to_string()]);
    assert_eq!(repo::count_kind(&pool, &profile, "registration_complete", None).await.unwrap(), 1);
    assert_eq!(repo::count_kind(&pool, &profile, "registration_reminder", None).await.unwrap(), 0);

    // The row is no longer collecting, so a second sweep is a no-op.
    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 0);
    let work_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE profile_id = ?").bind(&profile).fetch_one(&pool).await.unwrap();
    assert_eq!(work_after, 1);
}

#[tokio::test]
async fn registration_resumes_instead_of_starting_over() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    // Answer the first question so the wizard is in the middle of the queue.
    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;
    let before = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(super::engine::state_str(&before, "current").as_deref(), Some("gender"));

    let r = say(&pool, 100, "/start").await;
    assert!(texts(&r).contains("Gender"), "the same question is asked again: {}", texts(&r));
    let after = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(super::engine::state_str(&after, "current").as_deref(), Some("gender"));
    assert_eq!(super::engine::state_list(&after, "queue"), super::engine::state_list(&before, "queue"));

    let profiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profiles").fetch_one(&pool).await.unwrap();
    let registrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations").fetch_one(&pool).await.unwrap();
    assert_eq!((profiles, registrations), (1, 1), "a duplicate /start never creates a second draft");
    let link = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    assert_eq!(link.profile_id, profile);
}

#[tokio::test]
async fn stop_archives_the_draft_and_a_later_start_begins_again() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;

    let r = texts(&say(&pool, 100, "/stop").await);
    assert!(r.contains("stopped your registration"), "{r}");
    let (state, archived): (String, Option<String>) = sqlx::query_as("SELECT state, archived_at FROM mm_registrations WHERE chat_id = ?")
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "abandoned");
    assert!(archived.is_some());
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "deactivated");
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());

    let fresh = start_registration(&pool, 100).await;
    assert_ne!(fresh, profile);
    assert_eq!(MmRepository::get_profile(&pool, &fresh).await.unwrap().unwrap().status, "draft");
    assert_eq!(registration_state(&pool, 100).await, "awaiting_challenge");
}

#[tokio::test]
async fn declining_consent_deletes_everything_about_the_draft() {
    let pool = test_pool().await;
    let profile = start_registration(&pool, 100).await;
    let r = press(&pool, 100, "reg:lang:en").await;
    let nonce = challenge_nonce(&r);
    press(&pool, 100, &format!("reg:human:{nonce}")).await;
    let r = texts(&press(&pool, 100, "reg:consent:n").await);
    assert!(r.contains("unlinked this chat"), "{r}");

    assert!(MmRepository::get_profile(&pool, &profile).await.unwrap().is_none());
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
    let registrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations WHERE profile_id = ?").bind(&profile).fetch_one(&pool).await.unwrap();
    assert_eq!(registrations, 0);
    let actor: String = sqlx::query_scalar("SELECT actor FROM mm_audit_log WHERE action = 'registration_declined' AND entity_id = ?")
        .bind(&profile)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(actor, "candidate");
}

#[tokio::test]
async fn registration_buttons_are_checked_against_the_stored_state() {
    let pool = test_pool().await;
    // A wrong challenge nonce changes nothing.
    start_registration(&pool, 100).await;
    press(&pool, 100, "reg:lang:en").await;
    let r = texts(&press(&pool, 100, "reg:human:deadbeefdeadbeefdeadbeefdeadbeef").await);
    assert!(r.contains("no longer open"), "{r}");
    assert_eq!(registration_state(&pool, 100).await, "awaiting_challenge");
    // Consent cannot be given out of order.
    let r = texts(&press(&pool, 100, "reg:consent:y").await);
    assert!(r.contains("no longer open"), "{r}");
    assert_eq!(registration_state(&pool, 100).await, "awaiting_challenge");
    // Buttons work before consent: that is the whole point of the wizard.
    let r = press(&pool, 100, "reg:lang:fa").await;
    assert_eq!(challenge_nonce(&r).len(), 32);
    assert_eq!(registration_state(&pool, 100).await, "awaiting_challenge");

    // After completion every registration button offers recovery; nothing changes.
    let profile = registration_through_consent(&pool, 200).await;
    let completion = finish_registration(&pool, 200).await;
    assert!(
        !completion.iter().any(|reply| matches!(reply, Reply::Send { keyboard: Some(kb), .. }
            if kb.iter().flatten().any(|b| b.callback_data.starts_with("reg:")))),
        "the completion reply carries no registration buttons: {completion:?}"
    );
    assert_eq!(registration_state(&pool, 200).await, "complete");
    for data in ["reg:consent:y", "reg:lang:en", "reg:photo:done"] {
        let r = texts(&press(&pool, 200, data).await);
        assert!(r.contains("no longer open"), "{data}: {r}");
    }
    assert_eq!(registration_state(&pool, 200).await, "complete");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "active");
}

#[tokio::test]
async fn skipping_a_required_field_keeps_the_registration_incomplete() {
    // Completion checks the full report, not queue exhaustion: a skipped required field keeps the draft open.
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    press(&pool, 100, "edit:skip").await;
    for (key, value) in required_answers().into_iter().skip(1) {
        answer(&pool, 100, key, value).await;
    }
    skip_partner_and_review(&pool, 100).await;
    let last = press(&pool, 100, "edit:finish").await;
    let msg = texts(&last);
    assert!(msg.contains("Full name: missing"), "{msg}");
    assert_eq!(registration_state(&pool, 100).await, "collecting");
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "draft");
    assert!(stored.profile.get("full_name").is_none(), "skipped field stays empty");
}

#[tokio::test]
async fn drafts_are_invisible_to_matching_scheduling_and_recovery() {
    let pool = test_pool().await;
    let profile = start_registration(&pool, 100).await;
    assert!(MmRepository::list_profiles(&pool, false).await.unwrap().iter().all(|p| p.profile.id != profile));
    assert!(MmRepository::list_profiles(&pool, true).await.unwrap().iter().any(|p| p.profile.id == profile));

    crate::agent::scheduler::scan(&pool).await.unwrap();
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work").fetch_one(&pool).await.unwrap();
    assert_eq!(work, 0, "a draft is never enqueued");

    sqlx::query("INSERT INTO mm_agent_work (org_id, profile_id) VALUES ('default', ?)").bind(&profile).execute(&pool).await.unwrap();
    let recovered = crate::runtime::recovery::recover(&pool).await.unwrap();
    assert_eq!(recovered.cleared_work, 1);
    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work").fetch_one(&pool).await.unwrap();
    assert_eq!(work, 0);
}

#[tokio::test]
async fn open_registration_is_bounded_per_chat_per_day_and_per_hour() {
    let pool = test_pool().await;
    // One chat cannot flood the bot.
    start_registration(&pool, 100).await;
    let mut throttled = false;
    for _ in 0..21 {
        let t = texts(&say(&pool, 100, "hello").await);
        throttled |= t.contains("too quickly") || t.contains("خیلی سریع");
    }
    assert!(throttled, "21 messages in a minute are refused");

    // Linked chats keep their old, unbounded behaviour.
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 300).await;
    for _ in 0..30 {
        assert!(!texts(&say(&pool, 300, "hello").await).contains("too quickly"));
    }

    // A per-day cap pauses new chats.
    let capped = test_pool().await;
    repo::set_meta(&capped, "telegram_open_registration", "1").await.unwrap();
    repo::set_meta(&capped, "telegram_registrations_per_day", "1").await.unwrap();
    registration_through_consent(&capped, 400).await;
    let r = texts(&say(&capped, 500, "/start").await);
    assert!(r.contains("daily limit") || r.contains("سقف روزانه"), "{r}");
    let registrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations WHERE chat_id = 500").fetch_one(&capped).await.unwrap();
    assert_eq!(registrations, 0);

    // Twenty new chats in the last hour pause the rest.
    let hourly = test_pool().await;
    repo::set_meta(&hourly, "telegram_open_registration", "1").await.unwrap();
    for _ in 0..20 {
        sqlx::query("INSERT INTO mm_registration_events (chat_id, kind, at) VALUES (?, 'start', ?)")
            .bind(900)
            .bind(repo::now_str())
            .execute(&hourly)
            .await
            .unwrap();
    }
    let r = texts(&say(&hourly, 600, "/start").await);
    assert!(r.contains("registering right now") || r.contains("در حال ثبت‌نام"), "the hourly cap has its own busy text: {r}");

    // A blocked chat gets no reply and no draft.
    let blocked = test_pool().await;
    repo::set_meta(&blocked, "telegram_open_registration", "1").await.unwrap();
    super::registration::block_chat(&blocked, 700).await.unwrap();
    assert!(say(&blocked, 700, "/start").await.is_empty());
    let registrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_registrations").fetch_one(&blocked).await.unwrap();
    assert_eq!(registrations, 0);
}

#[tokio::test]
async fn unfinished_registrations_are_reminded_twice_then_archived() {
    let pool = test_pool().await;
    let profile = start_registration(&pool, 100).await;
    let backdate = |hours: i64| (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
    let old = backdate(25);
    sqlx::query("UPDATE mm_registrations SET started_at = ?, updated_at = ? WHERE chat_id = ?").bind(&old).bind(&old).bind(100).execute(&pool).await.unwrap();

    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 1);
    assert_eq!(repo::count_kind(&pool, &profile, "registration_reminder", None).await.unwrap(), 1);
    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 0, "not again straight away");

    sqlx::query("UPDATE mm_outbox SET created_at = ? WHERE profile_id = ?").bind(backdate(49)).bind(&profile).execute(&pool).await.unwrap();
    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 1);
    assert_eq!(repo::count_kind(&pool, &profile, "registration_reminder", None).await.unwrap(), 2);
    assert_eq!(super::registration::queue_reminders(&pool).await.unwrap(), 0);

    // A week after it started, the draft is archived and the link removed.
    let week = backdate(8 * 24);
    sqlx::query("UPDATE mm_registrations SET started_at = ?, updated_at = ? WHERE chat_id = ?").bind(&week).bind(&week).bind(100).execute(&pool).await.unwrap();
    super::registration::queue_reminders(&pool).await.unwrap();
    let (state, archived): (String, Option<String>) = sqlx::query_as("SELECT state, archived_at FROM mm_registrations WHERE chat_id = ?")
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "abandoned");
    assert!(archived.is_some());
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "deactivated");
    assert!(repo::link_by_chat(&pool, 100).await.unwrap().is_none());
    // Deleting the link also cancels the pending reminders, so nothing more is sent to an archived draft.
    assert_eq!(repo::count_kind(&pool, &profile, "registration_reminder", None).await.unwrap(), 0);

    // Blocked or notifications-off chats are left alone.
    let quiet = test_pool().await;
    let off = start_registration(&quiet, 200).await;
    repo::set_notifications(&quiet, &off, false).await.unwrap();
    let banned = start_registration(&quiet, 300).await;
    super::registration::block_chat(&quiet, 300).await.unwrap();
    let old = backdate(25);
    sqlx::query("UPDATE mm_registrations SET started_at = ?, updated_at = ?").bind(&old).bind(&old).execute(&quiet).await.unwrap();
    assert_eq!(super::registration::queue_reminders(&quiet).await.unwrap(), 0);
    assert_eq!(repo::count_kind(&quiet, &off, "registration_reminder", None).await.unwrap(), 0);
    assert_eq!(repo::count_kind(&quiet, &banned, "registration_reminder", None).await.unwrap(), 0);
    let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls").fetch_one(&quiet).await.unwrap();
    assert_eq!(calls, 0, "reminders never call a model");
}

#[tokio::test]
async fn config_plumbing_writes_registration_settings_and_consent_is_version_three() {
    let pool = test_pool().await;
    let mut config = crate::runtime::config::RuntimeConfig::default();
    config.telegram.open_registration = false;
    config.telegram.max_registrations_per_day = 7;
    crate::runtime::provision::apply_config(&pool, &config, matchmaking_core::autonomy::Level::L4Autonomous).await.unwrap();
    assert_eq!(repo::get_meta(&pool, "telegram_open_registration").await.unwrap().as_deref(), Some("0"));
    assert_eq!(repo::get_meta(&pool, "telegram_registrations_per_day").await.unwrap().as_deref(), Some("7"));

    config.telegram.open_registration = true;
    config.telegram.max_registrations_per_day = 9;
    crate::runtime::provision::apply_config(&pool, &config, matchmaking_core::autonomy::Level::L4Autonomous).await.unwrap();
    assert_eq!(repo::get_meta(&pool, "telegram_open_registration").await.unwrap().as_deref(), Some("1"));
    assert_eq!(repo::get_meta(&pool, "telegram_registrations_per_day").await.unwrap().as_deref(), Some("9"));
    assert_eq!(repo::CONSENT_VERSION, 4);
}


// ------------------------------------------------------------------ guided wizard regressions

#[tokio::test]
async fn persian_wizard_shows_persian_option_labels_without_a_step_header() {
    let pool = test_pool().await;
    registration_through_consent_in(&pool, 100, "fa").await;
    let r = say(&pool, 100, "سارا کریمی").await;
    let text = texts(&r);
    assert!(text.contains("جنسیت"), "the next question is shown: {text}");
    assert!(!text.contains("گام"), "there is no step header: {text}");
    assert!(!text.contains("فقط مشاورتان"), "there is no sensitive note: {text}");
    assert!(!text.contains('%'), "no percentage is shown: {text}");
    let kb = first_keyboard(&r).unwrap();
    let labels: Vec<&str> = kb.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"زن") && labels.contains(&"مرد"), "gender options are Persian: {labels:?}");
    assert!(!labels.iter().any(|l| *l == "female" || *l == "male"), "raw keys leaked: {labels:?}");
}

#[tokio::test]
async fn consent_sends_the_welcome_separately_then_the_first_question() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool, 100).await;
    let nonce = challenge_nonce(&r);
    press(&pool, 100, &format!("reg:human:{nonce}")).await;
    press(&pool, 100, "reg:consent:y").await;
    let r = say(&pool, 100, "09351234567").await;
    let sends: Vec<&str> = r
        .iter()
        .filter_map(|x| match x {
            Reply::Send { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sends.len(), 3, "welcome, template, and question are separate: {sends:?}");
    assert!(sends[0].contains("ارسال پروفایل کامل") && sends[0].contains("پاسخ به پرسش‌ها"));
    assert_eq!(sends[1], super::render::profile_template_text(Locale::Fa));
    assert!(sends[2].contains("نام و نام خانوادگی"), "{}", sends[2]);
    assert!(!sends[2].contains("گام"), "there is no step header: {}", sends[2]);
    assert!(!sends[2].contains("فقط مشاورتان"), "there is no sensitive note: {}", sends[2]);
    assert!(!sends[2].contains('%'), "no percentage: {}", sends[2]);
    let kb = first_keyboard(&r).unwrap();
    let labels: Vec<&str> = kb.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"قبلی"), "{labels:?}");
    assert!(labels.contains(&"توقف موقت"), "{labels:?}");
    assert!(labels.contains(&"رد کردن"), "{labels:?}");
}

#[tokio::test]
async fn the_registration_challenge_uses_the_new_wording() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool, 100).await;
    let sends: Vec<&str> = r
        .iter()
        .filter_map(|x| match x {
            Reply::Send { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sends, vec!["مرحله ۱ از ۳\nبرای اینکه مطمئن شویم شما آدمیزاد هستید و ربات نیستید، دکمه زیر را بزنید."]);
    assert!(!texts(&r).contains("یک انسان هستید"), "{}", texts(&r));
}

#[tokio::test]
async fn the_consent_notice_uses_the_new_wording() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool, 100).await;
    let nonce = challenge_nonce(&r);
    let r = press(&pool, 100, &format!("reg:human:{nonce}")).await;
    let text = texts(&r);
    assert!(text.contains("<b>بدانید که:</b>"), "{text}");
    assert!(text.contains("\n(/stop)\n"), "{text}");
    assert!(text.contains("\n(/unlink)\n"), "{text}");
    assert!(text.contains("\n(/forget)\n"), "{text}");
    assert!(text.contains("اما عکس‌های شما را به او نشان می‌دهیم."), "{text}");
    assert!(text.contains("موافقید؟"), "{text}");
    assert!(!text.contains("پیش از شروع"), "{text}");
    assert!(!text.contains("اما  عکس‌ها"), "no double space: {text}");
    assert!(!text.contains("می‌دهیم.."), "no double dot: {text}");
    assert!(!text.contains(" \n"), "no trailing spaces: {text:?}");
}

#[tokio::test]
async fn the_english_consent_notice_matches_the_new_wording() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    let invite = repo::create_invite(&pool, "p1").await.unwrap();
    let r = say(&pool, 100, &format!("/start {}", invite.code)).await;
    let text = texts(&r);
    assert!(text.contains("<b>Please note:</b>"), "{text}");
    assert!(text.contains("\n(/stop)\n"), "{text}");
    assert!(text.contains("\n(/unlink)\n"), "{text}");
    assert!(text.contains("\n(/forget)\n"), "{text}");
    assert!(text.contains("Do you agree?"), "{text}");
    assert!(!text.contains("Before we start"), "{text}");
    assert!(!text.contains(" \n"), "no trailing spaces: {text:?}");
}

#[tokio::test]
async fn a_question_shows_only_its_label_and_navigation() {
    let pool = test_pool().await;
    registration_through_consent(&pool, 100).await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        if key == "health_notes" {
            break;
        }
        last = answer(&pool, 100, key, value).await;
    }
    let text = texts(&last);
    assert!(text.contains("Health information"), "{text}");
    assert!(!text.contains("✓"), "answers are not echoed: {text}");
    assert!(!text.contains("Step "), "there is no step header: {text}");
    assert!(!text.contains("Only your matchmaker sees it"), "there is no sensitive note: {text}");
    assert!(!text.contains('%'), "no percentage: {text}");
    let kb = first_keyboard(&last).unwrap();
    let labels: Vec<&str> = kb.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"Back"), "{labels:?}");
    assert!(labels.contains(&"Pause"), "{labels:?}");
    assert!(labels.contains(&"Skip"), "{labels:?}");
    assert!(!labels.contains(&"None / not applicable"), "the N/A button is gone: {labels:?}");

    let r = say(&pool, 100, "None").await;
    let text = texts(&r);
    assert!(text.contains("Lifestyle"), "{text}");
    assert!(!text.contains("✓"), "{text}");
}

#[tokio::test]
async fn sensitive_fields_show_no_note_and_the_phone_step_is_typed() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool, 100).await;
    let nonce = challenge_nonce(&r);
    press(&pool, 100, &format!("reg:human:{nonce}")).await;
    press(&pool, 100, "reg:consent:y").await;
    let r = say(&pool, 100, "09351234567").await;
    assert!(!texts(&r).contains("فقط مشاورتان"), "the name question has no sensitive note: {}", texts(&r));

    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;
    let r = answer(&pool, 100, "gender", txt("female")).await;
    assert!(!texts(&r).contains("فقط مشاورتان"), "gender has no sensitive note: {}", texts(&r));

    answer(&pool, 100, "date_of_birth", txt("1370/10/12")).await;
    answer(&pool, 100, "province", txt("Fars")).await;
    answer(&pool, 100, "city", txt("Shiraz")).await;
    answer(&pool, 100, "birth_province", txt("Fars")).await;
    answer(&pool, 100, "birth_city", txt("Shiraz")).await;
    let r = answer(&pool, 100, "family_origin", txt("Shiraz")).await;
    let text = texts(&r);
    assert!(text.contains("شماره خط اصلی خود را تایپ کنید"), "{text}");
    assert!(!text.contains("فقط مشاورتان"), "the phone prompt has no sensitive note: {text}");

    let keyboard = first_keyboard(&r).unwrap();
    let labels: Vec<&str> = keyboard.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"قبلی"), "{labels:?}");
    assert!(labels.contains(&"توقف موقت"), "{labels:?}");

    let r = say(&pool, 100, "not-a-phone").await;
    let text = texts(&r);
    assert!(text.contains("این شماره تلفن درست به نظر نمی‌رسد"), "{text}");
    assert!(!text.contains("فقط مشاورتان"), "the reprompt has no sensitive note: {text}");
}

#[tokio::test]
async fn the_date_question_keeps_its_format_hint() {
    let pool = test_pool().await;
    registration_through_consent(&pool, 100).await;
    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;
    let r = answer(&pool, 100, "gender", txt("female")).await;
    let text = texts(&r);
    assert!(text.contains("Date of birth"), "{text}");
    assert!(text.contains("For example 1370/5/5 or 1991-07-27."), "{text}");
}

#[tokio::test]
async fn exit_on_a_free_text_question_pauses_and_start_resumes_there() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        if key == "health_notes" {
            break;
        }
        last = answer(&pool, 100, key, value).await;
    }
    let exit = first_keyboard(&last)
        .unwrap()
        .iter()
        .flatten()
        .find(|b| b.text == "Pause")
        .unwrap()
        .callback_data
        .clone();
    let r = press(&pool, 100, &exit).await;
    assert!(texts(&r).contains("Your draft is saved. Send /start to continue."), "{}", texts(&r));
    assert!(texts(&r).contains("<b>Menu</b>"), "the home menu follows: {}", texts(&r));
    assert_eq!(repo::get_state(&pool, 100).await.unwrap().unwrap()["paused"], true);
    assert_eq!(registration_state(&pool, 100).await, "collecting", "the registration stays open");
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert!(stored.profile.get("health_notes").is_none(), "nothing is saved");

    let r = say(&pool, 100, "/start").await;
    assert!(texts(&r).contains("Health information"), "resumes at the same field: {}", texts(&r));
}

#[tokio::test]
async fn exit_in_the_edit_flow_preserves_the_question_without_saving() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    say(&pool, 100, "/edit").await;
    let r = press(&pool, 100, "edit:sec:0").await;
    let exit = first_keyboard(&r)
        .unwrap()
        .iter()
        .flatten()
        .find(|b| b.text == "Pause")
        .unwrap()
        .callback_data
        .clone();
    let r = press(&pool, 100, &exit).await;
    assert!(texts(&r).contains("Your draft is saved. Send /start to continue."), "{}", texts(&r));
    assert!(texts(&r).contains("<b>Menu</b>"), "the home menu follows: {}", texts(&r));
    assert_eq!(repo::get_state(&pool, 100).await.unwrap().unwrap()["paused"], true);
    assert!(texts(&say(&pool, 100, "/edit").await).contains("Question 1 of"));
    let p = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(p.profile.get("full_name"), Some(&txt("Sara")));
}

#[tokio::test]
async fn the_phone_question_is_a_plain_typed_question() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        if key == "phone" {
            break;
        }
        last = answer(&pool, 100, key, value).await;
    }
    let text = texts(&last);
    assert!(text.contains("Type your main phone number"), "{text}");

    let keyboard = first_keyboard(&last).unwrap();
    let labels: Vec<&str> = keyboard.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"Pause"), "{labels:?}");

    let r = say(&pool, 100, "09123456789").await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("phone"), Some(&txt("+989123456789")));
    assert!(texts(&r).contains("Height"), "the next question follows: {}", texts(&r));
}

#[tokio::test]
async fn the_date_choice_prompt_uses_the_new_wording() {
    let pool = test_pool().await;
    registration_through_consent_in(&pool, 100, "fa").await;
    answer(&pool, 100, "full_name", txt("سارا کریمی")).await;
    let r = answer(&pool, 100, "gender", txt("female")).await;
    assert!(texts(&r).contains("تاریخ تولد"), "{}", texts(&r));
    let r = say(&pool, 100, "۷۰/۵/۵").await;
    let text = texts(&r);
    assert!(text.contains("کدام تاریخ را وارد کردید؟"), "{text}");
    assert!(!text.contains("کدام تاریخ را منظور داشتید؟"), "{text}");
}

#[tokio::test]
async fn the_family_origin_question_shows_the_example_list() {
    let pool = test_pool().await;
    registration_through_consent_in(&pool, 100, "fa").await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        if key == "family_origin" {
            break;
        }
        last = answer(&pool, 100, key, value).await;
    }
    let text = texts(&last);
    assert!(text.contains("اصالت(لر، فارس، کرد، ترک، آذری، بلوچ،‌...)"), "{text}");
}

#[tokio::test]
async fn sibling_free_text_is_stored_as_a_number_and_keeps_the_wording() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        if key == "siblings_count" {
            break;
        }
        last = answer(&pool, 100, key, value).await;
    }
    let text = texts(&last);
    assert!(text.contains("تعداد خواهر و برادر"), "{text}");
    assert!(text.contains("مثلاً ۲ خواهر و ۱ برادر"), "{text}");
    let r = say(&pool, 100, "۲ خواهر و ۱ برادر").await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("siblings_count"), Some(&Value::Num(3.0)));
    assert_eq!(stored.profile.raw("siblings_count"), Some("۲ خواهر و ۱ برادر"));
    assert!(texts(&r).contains("شغل پدر"), "the next question follows: {}", texts(&r));
}

#[test]
fn sibling_typed_parser_accepts_spoken_and_regional_words() {
    let registry = matchmaking_core::default_registry();
    let def = registry.get("siblings_count").unwrap();
    for (answer, expected) in [
        ("دو تا آبجی و یه داداش", 3.0),
        ("ی خواهر و ۲ برادر", 3.0),
        ("۲ کاکا و ی دده", 3.0),
        ("کاکا ۲ تا و دده ۱ تا", 3.0),
        ("کاکاها ۲ نفر، دده‌ها ۱ نفر", 3.0),
        ("خواهر ۲ نفر، برادر ۱ نفر", 3.0),
        ("تک‌فرزند", 0.0),
        ("بدون خواهر و برادر", 0.0),
    ] {
        assert_eq!(super::fields::parse_typed(def, answer), Some(Value::Num(expected)), "{answer}");
    }
    assert_eq!(super::fields::parse_typed(def, "کاکا و دده"), None);
}

#[tokio::test]
async fn a_pasted_template_fills_the_fields_and_the_wizard_asks_only_the_rest() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    let r = say(&pool, 100, &candidate_template_text()).await;
    let text = texts(&r);
    assert!(text.contains("پروفایل دریافت شد"), "{text}");
    assert!(text.contains("قالب شما خوانده شد"), "{text}");
    assert!(text.contains("جنسیت"), "gender is the first missing question: {text}");
    assert!(!text.contains("نام و نام خانوادگی"), "the answered name is not asked again: {text}");
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("full_name"), Some(&txt("مهسا قویمی")));
    assert_eq!(stored.profile.get("siblings_count"), Some(&Value::Num(3.0)));
    assert_eq!(stored.profile.get("province"), Some(&txt("تهران")));
    assert_eq!(stored.profile.get("city"), Some(&txt("تهران")));
    assert_eq!(stored.profile.get("phone"), Some(&txt("+989123456789")));
    assert_eq!(stored.status, "draft");

    let r = answer(&pool, 100, "gender", txt("female")).await;
    let text = texts(&r);
    assert!(text.contains("استان محل تولد"), "birth province is next: {text}");
    assert!(!text.contains("تاریخ تولد"), "the filled date of birth is skipped: {text}");
}

#[tokio::test]
async fn a_template_with_five_differences_prompts_for_the_template() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    let template = candidate_template_text();
    let lines: Vec<&str> = template.lines().collect();
    let damaged = lines.iter().skip(5).copied().collect::<Vec<_>>().join("\n");
    let r = say(&pool, 100, &damaged).await;
    let text = texts(&r);
    assert!(text.contains("doesn't fit the template"), "{text}");
    assert!(text.contains(&super::render::profile_template_text(Locale::En)), "{text}");
    assert!(inbox(&pool, "p1").await.is_empty());
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.get("full_name"), Some(&txt("Sara")));
    assert!(stored.profile.get("siblings_count").is_none(), "nothing was written from the damaged template");
}

#[tokio::test]
async fn blank_template_round_trips_without_saving() {
    let pool = test_pool().await;
    let profile_id = registration_through_consent(&pool, 100).await;
    let template = super::render::profile_template_text(Locale::En);
    let registry = MmRepository::registry(&pool).await.unwrap();
    assert_eq!(matchmaking_core::candidate_template_match(&registry, &template).differences(), 0);
    assert_eq!(matchmaking_core::template_filled_lines(&registry, &template), 0);
    assert!(matchmaking_core::template_filled_lines(&registry, &candidate_template_text()) > 0);
    assert!(texts(&say(&pool, 100, "/template").await).contains(&template));
    assert!(texts(&say(&pool, 100, &template).await).contains("The template was empty"));
    assert!(!super::candidate_jobs::used_template(&pool, &profile_id).await.unwrap());
    assert_eq!(repo::get_state(&pool, 100).await.unwrap().unwrap()["current"], "full_name");
}

#[test]
fn candidate_copy_language_parity() {
    let registry = matchmaking_core::default_registry();
    for locale in [Locale::En, Locale::Fa] {
        let template = super::render::profile_template_text(locale);
        assert_eq!(matchmaking_core::candidate_template_match(&registry, &template).differences(), 0);
        assert_eq!(matchmaking_core::template_filled_lines(&registry, &template), 0);
        let name = template.lines().next().unwrap();
        let filled = format!("{name} Sara");
        assert_eq!(matchmaking_core::labelled_raw(&registry, &filled, "full_name").as_deref(), Some("Sara"));
        let help = super::render::help_text(locale);
        for command in ["/template", "/profile", "/introductions", "/questionnaires", "/forget"] {
            assert!(help.contains(command));
            if locale == Locale::Fa {
                assert!(help.lines().any(|line| line.ends_with(command) || line.contains(&format!("{command} یا /"))));
            }
        }
    }
}

#[tokio::test]
async fn candidate_copy_glossary() {
    let pool = test_pool().await;
    for (chat, locale) in [(100, Locale::En), (101, Locale::Fa)] {
        let profile = chat.to_string();
        make_profile(&pool, &profile, &[("full_name", txt("Sara"))]).await;
        link(&pool, &profile, chat).await;
        repo::set_language(&pool, &profile, locale).await.unwrap();
        let menu = say(&pool, chat, "/menu").await;
        let settings = say(&pool, chat, "/settings").await;
        let keyboards = [first_keyboard(&menu).unwrap(), first_keyboard(&settings).unwrap()];
        let labels = keyboards.iter().flatten().flatten().map(|button| button.text.as_str()).collect::<Vec<_>>();
        assert!(labels.contains(&locale.pick("Message my matchmaker", "پیام به مشاور")));
        assert!(labels.contains(&locale.pick("Request data deletion", "درخواست حذف داده‌ها")));
        assert!(labels.contains(&locale.pick("Disconnect this chat", "قطع اتصال این گفتگو")));
        let receipt = texts(&press(&pool, chat, "forget:y").await);
        assert!(receipt.contains(locale.pick("Data deletion requested", "درخواست حذف داده‌ها")));
        let receipt = format!("{receipt}\n{}", texts(&press(&pool, chat, "unlink:y").await));
        for banned in ["مچ‌میکر", "مچ میکر", "My matches", "Delete my data"] {
            assert!(!receipt.contains(banned));
            assert!(labels.iter().all(|label| !label.contains(banned)));
        }
    }
}

#[tokio::test]
async fn template_caption_keeps_photo_and_profile_answers() {
    for group in [None, Some("template-caption-album")] {
        let pool = test_pool().await;
        let profile_id = registration_through_consent(&pool, 100).await;
        let mut update = photo(100, "template-caption-photo", group);
        update.message.as_mut().unwrap().caption = Some(candidate_template_text());
        let replies = handle_update(&pool, update).await.unwrap();
        assert!(replies.iter().any(|reply| matches!(reply, Reply::PhotoAck { .. })));
        assert!(texts(&replies).contains("Profile received"));
        assert_eq!(photo_rows(&pool, &profile_id).await.len(), 1);
        let stored = MmRepository::get_profile(&pool, &profile_id).await.unwrap().unwrap();
        assert_eq!(stored.profile.get("full_name"), Some(&txt("مهسا قویمی")));
    }
}

struct TemplateModel(&'static str);

#[async_trait]
impl crate::ai::backend::LlmBackend for TemplateModel {
    async fn complete(&self, _system: &str, _user: &str, _json: bool) -> Result<String, crate::ai::backend::AiError> {
        match self.0 {
            "timeout" => std::future::pending().await,
            "error" => Err(crate::ai::backend::AiError::Server("scripted failure".into())),
            _ => Ok(r#"{"fields":{"gender":{"value":"female","evidence":"مهسا"},"city":{"value":"شیراز","evidence":"تهران"}}}"#.into()),
        }
    }
}

#[tokio::test]
async fn template_jobs_resume_the_wizard_under_auto_suggest_and_model_failures() {
    use crate::ai::{service::Session, settings::{save_config, AiConfig, Mode}};
    use crate::mm::autonomy_repo::AutonomyRepo;
    use matchmaking_core::autonomy::{AutonomyPolicy, Level, Step, StepMode};
    use super::{candidate_jobs, status::StatusPump};

    for outcome in ["auto", "suggest", "error", "timeout", "exhausted", "stale", "cancelled"] {
        let pool = test_pool().await;
        save_config(&pool, &AiConfig { provider: "ollama".into(), model: "scripted".into(),
            base_url: "http://localhost:11434".into(), local_include_sensitive: false }).await.unwrap();
        let mut policy = AutonomyPolicy::preset(Level::L4Autonomous);
        if outcome == "suggest" {
            policy.steps.insert(Step::AcceptExtraction, StepMode::Suggest);
        }
        AutonomyRepo::save_policy(&pool, &policy).await.unwrap();
        let profile_id = registration_through_consent_in(&pool, 100, "fa").await;
        let replies = say(&pool, 100, &candidate_template_text()).await;
        let (job_id, initial) = replies.iter().find_map(|reply| match reply {
            Reply::CandidateJobStatus { job_id, text, .. } => Some((*job_id, text)),
            _ => None,
        }).expect("initial template progress");
        assert!(initial.contains("۱۵%") && initial.contains("▓"), "{initial}");
        assert_eq!(replies.len(), 1);
        assert!(texts(&say(&pool, 100, "هنوز منتظرم").await).contains("۱۵%"));
        assert!(texts(&say(&pool, 100, &candidate_template_text()).await).contains("۱۵%"));
        assert!(texts(&press(&pool, 100, "reg:photo:done").await).contains("۱۵%"));
        assert!(inbox(&pool, &profile_id).await.is_empty());
        let photo_replies = handle_update(&pool, photo(100, "during-extraction", None)).await.unwrap();
        assert!(photo_replies.iter().any(|reply| matches!(reply, Reply::PhotoAck { .. })));
        assert_eq!(photo_rows(&pool, &profile_id).await.len(), 1);
        candidate_jobs::start(&pool, job_id, Some(44)).await.unwrap();
        if matches!(outcome, "stale" | "cancelled") {
            if outcome == "stale" {
                sqlx::query("UPDATE mm_candidate_jobs SET updated_at=datetime('now','-181 seconds') WHERE id=?")
                    .bind(job_id).execute(&pool).await.unwrap();
                assert!(texts(&say(&pool, 100, "هنوز منتظرم").await).contains("خودکار خوانده نشد"));
            } else {
                assert!(texts(&say(&pool, 100, "/cancel").await).contains("خواندن متوقف شد"));
                say(&pool, 100, "/start").await;
            }
            let recorded: String = sqlx::query_scalar("SELECT outcome FROM mm_candidate_jobs WHERE id=?")
                .bind(job_id).fetch_one(&pool).await.unwrap();
            assert_eq!(recorded, outcome);
            assert_eq!(repo::get_state(&pool, 100).await.unwrap().unwrap()["current"], "gender");
            continue;
        }
        if outcome == "exhausted" {
            sqlx::query("UPDATE mm_candidate_jobs SET attempts=2 WHERE id=?")
                .bind(job_id).execute(&pool).await.unwrap();
        }
        sqlx::query("UPDATE mm_candidate_jobs SET status='running' WHERE id=?")
            .bind(job_id).execute(&pool).await.unwrap();
        candidate_jobs::recover(&pool).await.unwrap();

        let api = Arc::new(MockApi::default());
        let pump = StatusPump::manual(pool.clone(), api.clone(), repo::Bot::Candidate);
        let model = TemplateModel(if outcome == "exhausted" { "timeout" } else { outcome });
        let session = Session { backend: &model, provider: "ollama".into(), model: "scripted".into(),
            mode: Mode { is_cloud: false, include_sensitive: false }, locale: Locale::Fa, agent_config: None };
        let deadline = if outcome == "timeout" { Duration::from_secs(1) } else { Duration::from_secs(30) };
        assert!(candidate_jobs::run_next(&pool, api.as_ref(), &pump, Some(&session), deadline).await.unwrap());
        pump.process_at(std::time::Instant::now()).await;
        let expected = match outcome { "auto" => "ok", "timeout" => "timeout", "exhausted" => "exhausted", _ => "failed" };
        let recorded: String = sqlx::query_scalar("SELECT outcome FROM mm_candidate_jobs WHERE id=?")
            .bind(job_id).fetch_one(&pool).await.unwrap();
        assert_eq!(recorded, expected);
        let final_line = if expected == "ok" { "خواندن پروفایل تمام شد" } else { "خودکار خوانده نشد" };
        assert!(api.edits.lock().unwrap().iter().any(|(_, id, text)| *id == 44 && text.contains("۱۰۰%") && text.contains(final_line)));
        let state = repo::get_state(&pool, 100).await.unwrap().unwrap();
        let profile = MmRepository::get_profile(&pool, &profile_id).await.unwrap().unwrap().profile;
        assert_eq!(profile.get("city"), Some(&txt("تهران")));
        if outcome == "auto" {
            assert_eq!(profile.get("gender"), Some(&txt("female")));
            assert_eq!(profile.fields["gender"].source, Provenance::AiInferred);
            assert_eq!(state["current"], "birth_province");
        } else {
            assert_eq!(profile.get("gender"), None, "{outcome}");
            assert_eq!(state["current"], "gender", "{outcome}");
        }
        if outcome == "suggest" {
            assert!(crate::ai::repo::pending_suggestions(&pool, &profile_id).await.unwrap()
                .iter().any(|suggestion| suggestion.field == "gender"));
        }
        let inbox_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_telegram_messages")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(inbox_count, 1, "only the photo went into the inbox");
        assert!(!state["sections"].to_string().contains("partner_"));
    }
}

#[tokio::test]
async fn answering_zero_children_skips_child_details() {
    let pool = test_pool().await;
    let profile_id = registration_through_consent(&pool, 100).await;
    for (key, value) in required_answers() {
        if key == "has_children" {
            break;
        }
        answer(&pool, 100, key, value).await;
    }
    let reply = texts(&say(&pool, 100, "0").await);
    assert!(!reply.contains("Children (details)"), "{reply}");
    assert!(reply.contains("Accepts a partner's children"), "{reply}");
    let profile = MmRepository::get_profile(&pool, &profile_id).await.unwrap().unwrap().profile;
    assert_eq!(profile.get("has_children"), Some(&Value::Bool(false)));
    assert_eq!(profile.get("children_count"), Some(&Value::Num(0.0)));
}

#[tokio::test]
async fn a_pasted_template_never_overwrites_a_matchmaker_value() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Matchmaker Name")), ("siblings_count", Value::Num(1.0))]).await;
    link(&pool, "p1", 100).await;
    let r = say(&pool, 100, &candidate_template_text()).await;
    assert!(texts(&r).contains("Profile received"), "{}", texts(&r));
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.get("full_name"), Some(&txt("Matchmaker Name")));
    assert_eq!(stored.profile.get("siblings_count"), Some(&Value::Num(1.0)));
    assert_eq!(stored.profile.get("province"), Some(&txt("تهران")), "the candidate's unfilled fields are saved");
    assert_eq!(stored.profile.get("phone"), Some(&txt("+989123456789")));
}

#[tokio::test]
async fn a_pasted_template_on_an_active_profile_shows_the_summary_and_home() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let r = say(&pool, 100, &candidate_template_text()).await;
    let text = texts(&r);
    assert!(text.contains("Profile received"), "{text}");
    assert!(text.contains("Your profile"), "the profile summary follows: {text}");
    assert!(text.contains("<b>Menu</b>"), "the home menu follows: {text}");
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.get("full_name"), Some(&txt("مهسا قویمی")));
}

#[tokio::test]
async fn a_partner_question_keeps_not_important_and_skip_all() {
    let pool = test_pool().await;
    registration_through_consent_in(&pool, 100, "fa").await;
    let mut last = vec![];
    for (key, value) in required_answers() {
        last = answer(&pool, 100, key, value).await;
    }
    let kb = first_keyboard(&last).unwrap();
    let labels: Vec<&str> = kb.iter().flatten().map(|b| b.text.as_str()).collect();
    assert!(labels.contains(&"مهم نیست"), "{labels:?}");
    assert!(labels.contains(&"همه را رد کن"), "{labels:?}");
    assert!(labels.contains(&"قبلی"), "{labels:?}");
    assert!(labels.contains(&"توقف موقت"), "{labels:?}");
    assert!(labels.contains(&"رد کردن"), "{labels:?}");
}

#[tokio::test]
async fn back_and_next_move_within_and_across_sections() {
    let pool = test_pool().await;
    registration_through_consent(&pool, 100).await;
    say(&pool, 100, "Sara Karimi").await;
    // The next question is gender; back returns to full name, next moves forward again.
    let back = texts(&press(&pool, 100, "edit:back").await);
    assert!(back.contains("Full name"), "{back}");
    let next = texts(&press(&pool, 100, "edit:next").await);
    assert!(next.contains("Gender"), "{next}");
}

#[tokio::test]
async fn review_gate_lists_display_labels_and_blocks_completion_until_confirmed() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    let review = answer_to_review(&pool, 100).await;
    let text = texts(&review);
    assert!(text.contains("مرور پروفایل"), "{text}");
    assert!(text.contains("زن"), "gender is shown with its Persian label: {text}");
    assert!(text.contains("هرگز ازدواج نکرده"), "marital status is shown with its Persian label: {text}");
    let kb = first_keyboard(&review).unwrap();
    assert!(kb.iter().flatten().any(|b| b.callback_data.ends_with(":sections")), "sections can be reopened");
    assert!(kb.iter().flatten().any(|b| b.callback_data.ends_with(":finish") || b.callback_data == "edit:finish"), "the confirm button gates completion");
    // The review is not completion: the profile stays a draft until the explicit confirm.
    assert_eq!(registration_state(&pool, 100).await, "collecting");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "draft");

    let done = texts(&press(&pool, 100, "edit:finish").await);
    assert!(done.contains("ذخیره شد") || done.contains("was saved"), "{done}");
    assert_eq!(registration_state(&pool, 100).await, "complete");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "active");
}

#[tokio::test]
async fn review_recovers_invalid_prefilled_fields_missing_from_sections() {
    for (key, value) in [("date_of_birth", "2020-01-01"), ("phone", "123")] {
        let pool = test_pool().await;
        let reg = MmRepository::registry(&pool).await.unwrap();
        let label = reg.get(key).unwrap().label_for(matchmaking_core::Locale::En);
        let profile = registration_through_consent(&pool, 100).await;
        answer_to_review(&pool, 100).await;
        let mut stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
        assert!(stored.profile.set(key, txt(value), Provenance::User));
        MmRepository::update_profile_data(&pool, &stored.profile).await.unwrap();
        let mut state = repo::get_state(&pool, 100).await.unwrap().unwrap();
        for section in state["sections"].as_array_mut().unwrap() {
            section.as_array_mut().unwrap().retain(|field| field.as_str() != Some(key));
        }
        repo::set_state(&pool, 100, &state).await.unwrap();
        let review = texts(&say(&pool, 100, "/start").await);
        assert!(review.contains(&format!("⚠️ {label}: invalid")), "{review}");

        let reply = press(&pool, 100, "edit:finish").await;
        let state = repo::get_state(&pool, 100).await.unwrap().unwrap();
        assert_eq!(state["current"], key, "{}", texts(&reply));
        assert!(first_keyboard(&reply).iter().flat_map(|kb| kb.iter().flatten())
            .all(|button| !button.callback_data.ends_with(":finish")));
    }
}

#[tokio::test]
async fn template_leaves_invalid_phone_and_minor_birth_date_for_the_wizard() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    let template = candidate_template_text().replace("۱/۱/۶۸", "۱۳۹۹/۱/۱").replace("۰۹۱۲۳۴۵۶۷۸۹", "۱۲۳");
    say(&pool, 100, &template).await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert!(stored.profile.get("date_of_birth").is_none());
    assert!(stored.profile.get("phone").is_none());
    let reply = answer(&pool, 100, "gender", txt("female")).await;
    assert!(texts(&reply).contains("تاریخ تولد"));
    let state = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert!(state["sections"][0].as_array().unwrap().iter().any(|field| field == "phone"));
}

#[tokio::test]
async fn legacy_wizard_state_still_resumes() {
    let pool = test_pool().await;
    registration_through_consent(&pool, 100).await;
    // An in-flight registration written by the previous release: no `sections`/`section` keys.
    repo::set_state(&pool, 100, &json!({"flow": "register", "queue": ["full_name", "gender"], "current": "full_name", "multi": []}))
        .await
        .unwrap();
    let r = say(&pool, 100, "/start").await;
    assert!(texts(&r).contains("Full name"), "the legacy queue resumes: {}", texts(&r));
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(super::engine::state_str(&st, "current").as_deref(), Some("full_name"));
}

#[tokio::test]
async fn has_children_no_skips_child_rows_and_yes_derives_the_count() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    for (key, value) in required_answers() {
        if key == "has_children" {
            break;
        }
        answer(&pool, 100, key, value).await;
    }
    // Saying yes opens the child record editor, never a separate count question.
    let r = press(&pool, 100, "edit:b:1").await;
    let text = texts(&r);
    assert!(text.contains("Children (details)"), "{text}");
    assert!(!text.contains("Number of children"), "the count is derived, not asked: {text}");
    // One child: gender, age, custody, living arrangement, notes, then "add another?".
    press(&pool, 100, "edit:c:0").await;
    say(&pool, 100, "5").await;
    press(&pool, 100, "edit:c:0").await;
    press(&pool, 100, "edit:c:0").await;
    say(&pool, 100, "none").await;
    let r = press(&pool, 100, "edit:childmore:0").await;
    assert!(texts(&r).contains("Accepts a partner's children"), "{}", texts(&r));
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("children_count"), Some(&Value::Num(1.0)));
    assert!(matches!(stored.profile.get("children"), Some(Value::Records(rows)) if rows.len() == 1));
}

#[tokio::test]
async fn jalali_and_iso_dates_store_iso_and_invalid_input_reprompts() {
    let def = MmRepository::registry(&test_pool().await).await.unwrap().get("date_of_birth").cloned().unwrap();
    assert_eq!(super::engine::parse_typed(&def, "1370/10/12"), Some(txt("1992-01-02")));
    assert_eq!(super::engine::parse_typed(&def, "1991-12-31"), Some(txt("1991-12-31")));
    assert_eq!(super::engine::parse_typed(&def, "1370/13/40"), None);

    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    say(&pool, 100, "Sara Karimi").await;
    press(&pool, 100, "edit:c:0").await; // gender = female
    let bad = texts(&say(&pool, 100, "not-a-date").await);
    assert!(bad.contains("date does not look right"), "{bad}");
    let saved = texts(&say(&pool, 100, "1370/10/12").await);
    assert!(saved.contains("Province / region"), "the next question follows: {saved}");
    assert!(!saved.contains("✓"), "answers are no longer echoed: {saved}");
    let p = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(p.profile.get("date_of_birth"), Some(&txt("1992-01-02")));
    assert!(matches!(p.profile.get("age"), Some(Value::Num(_))), "age is derived");
}

#[tokio::test]
async fn typed_phone_stores_e164_and_username_is_prefilled_or_asked() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    // The Telegram username is prefilled from the link, so it is not part of the wizard.
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    let section0: Vec<String> = st["sections"][0].as_array().unwrap().iter().filter_map(|v| v.as_str().map(String::from)).collect();
    assert!(!section0.iter().any(|k| k == "telegram_username"), "prefilled username is not asked: {section0:?}");
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("telegram_username"), Some(&txt("test_user")));

    for (key, value) in required_answers() {
        if key == "phone" {
            break;
        }
        answer(&pool, 100, key, value).await;
    }
    // The phone question asks for contact sharing; a shared number is stored as E.164.
    let refused = share_contact(&pool, 100, "09121234567").await;
    assert!(refused.iter().any(|reply| matches!(reply, Reply::RemoveKeyboard { .. })));
    assert!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().profile.get("phone").is_none());
    let r = say(&pool, 100, "09121234567").await;
    assert!(texts(&r).contains("Height"), "the wizard advances after the contact: {}", texts(&r));
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("phone"), Some(&txt("+989121234567")));

    // A chat with no Telegram username is asked for it.
    let pool2 = test_pool().await;
    repo::set_meta(&pool2, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool2, 300).await;
    let nonce = challenge_nonce(&r);
    press(&pool2, 300, &format!("reg:human:{nonce}")).await;
    press(&pool2, 300, "reg:consent:y").await;
    handle_update(&pool2, msg_no_username(300, "09351234567")).await.unwrap();
    let st = repo::get_state(&pool2, 300).await.unwrap().unwrap();
    let section0: Vec<String> = st["sections"][0].as_array().unwrap().iter().filter_map(|v| v.as_str().map(String::from)).collect();
    assert!(section0.iter().any(|k| k == "telegram_username"), "an absent username is asked: {section0:?}");
}

#[tokio::test]
async fn match_outcome_buttons_respect_the_lifecycle() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let card = json!({"eligible": true, "ranking_score": 70.0});
    let set_id = MmRepository::create_rule_set(&pool, "rs-outcome", "", &matchmaking_core::default_ruleset(), None).await.unwrap();
    let m = MatchRepo::create(&pool, "pa", "pb", None, &set_id, 1, None, None, MatchStatus::ContactExchanged, &card).await.unwrap();

    // Meeting is not reachable straight from contact_exchanged: the move is refused with an explanation.
    let refused = texts(&press(&pool, 100, &format!("outcome:met:{m}")).await);
    assert!(!refused.is_empty(), "a refused move explains itself");
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::ContactExchanged);

    // Talking is legal from contact_exchanged.
    press(&pool, 100, &format!("outcome:talking:{m}")).await;
    assert_eq!(MatchRepo::get(&pool, &m).await.unwrap().unwrap().status, MatchStatus::Conversation);
}

fn contact_from(chat: i64, phone: &str, user_id: i64) -> Update {
    serde_json::from_value(json!({"update_id": 13, "message": {"message_id": 31, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"},
        "contact": {"phone_number": phone, "user_id": user_id, "first_name": "Sara"}}})).unwrap()
}

#[tokio::test]
async fn a_stale_wizard_button_is_refused_and_answering_removes_the_keyboard() {
    let pool = test_pool().await;
    registration_through_consent_in(&pool, 100, "fa").await;
    // The first question is the name; answering it moves on to gender.
    let r = say(&pool, 100, "سارا کریمی").await;
    let gender = first_keyboard(&r)
        .unwrap()
        .iter()
        .flatten()
        .find(|b| b.callback_data.contains(":c:0"))
        .unwrap()
        .callback_data
        .clone();
    let r = press(&pool, 100, &gender).await;
    assert!(
        r.iter().any(|x| matches!(x, Reply::EditMarkup { message_id: 77, keyboard: None, .. })),
        "the tapped keyboard is removed: {r:?}"
    );
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(st["current"], "date_of_birth");
    // The gender button belongs to the previous question now.
    let r = press(&pool, 100, &gender).await;
    assert!(texts(&r).contains("این پرسش دیگر باز نیست"), "{}", texts(&r));
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(st["current"], "date_of_birth", "a stale tap does not move the wizard");
}

#[tokio::test]
async fn a_comma_reply_splits_the_place_and_a_conflict_asks_first() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    answer(&pool, 100, "full_name", txt("سارا")).await;
    answer(&pool, 100, "gender", txt("female")).await;
    answer(&pool, 100, "date_of_birth", txt("1370/10/12")).await;
    answer(&pool, 100, "province", txt("فارس")).await;
    // «فارس، شیراز» matches the province already given, so it is split and saved directly.
    answer(&pool, 100, "city", txt("فارس، شیراز")).await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("province"), Some(&txt("فارس")));
    assert_eq!(stored.profile.get("city"), Some(&txt("شیراز")));

    answer(&pool, 100, "birth_province", txt("فارس")).await;
    // A different province in the birth-city reply asks for confirmation first.
    let r = say(&pool, 100, "تهران، تهران").await;
    assert!(
        first_keyboard(&r).unwrap().iter().flatten().any(|b| b.callback_data == "reg:city:y"),
        "{}",
        texts(&r)
    );
    press(&pool, 100, "reg:city:y").await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("birth_province"), Some(&txt("تهران")));
    assert_eq!(stored.profile.get("birth_city"), Some(&txt("تهران")));
}

#[tokio::test]
async fn the_birth_location_can_copy_the_residence() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    answer(&pool, 100, "full_name", txt("سارا")).await;
    answer(&pool, 100, "gender", txt("female")).await;
    answer(&pool, 100, "date_of_birth", txt("1370/10/12")).await;
    answer(&pool, 100, "province", txt("فارس")).await;
    answer(&pool, 100, "city", txt("شیراز")).await;
    press(&pool, 100, "reg:likehome").await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("birth_province"), Some(&txt("فارس")));
    assert_eq!(stored.profile.get("birth_city"), Some(&txt("شیراز")));
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(st["current"], "family_origin");
}

#[tokio::test]
async fn a_forwarded_contact_is_rejected() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    for (key, value) in required_answers() {
        if key == "phone" {
            break;
        }
        answer(&pool, 100, key, value).await;
    }
    let r = handle_update(&pool, contact_from(100, "09121234567", 999)).await.unwrap();
    assert!(texts(&r).contains("type your phone number"), "{}", texts(&r));
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("phone"), None, "a forwarded contact is not the candidate's number");
}

#[tokio::test]
async fn a_range_answer_fills_both_ends() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    for (key, value) in required_answers() {
        answer(&pool, 100, key, value).await;
    }
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(st["current"], "partner_age_min");
    say(&pool, 100, "۲۵ تا ۳۲").await;
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.profile.get("partner_age_min"), Some(&Value::Num(25.0)));
    assert_eq!(stored.profile.get("partner_age_max"), Some(&Value::Num(32.0)));
    let st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    assert_eq!(st["current"], "partner_height_min");
}

#[test]
fn the_partner_children_question_only_applies_when_the_candidate_has_children() {
    let mut p = Profile::new("x");
    p.set("has_children", Value::Bool(false), Provenance::User);
    assert!(!super::registration::should_ask(&p, "partner_accepts_children"));
    p.set("has_children", Value::Bool(true), Provenance::User);
    assert!(super::registration::should_ask(&p, "partner_accepts_children"));
    assert!(!super::registration::should_ask(&p, "partner_age_max"), "the combined range fills the max");
    assert!(super::registration::should_ask(&p, "partner_age_min"));
}

#[tokio::test]
async fn the_photo_step_cannot_be_skipped() {
    let pool = test_pool().await;
    let profile = registration_through_consent_in(&pool, 100, "fa").await;
    for (key, value) in required_answers() {
        answer(&pool, 100, key, value).await;
    }
    let r = press(&pool, 100, "edit:skipsec").await;
    assert!(texts(&r).contains("عکس"), "{}", texts(&r));
    let has_continue = first_keyboard(&r)
        .map_or(false, |kb| kb.iter().flatten().any(|b| b.callback_data == "reg:photo:done"));
    assert!(!has_continue, "Continue only appears once there is a photo");
    let r = press(&pool, 100, "reg:photo:done").await;
    assert!(texts(&r).contains("عکس"), "{}", texts(&r));
    let stored = MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap();
    assert_eq!(stored.status, "draft");
    assert_eq!(registration_state(&pool, 100).await, "collecting");
}

fn collect_visible(replies: &[Reply], out: &mut String) {
    for reply in replies {
        match reply {
            Reply::Send { text, keyboard, .. } => {
                out.push_str(text);
                out.push('\n');
                if let Some(kb) = keyboard {
                    for b in kb.iter().flatten() {
                        out.push_str(&b.text);
                        out.push('\n');
                    }
                }
            }
            Reply::RemoveKeyboard { text, .. } => {
                out.push_str(text);
                out.push('\n');
            }

            Reply::AnswerCallback { text: Some(text), .. } => {
                out.push_str(text);
                out.push('\n');
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn every_wizard_message_is_persian() {
    let pool = test_pool().await;
    let mut seen = String::new();
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    let r = start_onboarding(&pool, 100).await;
    collect_visible(&r, &mut seen);
    let nonce = challenge_nonce(&r);
    let r = press(&pool, 100, &format!("reg:human:{nonce}")).await;
    collect_visible(&r, &mut seen);
    let r = press(&pool, 100, "reg:consent:y").await;
    collect_visible(&r, &mut seen);
    let r = say(&pool, 100, "09351234567").await;
    collect_visible(&r, &mut seen);

    let answers = [
        ("full_name", txt("سارا کریمی")),
        ("gender", txt("female")),
        ("date_of_birth", txt("1370/10/12")),
        ("province", txt("فارس")),
        ("city", txt("شیراز")),
        ("birth_province", txt("فارس")),
        ("birth_city", txt("شیراز")),
        ("family_origin", txt("شیراز")),
        ("phone", txt("09123456789")),
        ("height_cm", Value::Num(165.0)),
        ("weight_kg", Value::Num(60.0)),
        ("marital_status", txt("never_married")),
        ("has_children", Value::Bool(false)),
        ("accepts_children", Value::Bool(true)),
        ("siblings_count", Value::Num(2.0)),
        ("father_occupation", txt("معلم")),
        ("mother_occupation", txt("پرستار")),
        ("education", txt("master")),
        ("employment_status", txt("employed")),
        ("occupation", txt("مهندس")),
        ("financial_situation", txt("پایدار")),
        ("religion", txt("اسلام")),
        ("religiosity", txt("moderate")),
        ("smoking", txt("never")),
        ("health_notes", txt("هیچ")),
        ("lifestyle_notes", txt("فعال")),
        ("about", txt("کوهنوردی دوست دارم")),
    ];
    for (key, value) in answers {
        let r = answer(&pool, 100, key, value).await;
        collect_visible(&r, &mut seen);
    }
    let r = press(&pool, 100, "edit:skipsec").await;
    collect_visible(&r, &mut seen);
    handle_update(&pool, photo(100, "persian-photo", None)).await.unwrap();
    let r = press(&pool, 100, "reg:photo:done").await;
    collect_visible(&r, &mut seen);
    let r = press(&pool, 100, "edit:finish").await;
    collect_visible(&r, &mut seen);

    // Ignore HTML tags and `/commands`, which are the only Latin the plan allows.
    let mut cleaned = String::new();
    let mut in_tag = false;
    let mut in_command = false;
    for c in seen.chars() {
        if in_tag {
            in_tag = c != '>';
            continue;
        }
        if c == '<' {
            in_tag = true;
            continue;
        }
        if in_command {
            if c.is_ascii_alphanumeric() || c == '_' {
                continue;
            }
            in_command = false;
        }
        if c == '/' {
            in_command = true;
            continue;
        }
        cleaned.push(c);
    }
    let latin: String = cleaned.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    assert!(latin.is_empty(), "candidate-facing text must be Persian, found Latin letters: {latin:?}\n---\n{seen}");
}

// ------------------------------------------------------------------ M14 phase 6: gaps, menu, claiming, deletion

fn menu_keyboard(replies: &[Reply]) -> Option<Keyboard> {
    replies.iter().find_map(|r| match r {
        Reply::Menu { keyboard, .. } => Some(keyboard.clone()),
        _ => None,
    })
}

fn edited_menu(replies: &[Reply], message_id: i64) -> bool {
    replies.iter().any(|r| matches!(r, Reply::Menu { message_id: Some(m), .. } if *m == message_id))
}

async fn make_profile_with(pool: &SqlitePool, id: &str, fields: &[(&str, Value, Provenance)]) {
    let mut p = Profile::new(id);
    for (key, value, source) in fields {
        p.set(key, value.clone(), *source);
    }
    MmRepository::insert_profile(pool, &p).await.unwrap();
}

#[tokio::test]
async fn finish_stored_refuses_an_incomplete_draft_even_when_called_directly() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    answer(&pool, 100, "full_name", txt("Sara Karimi")).await;
    let link = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();

    assert!(!super::registration::finish_stored(&pool, &link).await.unwrap());
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "draft");
    assert_eq!(registration_state(&pool, 100).await, "collecting");

    // The crash-repair sweep must not finish a "confirmed" draft whose report is still incomplete either.
    let mut st = repo::get_state(&pool, 100).await.unwrap().unwrap();
    st["step"] = json!("confirmed");
    repo::set_state(&pool, 100, &st).await.unwrap();
    super::registration::queue_reminders(&pool).await.unwrap();
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "draft");
    assert_eq!(registration_state(&pool, 100).await, "collecting");
}

#[tokio::test]
async fn a_duplicate_start_and_the_generic_consent_button_never_drift_from_the_registration() {
    let pool = test_pool().await;
    let profile = start_registration(&pool, 100).await;
    // A second /start resumes the challenge, not the generic notice.
    let r = say(&pool, 100, "/start").await;
    assert_eq!(challenge_nonce(&r).len(), 32);
    press(&pool, 100, "reg:lang:en").await;
    let nonce = challenge_nonce(&press(&pool, 100, "reg:lang:en").await);
    press(&pool, 100, &format!("reg:human:{nonce}")).await;
    assert_eq!(registration_state(&pool, 100).await, "awaiting_consent");

    // /start during consent resumes the wizard's own consent prompt.
    let r = say(&pool, 100, "/start").await;
    let kb = first_keyboard(&r).unwrap();
    assert!(kb.iter().flatten().any(|b| b.callback_data == "reg:consent:y"), "{}", texts(&r));

    // The generic consent button is refused while the registration owns this chat.
    let r = texts(&press(&pool, 100, "consent:y").await);
    assert!(r.contains("no longer open"), "{r}");
    assert_eq!(registration_state(&pool, 100).await, "awaiting_consent");
    assert!(!repo::link_by_chat(&pool, 100).await.unwrap().unwrap().consented);

    // A photo or a generic language switch also resumes the registration.
    let r = handle_update(&pool, photo(100, "unconsented-photo", None)).await.unwrap();
    assert!(first_keyboard(&r).unwrap().iter().flatten().any(|b| b.callback_data == "reg:consent:y"));
    let r = press(&pool, 100, "lang:en").await;
    assert!(texts(&r).contains("Please note:"), "{}", texts(&r));
    assert!(first_keyboard(&r).unwrap().iter().flatten().any(|b| b.callback_data == "reg:consent:y"));
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "draft");
}

#[tokio::test]
async fn an_edit_flow_cleared_mid_registration_still_finishes_at_the_review_gate() {
    let pool = test_pool().await;
    let profile = registration_through_consent(&pool, 100).await;
    for (key, value) in required_answers() {
        if key == "about" {
            break;
        }
        answer(&pool, 100, key, value).await;
    }
    // Another command clears the wizard state; /edit then rebuilds it from the missing fields.
    repo::clear_state(&pool, 100).await.unwrap();
    let r = say(&pool, 100, "/edit").await;
    assert!(texts(&r).contains("About") || texts(&r).contains("about"), "{}", texts(&r));
    answer(&pool, 100, "about", txt("I love hiking.")).await;
    let review = skip_partner_and_review(&pool, 100).await;
    assert!(first_keyboard(&review).unwrap().iter().flatten().any(|b| b.callback_data.ends_with(":finish")));
    press(&pool, 100, "edit:finish").await;
    assert_eq!(registration_state(&pool, 100).await, "complete");
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "active");
}

#[tokio::test]
async fn claiming_an_imported_profile_reviews_only_intake_fields_and_keeps_provenance() {
    let pool = test_pool().await;
    make_profile_with(
        &pool,
        "p1",
        &[
            ("full_name", txt("Zahra Ahmadi"), Provenance::Matchmaker),
            ("occupation", txt("Architect"), Provenance::AiInferred),
            ("religion", txt("Islam"), Provenance::RuleExtracted),
            ("phone", txt("+989121234567"), Provenance::Matchmaker),
        ],
    )
    .await;
    repo::set_meta(&pool, "telegram_bot_username", "claim_bot").await.unwrap();
    let invite = super::commands::create_invite(&pool, "p1".to_string()).await.unwrap();
    let link = invite.link.expect("a bot username produces a working link");
    assert!(link.starts_with("https://t.me/claim_bot?start="), "{link}");

    say(&pool, 100, &format!("/start {}", invite.code)).await;
    let r = press(&pool, 100, "consent:y").await;
    let body = texts(&r);
    assert!(body.contains("Architect"), "{body}");
    assert!(body.contains("Islam"), "{body}");
    assert!(!body.contains("Zahra Ahmadi"), "a matchmaker-typed value is not part of the claim review: {body}");
    let kb = first_keyboard(&r).unwrap();
    assert!(kb.iter().flatten().any(|b| b.callback_data == "claim:ok"));
    assert!(kb.iter().flatten().any(|b| b.callback_data == "claim:edit"));

    press(&pool, 100, "claim:ok").await;
    let audit: (String, Option<String>) = sqlx::query_as("SELECT actor, detail FROM mm_audit_log WHERE action = 'claim_reviewed' AND entity_id = 'p1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audit.0, "candidate");
    assert!(audit.1.is_none());
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.fields["occupation"].source, Provenance::AiInferred);
    assert_eq!(stored.profile.fields["religion"].source, Provenance::RuleExtracted);
}

#[tokio::test]
async fn a_self_registration_with_a_duplicate_phone_is_flagged_and_still_activated() {
    let pool = test_pool().await;
    make_profile(&pool, "other", &[("phone", txt("+989123456789"))]).await;
    let profile = registration_through_consent(&pool, 100).await;
    finish_registration(&pool, 100).await;
    assert_eq!(MmRepository::get_profile(&pool, &profile).await.unwrap().unwrap().status, "active");
    let flags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_duplicate_flags WHERE reason = 'phone' AND profile_id = ?")
        .bind(&profile)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(flags, 1);
}

#[tokio::test]
async fn the_home_menu_edits_in_place_and_photo_removal_checks_ownership() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    make_profile(&pool, "p2", &[("full_name", txt("Ali"))]).await;
    link(&pool, "p1", 100).await;

    let r = say(&pool, 100, "/start").await;
    assert!(texts(&r).contains("Menu"), "{}", texts(&r));
    let kb = menu_keyboard(&r).unwrap();
    assert_eq!(kb.iter().flatten().map(|button| button.callback_data.as_str()).collect::<Vec<_>>(), ["home:msg"]);
    for (data, needle) in [
        ("home:profile", "Your profile"),
        ("home:q", "questionnaire"),
        ("home:matches", "no introductions"),
        ("home:msg", "Write your message"),
        ("home:lang", "Language"),
        ("home:notify", "Notifications"),
        ("home:settings", "Settings"),
        ("home:delete", "Request data deletion"),
        ("home:menu", "Menu"),
    ] {
        let r = press(&pool, 100, data).await;
        assert!(edited_menu(&r, 77), "{data} edits the menu in place: {r:?}");
        assert!(texts(&r).to_lowercase().contains(&needle.to_lowercase()), "{data}: {}", texts(&r));
    }

    // Photos: one Remove button per photo, ownership enforced.
    let store = PhotoStore::new(std::env::temp_dir().join(format!("mm_home_{}", uuid::Uuid::new_v4())));
    let mut add_photo = |profile: &'static str| {
        let store = store.clone();
        let pool = pool.clone();
        async move {
            let file = store.save(profile, b"jpeg-bytes", "image/jpeg").unwrap();
            let row = PhotoRow {
                id: uuid::Uuid::new_v4().to_string(),
                profile_id: profile.to_string(),
                stored_name: Some(file.stored_name.clone()),
                original_name: None,
                mime: "image/jpeg".into(),
                size_bytes: 10,
                sha256: None,
                position: 0,
                source: "telegram".into(),
                status: "ready".into(),
                telegram_file_id: None,
                download_attempts: 0,
                ack_message_id: None,
                created_at: repo::now_str(),
            };
            PhotoRepo::append(&pool, &row).await.unwrap();
            (row, store.path_for(profile, &file.stored_name).unwrap())
        }
    };
    let (mine, mine_path) = add_photo("p1").await;
    let (theirs, _) = add_photo("p2").await;
    link(&pool, "p2", 200).await;

    assert_reply_payloads(&press(&pool, 100, "home:photos").await);
    let r = handle_update_with_store(&pool, tap(100, &format!("ph:del:{}", theirs.id)), Some(&store)).await.unwrap();
    assert!(texts(&r).contains("no longer valid"), "{}", texts(&r));
    assert!(PhotoRepo::get(&pool, "p2", &theirs.id).await.unwrap().is_some());

    let r = handle_update_with_store(&pool, tap(100, &format!("ph:del:{}", mine.id)), Some(&store)).await.unwrap();
    assert!(edited_menu(&r, 77));
    assert!(PhotoRepo::get(&pool, "p1", &mine.id).await.unwrap().is_none());
    assert!(mine_path.exists(), "the photo file survives during the Undo window");
    let undo = r.iter().filter_map(|reply| first_keyboard(std::slice::from_ref(reply)))
        .flatten().flatten().find(|button| button.callback_data.starts_with("undo:")).unwrap().callback_data;
    assert!(texts(&press(&pool, 200, &undo).await).contains("no longer valid"));
    assert!(texts(&press(&pool, 100, &undo).await).contains("Photo restored"));
    assert!(PhotoRepo::get(&pool, "p1", &mine.id).await.unwrap().is_some());
    assert!(texts(&press(&pool, 100, &undo).await).contains("no longer valid"));
    press(&pool, 100, &format!("ph:del:{}", mine.id)).await;
    sqlx::query("UPDATE mm_telegram_state SET state=json_set(state, '$[0].expires', 0) WHERE chat_id=-100")
        .execute(&pool).await.unwrap();
    super::flow_undo::sweep(&pool, &store).await.unwrap();
    assert!(!mine_path.exists(), "the sweeper deletes the expired photo file");
}

#[tokio::test]
async fn an_assigned_questionnaire_push_carries_a_start_button_that_asks_the_first_question() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    crate::questionnaires::repo::ensure_builtin(&pool).await.unwrap();
    let assigned = crate::questionnaires::commands::assign(&pool, "p1", "mini_ipip", None).await.unwrap();
    let rows = repo::outbox_for_profile(&pool, "p1", 10).await.unwrap();
    let push = rows.iter().find(|r| r.kind == "questionnaire_assigned").expect("the push is queued");
    let kb = push.keyboard.as_ref().expect("the push has a Start button");
    assert_keyboard_budget(kb);
    let token = format!("q:start:{}", assigned.response.id);
    assert!(kb.iter().flatten().any(|b| b.callback_data == token), "{kb:?}");

    let r = press(&pool, 100, &token).await;
    assert_reply_payloads(&r);
    assert!(texts(&r).contains("Question 1"), "{}", texts(&r));
    let buttons = first_keyboard(&r).unwrap();
    let pause = buttons.iter().flatten().find(|button| button.callback_data.starts_with("q:pause:")).unwrap();
    let answer = buttons.iter().flatten().find(|button| button.callback_data.starts_with("q:a:")).unwrap();
    assert!(texts(&press(&pool, 100, &pause.callback_data).await).contains("Questionnaire paused"));
    press(&pool, 100, &answer.callback_data).await;
    assert!(crate::questionnaires::repo::get_response(&pool, assigned.response.id).await.unwrap().unwrap().answers.is_empty());
    assert!(texts(&press(&pool, 100, &token).await).contains("Question 1"));
}

#[tokio::test]
async fn erasing_a_profile_queues_a_farewell_that_is_sent_once_and_removed() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[("full_name", txt("Sara"))]).await;
    link(&pool, "p1", 100).await;
    let store = PhotoStore::new(std::env::temp_dir().join(format!("mm_erase_{}", uuid::Uuid::new_v4())));
    crate::mm::erase::erase_profile(&pool, &store, "p1").await.unwrap();
    assert!(MmRepository::get_profile(&pool, "p1").await.unwrap().is_none());
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_candidate_farewells").fetch_one(&pool).await.unwrap();
    assert_eq!(queued, 1);

    let api = MockApi::default();
    assert_eq!(send_farewells(&pool, &api).await.unwrap(), 1);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_candidate_farewells").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 0);
    let sent = api.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 100);
    assert!(sent[0].1.contains("deleted") || sent[0].1.contains("حذف"), "{}", sent[0].1);
}

// ------------------------------------------------------------------ phase 1: quick wins

#[derive(Default)]
struct CaretApi {
    answers: Mutex<Vec<Option<String>>>,
    actions: Mutex<Vec<String>>,
}

#[tokio::test]
async fn onboarding_asks_for_language_first_and_requires_a_valid_phone() {
    let pool = test_pool().await;
    repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    for (chat, language, step, phone, yes, no) in [
        (100, "en", "Step 1 of 3", "Enter your mobile number, for example 09121234567.", "I agree", "No, thanks."),
        (200, "fa", "مرحله ۱ از ۳", "شماره تلفن همراه خود را وارد کنید (مثلاً ۰۹۱۲۱۲۳۴۵۶۷).", "موافقم", "نه، ممنون."),
    ] {
        let start = handle_update(&pool, msg_in(chat, "/start", "en-US")).await.unwrap();
        assert_eq!(texts(&start), super::render::language_prompt_text());
        assert_eq!(first_keyboard(&start).unwrap().iter().flatten().map(|button| button.callback_data.as_str()).collect::<Vec<_>>(), ["lang:en", "lang:fa"]);
        let challenge = press(&pool, chat, &format!("lang:{language}")).await;
        assert!(texts(&challenge).contains(step), "{}", texts(&challenge));
        assert_eq!(first_keyboard(&challenge).unwrap().iter().flatten().count(), 1);
        let consent = press(&pool, chat, &format!("reg:human:{}", challenge_nonce(&challenge))).await;
        assert_eq!(first_keyboard(&consent).unwrap().iter().flatten().map(|button| button.text.as_str()).collect::<Vec<_>>(), [yes, no]);
        let prompt = press(&pool, chat, "reg:consent:y").await;
        assert!(first_keyboard(&prompt).is_none());
        assert!(texts(&prompt).contains(phone));
        let locale = Locale::parse(language).unwrap();
        let (toast, message, _) = super::render::stale(super::render::StaleKind::Unlinked, locale);
        assert_eq!(texts(&press(&pool, chat, "reg:phone:skip").await), format!("{toast}\n{message}"));
        for invalid in ["ادامه بدون شماره", "123"] {
            let retry = say(&pool, chat, invalid).await;
            assert!(first_keyboard(&retry).is_none());
            assert!(texts(&retry).contains(&super::render::phone_invalid_text(locale)));
            assert!(texts(&retry).ends_with(&texts(&prompt)));
            assert!(repo::link_by_chat(&pool, chat).await.unwrap().is_none());
        }
        say(&pool, chat, "09351234567").await;
        assert_eq!(repo::link_by_chat(&pool, chat).await.unwrap().unwrap().locale, locale);

        let invited_chat = chat + 1;
        make_profile(&pool, language, &[]).await;
        let invite = repo::create_invite(&pool, language).await.unwrap();
        let consent = handle_update(&pool, msg_in(invited_chat, &format!("/start {}", invite.code), language)).await.unwrap();
        assert_eq!(first_keyboard(&consent).unwrap().iter().flatten()
            .map(|button| (button.text.as_str(), button.callback_data.as_str())).collect::<Vec<_>>(),
            [(yes, "consent:y"), (no, "consent:n")]);
    }
}

#[tokio::test]
async fn phase_three_language_updates_the_scoped_command_menu() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let api = MockApi::default();
    let context = ctx(0);
    for (id, language) in [(1000, "fa"), (1001, "en")] {
        let mut update = tap(100, &format!("lang:{language}"));
        update.update_id = id;
        super::worker::process_update(&pool, &api, update, &context).await.unwrap();
    }
    let menus = api.command_menus.lock().unwrap();
    assert_eq!(menus.len(), 2);
    for ((chat, commands), description) in menus.iter().zip(["نمای کلی", "Overview"]) {
        assert_eq!(*chat, 100);
        assert_eq!(commands[0].1, description);
        assert_eq!(commands.iter().map(|entry| entry.0.as_str()).collect::<Vec<_>>(),
            ["menu", "introductions", "chats", "questionnaires", "inbox", "profile", "settings", "help"]);
    }
    let keyboards = api.reply_keyboards.lock().unwrap();
    assert_eq!(keyboards.len(), 2);
    assert_eq!(keyboards[0].keyboard[0][0].text, "معرفی‌های باز");
    assert_eq!(keyboards[1].keyboard[0][0].text, "Open introductions");
}

#[tokio::test]
async fn bottom_menu_labels_bypass_candidate_capture_and_keep_old_labels() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    for flow in ["edit", "request_info", "register", "template_ai", "pref"] {
        repo::set_state(&pool, 100, &json!({"flow": flow, "current": "city"})).await.unwrap();
        let replies = say(&pool, 100, "  باز کردن   تنظیمات ").await;
        assert!(texts(&replies).contains("Settings"), "{flow}: {replies:?}");
        assert!(menu_keyboard(&replies).unwrap().iter().flatten().all(|button| button.callback_data != "home:menu"));
    }
    let replies = say(&pool, 100, "View profile").await;
    assert!(texts(&replies).contains("Your profile"));
}

#[tokio::test]
async fn bottom_menu_each_candidate_destination_opens_a_fresh_screen() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    for (entry, heading) in super::bottom_menu::CANDIDATE.iter().zip([
        "introductions", "introduction chats", "questionnaires", "activity", "your profile", "settings",
    ]) {
        for label in [entry.en, entry.fa] {
            let replies = say(&pool, 100, label).await;
            assert!(texts(&replies).to_lowercase().contains(heading), "{label}: {replies:?}");
            assert!(!replies.iter().any(|reply| matches!(reply, Reply::Menu { message_id: Some(_), .. } | Reply::Edit { .. })));
        }
    }
}

#[tokio::test]
async fn bottom_menu_icon_rejection_falls_back_once_per_bot() {
    let pool = test_pool().await;
    let api = MockApi { reject_menu_icons: true, ..Default::default() };
    repo::set_meta(&pool, "telegram_menu_icons_candidate", r#"{"matches":"123"}"#).await.unwrap();
    for chat in [100, 200, 100] {
        super::bottom_menu::refresh(&pool, &api, repo::Bot::Candidate, chat, Locale::En,
            super::bottom_menu::CANDIDATE.iter().collect(), false).await.unwrap();
    }
    let keyboards = api.reply_keyboards.lock().unwrap();
    assert_eq!(keyboards.len(), 3);
    assert_eq!(keyboards[0].keyboard[0][0].icon_custom_emoji_id.as_deref(), Some("123"));
    assert!(keyboards[1..].iter().flat_map(|markup| markup.keyboard.iter().flatten()).all(|button| button.icon_custom_emoji_id.is_none()));
    let payload = serde_json::to_value(&keyboards[0]).unwrap();
    assert_eq!(payload["is_persistent"], true);
    assert_eq!(payload["resize_keyboard"], true);
    assert_eq!(payload["one_time_keyboard"], false);
    let button = &payload["keyboard"][0][0];
    assert!(button.get("callback_data").is_none() && button.get("style").is_none());
}

#[tokio::test]
async fn bottom_menu_exits_an_introduction_without_relaying_the_label() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    make_profile(&pool, "pb", &[]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    for chat in [100, 200] {
        press(&pool, chat, &format!("intro:y:{id}")).await;
    }
    press(&pool, 100, &format!("talk:{id}")).await;
    let replies = say(&pool, 100, "Open chats").await;
    assert!(texts(&replies).contains("now chatting with your matchmaker"));
    assert!(!replies.iter().any(|reply| matches!(reply, Reply::RelayText { .. })));
    let target: Option<String> = sqlx::query_scalar("SELECT match_id FROM mm_telegram_chat_targets WHERE chat_id=100")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(target, None);
}

#[tokio::test]
async fn bottom_menu_removes_the_keyboard_after_staff_disconnect() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let api = MockApi::default();
    super::worker::process_update(&pool, &api, numbered(1001, 100, "/menu"), &ctx(0)).await.unwrap();
    assert_eq!(api.reply_keyboards.lock().unwrap().len(), 1);
    repo::delete_link(&pool, "p1").await.unwrap();
    for _ in 0..2 {
        super::bottom_menu::cleanup_candidate(&pool, &api).await.unwrap();
    }
    assert_eq!(*api.removed_keyboards.lock().unwrap(), [100]);
}

#[tokio::test]
async fn phase_three_settings_match_commands_and_confirmations() {
    use super::types::ButtonStyle;
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let menu = press(&pool, 100, "home:settings").await;
    let command = say(&pool, 100, "/settings").await;
    assert_eq!(menu_keyboard(&menu), menu_keyboard(&command));
    assert!(edited_menu(&menu, 77));
    let keyboard = menu_keyboard(&menu).unwrap();
    assert!(keyboard.iter().flatten().all(|button| button.style.is_none()));
    for (action, confirm, cancel) in [
        ("set:unlink", "Disconnect chat", "Keep connected"),
        ("set:forget", "Request deletion", "Keep my data"),
    ] {
        let replies = press(&pool, 100, action).await;
        let keyboard = menu_keyboard(&replies).unwrap();
        assert!(keyboard.iter().flatten().any(|button| button.text == confirm && button.style == Some(ButtonStyle::Danger)));
        assert!(keyboard.iter().flatten().any(|button| button.text == cancel && button.style.is_none()));
        assert!(keyboard.iter().flatten().any(|button| button.callback_data == "home:settings" && button.style.is_none()));
    }
}

#[tokio::test]
async fn phase_three_preferences_page_and_ownership() {
    let pool = test_pool().await;
    for (profile, chat) in [("p1", 100), ("p2", 200)] {
        make_profile(&pool, profile, &[]).await;
        link(&pool, profile, chat).await;
    }
    for _ in 0..9 {
        for callback in ["pref:add", "pref:f:age"] { press(&pool, 100, callback).await; }
        say(&pool, 100, "25").await;
        say(&pool, 100, "skip").await;
        press(&pool, 100, "pref:s:preferred").await;
    }
    let first = first_keyboard(&say(&pool, 100, "/preferences").await).unwrap();
    assert_eq!(first.iter().flatten().filter(|button| button.callback_data.starts_with("pref:del:")).count(), 8);
    assert!(first.iter().flatten().any(|button| button.callback_data == "pg:prefs:1" && button.text == "Next ›"));
    let second = press(&pool, 100, "pg:prefs:1").await;
    let keyboard = menu_keyboard(&second).unwrap();
    assert!(edited_menu(&second, 77));
    let remove = keyboard.iter().flatten().filter(|button| button.callback_data.starts_with("pref:del:")).collect::<Vec<_>>();
    assert_eq!(remove.len(), 1);
    assert!(keyboard.iter().flatten().any(|button| button.callback_data == "pg:prefs:0"));
    press(&pool, 200, &remove[0].callback_data).await;
    assert_eq!(MmRepository::get_preferences(&pool, "p1").await.unwrap().len(), 9);
    let after = press(&pool, 100, &remove[0].callback_data).await;
    assert!(edited_menu(&after, 77));
    assert!(menu_keyboard(&after).unwrap().iter().flatten().all(|button| !button.callback_data.starts_with("pg:")));
}

#[tokio::test]
async fn phase_two_refusals_offer_a_recovery_action() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    link(&pool, "pa", 100).await;
    for (chat, callback, recovery) in [
        (100, "home:missing", "home:menu"),
        (100, "q:start:42", "home:q"),
        (100, "reg:photo:done", "home:edit"),
        (100, "pref:s:preferred", "home:prefs"),
        (200, "home:profile", "reg:start"),
    ] {
        let replies = press(&pool, chat, callback).await;
        assert!(matches!(&replies[..], [Reply::AnswerCallback { .. }, Reply::Menu { message_id: Some(77), keyboard, .. }]
            if keyboard.iter().flatten().any(|button| button.callback_data == recovery)), "{callback}: {replies:?}");
        assert_reply_payloads(&replies);
    }
}

#[tokio::test]
async fn phase_two_template_wait_uses_persisted_progress() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    link(&pool, "pa", 100).await;
    let link = repo::link_by_chat(&pool, 100).await.unwrap().unwrap();
    let job = super::candidate_jobs::enqueue(&pool, &link, 12, 0).await.unwrap();
    sqlx::query("UPDATE mm_candidate_jobs SET progress=63 WHERE id=?").bind(job).execute(&pool).await.unwrap();
    let replies = press(&pool, 100, "reg:photo:done").await;
    assert!(texts(&replies).contains("63%"), "{replies:?}");
}

#[tokio::test]
async fn phase_two_failed_relay_notifies_sender_and_staff() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    make_profile(&pool, "pb", &[]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    for chat in [100, 200] {
        press(&pool, chat, &format!("intro:y:{id}")).await;
    }
    press(&pool, 100, &format!("talk:{id}")).await;
    let api = MockApi::default();
    api.script(vec![Err(TgError::Forbidden), Ok(10)]);
    super::worker::process_update(&pool, &api, numbered(802, 100, "Hello"), &ctx(0)).await.unwrap();
    assert_eq!(&*api.sent.lock().unwrap(), &[(100, "Not delivered. Your matchmaker has been told.".to_owned())]);
    let failures = repo::delivery_failures(&pool).await.unwrap();
    assert!(matches!(&failures[..], [(kind, Some(profile), ..)] if kind == "chat_relay" && profile == "pa"));
}

#[tokio::test]
async fn phase_one_invalid_and_versioned_callbacks_recover_without_writing() {
    use super::callback::Confirmation;
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    make_profile(&pool, "pb", &[]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    let stale = Confirmation::Decline { id: &id, status: MatchStatus::BothInterested }.encode();
    let replies = press(&pool, 100, &stale).await;
    assert!(matches!(&replies[..], [Reply::AnswerCallback { .. }, Reply::Menu { message_id: Some(77), keyboard, .. }]
        if keyboard[0][0].callback_data == "home:matches"));
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::IntroductionProposed);
    let malformed = press(&pool, 100, "consent:maybe").await;
    assert!(matches!(&malformed[..], [Reply::AnswerCallback { .. }, Reply::Menu { message_id: Some(77), keyboard, .. }]
        if keyboard[0][0].callback_data == "home:menu"));
    let current = Confirmation::Decline { id: &id, status: MatchStatus::IntroductionProposed }.encode();
    press(&pool, 100, &current).await;
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::Declined);
}

#[test]
fn phase_one_button_styles_are_optional_in_json() {
    use super::types::{button, danger, primary, success, InlineButton};
    let old = json!({"text": "Back", "callback_data": "home:menu"});
    assert_eq!(serde_json::from_value::<InlineButton>(old.clone()).unwrap(), button("Back", "home:menu"));
    assert_eq!(serde_json::to_value(button("Back", "home:menu")).unwrap(), old);
    for (button, style) in [
        (primary("Open profile", "home:profile"), "primary"),
        (success("Record interest", "intro:y:match-id"), "success"),
        (danger("Decline introduction", "cf:d:match-id:both_interested"), "danger"),
    ] {
        assert_eq!(serde_json::to_value(button).unwrap()["style"], style);
    }
}

#[test]
fn phase_one_callback_codec_checks_shape_and_byte_limits() {
    use super::callback::{object_version, Callback, Confirmation};
    let id = uuid::Uuid::new_v4().to_string();
    let version = object_version(&id);
    for confirmation in [
        Confirmation::Decline { id: &id, status: MatchStatus::IntroductionProposed },
        Confirmation::Photo { id: &id, version: &version },
        Confirmation::Preference { id: &id, version: &version },
    ] {
        let wire = confirmation.encode();
        assert!(wire.len() <= 64);
        assert_eq!(Callback::parse(&wire), Some(Callback::Confirm(confirmation)));
    }
    for valid in ["chat:some-id", "talk:mm", "q:a:1:0:-2", "edit:done", "reg:date:none", "pref:s:deal_breaker"] {
        assert!(Callback::parse(valid).is_some(), "{valid}");
    }
    for invalid in ["", "consent:yes", "q:a:1:0:2:extra", "edit:b:2", "ph:del:", "lang:en-US", "cf:p:id:short"] {
        assert!(Callback::parse(invalid).is_none(), "{invalid}");
    }
    assert!(Callback::parse(&format!("match:open:{}", "a".repeat(53))).is_some());
    assert!(Callback::parse(&format!("match:open:{}", "a".repeat(54))).is_none());
}

#[test]
fn phase_one_error_replies_offer_only_safe_actions() {
    use super::user_error::{reference_id, UserError};
    let id = reference_id(1_234_567);
    assert_eq!(id.len(), 6);
    assert_ne!(id, reference_id(1_234_568));
    let internal = UserError::from("private database detail".to_owned());
    for callback in ["home:profile", "q:start:12", "lang:en", "match:open:example", "home:msg", "intro:n:example", "q:a:1:0:1", "forged"] {
        let reply = internal.reply(100, Locale::En, &id, Some(callback));
        assert!(texts(&[reply.clone()]).contains(&format!("Ref {id}")));
        assert!(!texts(&[reply.clone()]).contains("private database detail"));
        let keyboard = first_keyboard(&[reply]).unwrap();
        assert_eq!(keyboard.iter().flatten().any(|button| button.callback_data == callback),
            matches!(callback, "home:profile" | "q:start:12" | "lang:en" | "match:open:example"), "{callback}");
    }
    let reply = UserError::introduction("example", "lost connection".to_owned())
        .reply(100, Locale::En, &id, Some("intro:n:example"));
    assert!(texts(&[reply.clone()]).contains("Couldn’t confirm the result"));
    let keyboard = first_keyboard(&[reply]).unwrap();
    assert_eq!(keyboard[0][0].callback_data, "match:open:example");
}

#[tokio::test]
async fn phase_zero_candidate_button_presses_are_answered_once() {
    let pool = test_pool().await;
    let profile = uuid::Uuid::new_v4().to_string();
    make_profile(&pool, &profile, &[("full_name", txt("Sara"))]).await;
    link(&pool, &profile, 100).await;
    let ctx = ctx(0);
    let api = CaretApi::default();
    for (index, (chat, data)) in [
        (100, "home:profile"),
        (100, "home:profile"),
        (100, "match:open:missing"),
        (100, "unknown"),
        (200, "home:profile"),
    ].into_iter().enumerate() {
        let mut update = tap(chat, data);
        update.update_id = 100 + index as i64;
        let callback = update.callback_query.as_mut().unwrap();
        callback.id = format!("phase-zero-{index}");
        api.answers.lock().unwrap().clear();
        super::worker::process_update(&pool, &api, update, &ctx).await.unwrap();
        assert_eq!(api.answers.lock().unwrap().len(), 1, "{chat}: {data}");
    }
}

#[test]
fn phase_zero_introduction_keyboards_fit_real_match_ids() {
    let match_id = uuid::Uuid::new_v4().to_string();
    for locale in [Locale::En, Locale::Fa] {
        assert_keyboard_budget(&notify::intro_keyboard(locale, &match_id));
        assert_keyboard_budget(&super::engine::outcome_keyboard(locale, &match_id));
    }
}

#[tokio::test]
async fn phase_zero_operator_replies_have_text() {
    let pool = test_pool().await;
    let ctx = ctx(100);
    for command in ["/help", "/ops status", "/ops veto bad-id", "/ops unknown"] {
        let replies = super::admin::intercept(&pool, &msg(100, command), &ctx).await.unwrap();
        assert!(!replies.is_empty(), "{command}");
        assert_reply_payloads(&replies);
    }
}

#[tokio::test]
async fn operator_intercept_uses_saved_language_and_structured_results() {
    let pool = test_pool().await;
    let ctx = ctx(100);
    let reply = |command: &'static str| {
        let pool = &pool;
        let ctx = &ctx;
        async move {
            let replies = super::admin::intercept(pool, &numbered(42, 100, command), ctx).await.unwrap();
            match replies.as_slice() {
                [Reply::Send { text, .. }] => text.clone(),
                other => panic!("expected one operator message, got {other:?}"),
            }
        }
    };
    let status = reply("/ops status").await;
    assert!(status.starts_with("اجراهای در جریان: 0"));
    assert!(status.lines().last().unwrap().starts_with("زمان ثبت: <code>"));
    assert!(status.ends_with(" UTC</code>"));
    assert!(reply("/ops digest").await.contains("پیام‌های ارسال‌شده: 0"));
    assert!(reply("/ops pause").await.starts_with("فراخوان مدل متوقف شد."));

    crate::staff::state::set_locale(&pool, 100, Locale::En).await.unwrap();
    let help = reply("/ops <unknown>").await;
    assert!(help.contains("Command not recognized"));
    assert!(help.contains("use its /ops buttons"));
    for command in ["status", "pause", "resume", "spend", "digest", "veto &lt;run_id&gt;"] {
        assert!(help.contains(&format!("<code>/ops {command}</code>")));
    }
    assert!(!help.contains("<unknown>"));
    assert!(reply("/ops spend").await.starts_with("Model calls in the last hour"));
    assert!(reply("/ops resume").await.starts_with("New model calls can start again."));
    let reference = super::user_error::reference_id(42);
    assert_eq!(
        reply("/ops veto <invalid>").await,
        format!("Couldn’t run /ops veto. Ref {reference}\n<code>Enter a numeric run ID: /ops veto &lt;run_id&gt;</code>"),
    );

    sqlx::query("DROP TABLE mm_outbox").execute(&pool).await.unwrap();
    assert_eq!(
        reply("/ops status").await,
        format!("Couldn’t run /ops status. Ref {reference}\n<code>Check the server logs for this reference.</code>"),
    );
    crate::staff::state::set_locale(&pool, 100, Locale::Fa).await.unwrap();
    assert_eq!(
        reply("/ops status").await,
        format!("فرمان /ops status اجرا نشد. کد پیگیری: {reference}\n<code>این کد پیگیری را در گزارش‌های سرور جست‌وجو کنید.</code>"),
    );
}

#[async_trait]
impl TelegramApi for CaretApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> { Ok(BotInfo { id: 1, username: "caret".into() }) }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> { Ok(vec![]) }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> { Ok(1) }
    async fn answer_callback(&self, _i: &str, text: Option<&str>) -> Result<(), TgError> {
        self.answers.lock().unwrap().push(text.map(str::to_string));
        Ok(())
    }
    async fn send_chat_action(&self, _c: i64, action: &str) -> Result<(), TgError> {
        self.actions.lock().unwrap().push(action.to_string());
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> { Ok(()) }
    async fn set_commands(&self) -> Result<(), TgError> { Ok(()) }
    async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> { Err(TgError::BadRequest("none".into())) }
    async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> { Err(TgError::BadRequest("none".into())) }
}

#[tokio::test]
async fn a_slow_button_press_is_answered_early_with_a_chat_action() {
    let api = CaretApi::default();
    let handler = async {
        tokio::time::sleep(Duration::from_millis(1800)).await;
        Ok::<_, String>(vec![Reply::AnswerCallback { id: "cb".into(), text: Some("done".into()) }])
    };
    let (replies, early) = super::worker::answer_early_or_await(
        &api,
        7,
        "cb",
        async { "Working…".to_string() },
        handler,
        repo::Bot::Staff,
        std::time::Instant::now(),
    )
    .await;
    assert!(early, "the slow press is answered early");
    assert_eq!(api.answers.lock().unwrap().as_slice(), &[Some("Working…".to_string())]);
    assert_eq!(api.actions.lock().unwrap().len(), 1, "one typing action is started while the handler runs");
    // The handler's own answer is still reported; the caller drops it because the press was already answered.
    let own = replies.unwrap();
    assert!(matches!(own.as_slice(), [Reply::AnswerCallback { .. }]));
}

#[tokio::test]
async fn a_fast_button_press_keeps_the_handlers_own_toast() {
    let api = CaretApi::default();
    let handler = async { Ok::<_, String>(vec![Reply::AnswerCallback { id: "cb".into(), text: Some("quick".into()) }]) };
    let (replies, early) = super::worker::answer_early_or_await(
        &api,
        7,
        "cb",
        async { "Working…".to_string() },
        handler,
        repo::Bot::Staff,
        std::time::Instant::now(),
    )
    .await;
    assert!(!early);
    assert!(api.answers.lock().unwrap().is_empty(), "the helper never answers a fast handler");
    assert!(api.actions.lock().unwrap().is_empty());
    let own = replies.unwrap();
    assert_eq!(own, vec![Reply::AnswerCallback { id: "cb".into(), text: Some("quick".into()) }]);
}

#[derive(Default)]
struct LimitApi;

#[async_trait]
impl TelegramApi for LimitApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> { Ok(BotInfo { id: 1, username: "limit".into() }) }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> { Ok(vec![]) }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        Err(TgError::RateLimited { retry_after_secs: 2 })
    }
    async fn answer_callback(&self, _i: &str, _t: Option<&str>) -> Result<(), TgError> {
        Err(TgError::RateLimited { retry_after_secs: 2 })
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
        Err(TgError::RateLimited { retry_after_secs: 2 })
    }
    async fn set_commands(&self) -> Result<(), TgError> { Ok(()) }
    async fn get_file(&self, _f: &str) -> Result<FileInfo, TgError> { Err(TgError::BadRequest("none".into())) }
    async fn download_file(&self, _f: &FileInfo) -> Result<Vec<u8>, TgError> { Err(TgError::BadRequest("none".into())) }
}

#[tokio::test]
async fn a_rate_limited_cosmetic_reply_is_dropped_without_waiting() {
    let pool = test_pool().await;
    let api = LimitApi;
    let c = ctx(0);
    let start = std::time::Instant::now();
    let delivered = super::worker::deliver_reply(&pool, &api, &Reply::EditMarkup { chat_id: 9, message_id: 3, keyboard: None }, &c).await;
    assert!(!delivered);
    assert!(start.elapsed() < Duration::from_secs(1), "a cosmetic reply is dropped, not slept on");
}

#[tokio::test]
async fn a_rate_limited_staff_reply_goes_to_the_outbox() {
    let pool = test_pool().await;
    let api = LimitApi;
    let mut c = ctx(0);
    c.bot = repo::Bot::Staff;
    let delivered = super::worker::deliver_reply(&pool, &api, &Reply::text(7, "hello"), &c).await;
    assert!(!delivered);
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_outbox WHERE chat_id = 7 AND bot = 'staff' AND status = 'pending'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 1, "the staff reply is not lost");
    assert!(repo::due_bot(&pool, repo::Bot::Staff, 10).await.unwrap().is_empty(), "it is delayed, not sent immediately");
}

#[tokio::test]
async fn registration_questions_show_only_their_label() {
    let pool = test_pool().await;
    registration_through_consent(&pool, 100).await;
    let mut last = Vec::new();
    for (key, value) in required_answers().into_iter().take(9) {
        last = answer(&pool, 100, key, value).await;
        assert!(!texts(&last).contains("Step "), "{}", texts(&last));
    }
    assert!(!texts(&last).contains("Step "), "{}", texts(&last));
}

#[tokio::test]
async fn paid_introduction_chat_relays_and_releases_only_after_both_payments() {
    use super::match_chat;
    use matchmaking_core::autonomy::Actor;

    let pool = test_pool().await;
    sqlx::query("INSERT INTO mm_settings_overrides(key,value,updated_at) VALUES('introductions.chat_window_hours','24',?)")
        .bind(repo::now_str()).execute(&pool).await.unwrap();
    make_profile(&pool, "pa", &[("full_name", txt("Sara Karimi"))]).await;
    make_profile(&pool, "pb", &[("full_name", txt("Ali Rezaei"))]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    sqlx::query("UPDATE mm_telegram_links SET username=CASE chat_id WHEN 100 THEN 'sara_k' ELSE NULL END")
        .execute(&pool).await.unwrap();
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    for chat in [100, 200] {
        press(&pool, chat, &format!("intro:y:{id}")).await;
    }
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::BothInterested);
    assert!(match_chat::is_open(&pool, &id).await.unwrap());
    let unaddressed = say(&pool, 100, "Choose the recipient").await;
    assert!(texts(&unaddressed).contains("Who should receive this message?"));
    assert!(!unaddressed.iter().any(|reply| matches!(reply, Reply::RelayText { .. })));
    press(&pool, 100, "talk:mm").await;
    for (sender, recipient) in [(100, 200), (200, 100)] {
        press(&pool, sender, &format!("chat:{id}")).await;
        let replies = say(&pool, sender, "سلام <دوست>").await;
        assert!(matches!(&replies[..], [Reply::RelayText { chat_id, text, .. }]
            if *chat_id == recipient && text.ends_with("\nسلام &lt;دوست&gt;") && !text.contains("Karimi") && !text.contains("Rezaei")));
    }
    for contact in ["۰۹۱۲ ۳۴۵ ۶۷۸۹", "@handle", "example.com", "test@example.org", "واتساپ آیدی"] {
        let replies = say(&pool, 100, contact).await;
        assert!(matches!(&replies[..], [Reply::Send { chat_id: 100, text, .. }] if text.contains("Contact details are shared")));
    }
    for (field, payload) in [
        ("voice", serde_json::json!({"file_id":"voice-id"})),
        ("photo", serde_json::json!([{"file_id":"photo-id"}])),
    ] {
        let mut message = serde_json::json!({"message_id":42,"from":{"id":100},"chat":{"id":100,"type":"private"}});
        message[field] = payload;
        let update = serde_json::from_value(serde_json::json!({"update_id":42,"message":message})).unwrap();
        let replies = super::engine::handle_update(&pool, update).await.unwrap();
        assert!(matches!(&replies[..], [Reply::RelayMedia { chat_id: 200, voice, file_id, .. }]
            if *voice == (field == "voice") && file_id == &format!("{field}-id")));
    }
    let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_match_chat_messages WHERE match_id=? AND blocked=1")
        .bind(&id).fetch_one(&pool).await.unwrap();
    assert_eq!(blocked, 5);
    let deadline: i64 = sqlx::query_scalar("SELECT window_until FROM mm_match_chats WHERE match_id=?").bind(&id).fetch_one(&pool).await.unwrap();
    let created: String = sqlx::query_scalar("SELECT created_at FROM mm_match_chats WHERE match_id=?").bind(&id).fetch_one(&pool).await.unwrap();
    assert_eq!(deadline - chrono::DateTime::parse_from_rfc3339(&created).unwrap().timestamp(), 24 * 3600);
    match_chat::staff_action(&pool, 900, Actor::Matchmaker, &id, "e").await.unwrap();
    let extended: i64 = sqlx::query_scalar("SELECT window_until FROM mm_match_chats WHERE match_id=?").bind(&id).fetch_one(&pool).await.unwrap();
    assert_eq!(extended - deadline, 24 * 3600);
    sqlx::query("UPDATE mm_match_chats SET window_until=0 WHERE match_id=?").bind(&id).execute(&pool).await.unwrap();
    match_chat::expire(&pool).await.unwrap();
    match_chat::expire(&pool).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM mm_match_chats WHERE match_id=?").bind(&id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "awaiting_payment");
    let notices = outbox(&pool, "pa").await;
    assert_eq!(notices.iter().filter(|notice| notice.kind == "chat_awaiting_payment").count(), 1);
    match_chat::staff_action(&pool, 900, Actor::Matchmaker, &id, "a").await.unwrap();
    assert!(outbox(&pool, "pa").await.iter().all(|notice| notice.kind != "chat_contacts"));
    match_chat::staff_action(&pool, 900, Actor::Matchmaker, &id, "b").await.unwrap();
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::ContactExchanged);
    let first = outbox(&pool, "pa").await.into_iter().find(|notice| notice.kind == "chat_contacts").unwrap();
    let second = outbox(&pool, "pb").await.into_iter().find(|notice| notice.kind == "chat_contacts").unwrap();
    assert!(first.text.contains("tg://user?id=200") && !first.text.contains('@'));
    assert!(second.text.contains("@sara_k") && second.text.contains("tg://user?id=100"));
}

#[tokio::test]
async fn declining_an_open_chat_ends_the_relay() {
    let pool = test_pool().await;
    make_profile(&pool, "pa", &[]).await;
    make_profile(&pool, "pb", &[]).await;
    link(&pool, "pa", 100).await;
    link(&pool, "pb", 200).await;
    let id = new_match(&pool, "pa", "pb").await;
    propose(&pool, &id).await;
    for chat in [100, 200] {
        press(&pool, chat, &format!("intro:y:{id}")).await;
        if chat == 200 { press(&pool, chat, &format!("chat:{id}")).await; }
    }
    press(&pool, 100, &format!("outcome:no:{id}")).await;
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::BothInterested);
    press(&pool, 100, &format!("cf:s:{id}:both_interested")).await;
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::Declined);
    assert!(matches!(&say(&pool, 200, "سلام").await[..], [Reply::Send { chat_id: 200, .. }]));
    assert!(outbox(&pool, "pb").await.iter().any(|notice| notice.kind == "not_going_ahead"));
}

#[tokio::test]
async fn chat_picker_routes_pending_messages_and_replies_to_deliveries() {
    let pool = test_pool().await;
    for (profile, chat) in [("pa", 100), ("pb", 200), ("pc", 300)] {
        make_profile(&pool, profile, &[("gender", txt(if profile == "pa" { "female" } else { "male" }))]).await;
        link(&pool, profile, chat).await;
    }
    let first = new_match(&pool, "pa", "pb").await;
    let second = new_match(&pool, "pa", "pc").await;
    for (id, partner) in [(&first, 200), (&second, 300)] {
        propose(&pool, id).await;
        for chat in [100, partner] { press(&pool, chat, &format!("intro:y:{id}")).await; }
    }
    let picker = first_keyboard(&say(&pool, 100, "سلام").await).unwrap();
    assert_eq!(picker.iter().flatten().filter(|button| button.callback_data.starts_with("talk:")).count(), 3);
    assert!(picker.iter().flatten().any(|button| button.callback_data == "home:menu"));
    assert!(matches!(press(&pool, 100, &format!("talk:{first}")).await.last(), Some(Reply::RelayText { chat_id: 200, .. })));
    let api = ScriptApi::default();
    press(&pool, 300, &format!("talk:{second}")).await;
    let relayed = say(&pool, 300, "سلام خوبی").await;
    assert!(matches!(&relayed[..], [Reply::RelayText { chat_id: 100, .. }]));
    assert!(super::worker::deliver_reply(&pool, &api, &relayed[0], &ctx(900)).await);
    let reply = |text: &str| {
        let mut update = msg(100, text);
        update.message.as_mut().unwrap().reply_to_message = Some(super::types::MessageRef { message_id: 1 });
        update
    };
    assert!(matches!(&handle_update(&pool, reply("خوبم")).await.unwrap()[..], [Reply::RelayText { chat_id: 300, .. }]));
    for _ in 0..50 {
        assert!(matches!(&say(&pool, 100, "سلام").await[..], [Reply::RelayText { chat_id: 300, .. }]));
    }
    sqlx::query("UPDATE mm_match_chats SET window_until=0 WHERE match_id=?").bind(&second).execute(&pool).await.unwrap();
    super::match_chat::expire(&pool).await.unwrap();
    assert!(texts(&say(&pool, 100, "پیام بعدی").await).contains("This chat ended"));
    assert!(texts(&handle_update(&pool, reply("پاسخ دیرهنگام")).await.unwrap()).contains("This chat ended"));
    assert!(matches!(press(&pool, 100, &format!("talk:{first}")).await.last(), Some(Reply::RelayText { chat_id: 200, text, .. }) if text.contains("پاسخ دیرهنگام")));
    say(&pool, 100, "/edit").await;
    assert!(say(&pool, 100, "پاسخ پروفایل").await.iter().all(|reply| !matches!(reply, Reply::RelayText { .. })));
    repo::clear_state(&pool, 100).await.unwrap();
    assert!(matches!(&say(&pool, 100, "سلام").await[..], [Reply::RelayText { chat_id: 200, .. }]));
    press(&pool, 100, "talk:mm").await;
    assert!(say(&pool, 100, "پیام برای مشاور").await.iter().all(|reply| !matches!(reply, Reply::RelayText { .. })));
    let inbox: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_telegram_messages WHERE profile_id='pa'").fetch_one(&pool).await.unwrap();
    assert!(inbox > 0);
    press(&pool, 100, "forget:y").await;
    let directory = tempfile::tempdir().unwrap();
    crate::mm::erase::erase_profile(&pool, &PhotoStore::new(directory.path()), "pa").await.unwrap();
    for table in ["mm_telegram_chat_targets", "mm_match_chat_deliveries"] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE chat_id=100")).fetch_one(&pool).await.unwrap();
        assert_eq!(count, 0);
    }
}

#[tokio::test]
async fn photo_write_retries_and_uses_a_photo_specific_message_on_persistent_contention() {
    let pool = test_pool().await;
    make_profile(&pool, "p1", &[]).await;
    link(&pool, "p1", 100).await;
    let api = ScriptApi::default();
    let context = ctx(900);
    sqlx::query("CREATE TRIGGER photo_lock BEFORE INSERT ON mm_profile_photos BEGIN SELECT RAISE(ABORT, 'database is locked'); END")
        .execute(&pool).await.unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sqlx::query("DROP TRIGGER photo_lock").execute(&pool).await.unwrap();
    };
    let mut first = photo(100, "retry-photo", Some("retry-test-album"));
    first.update_id = 701;
    let (result, ()) = tokio::join!(super::worker::process_update(&pool, &api, first.clone(), &context), release);
    result.unwrap();
    super::worker::process_update(&pool, &api, first, &context).await.unwrap();
    let mut second = photo(100, "second-photo", Some("retry-test-album"));
    second.update_id = 702;
    super::worker::process_update(&pool, &api, second, &context).await.unwrap();
    assert_eq!(photo_rows(&pool, "p1").await.len(), 2);
    assert_eq!(api.sent.lock().unwrap().len(), 1);
    sqlx::query("CREATE TRIGGER photo_lock BEFORE INSERT ON mm_profile_photos BEGIN SELECT RAISE(ABORT, 'database is locked'); END")
        .execute(&pool).await.unwrap();
    let mut failed = photo(100, "unsaved-photo", None);
    failed.update_id = 703;
    super::worker::process_update(&pool, &api, failed, &context).await.unwrap();
    assert_eq!(photo_rows(&pool, "p1").await.len(), 2);
    let replies = api.sent.lock().unwrap();
    assert_eq!(replies.len(), 2);
    assert!(replies[1].1.starts_with(super::render::photo_save_error(Locale::En)));
}
