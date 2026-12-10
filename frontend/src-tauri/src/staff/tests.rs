//! Staff bot tests: a fake Telegram API, an in-memory database, and real updates through the engine.

use super::access::{Member, Role};
use super::engine::{handle_update, phase_one_tokens, MAX_CALLBACK_BYTES};
use super::{ReloadContext, StaffRuntime};
use crate::telegram::api::{BotInfo, FileInfo, TelegramApi, TgError};
use crate::telegram::types::{Keyboard, Reply, Update};
use crate::telegram::worker::Ctx;
use crate::mm::repository::MmRepository;
use async_trait::async_trait;
use matchmaking_core::{Locale, Profile, Provenance, Value};
use serde_json::json;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

async fn test_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

#[derive(Default)]
struct FakeApi {
    sent: Mutex<Vec<(i64, String)>>,
    edited: Mutex<Vec<(i64, i64, String)>>,
    commands: Mutex<Vec<(i64, Vec<(String, String)>)>>,
    cleared_default: Mutex<u32>,
    deleted: Mutex<Vec<(i64, i64)>>,
}

#[async_trait]
impl TelegramApi for FakeApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 7, username: "staff_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<Update>, TgError> {
        Ok(vec![])
    }
    async fn send_message(&self, chat_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<i64, TgError> {
        let mut sent = self.sent.lock().unwrap();
        sent.push((chat_id, html.to_string()));
        Ok(100 + sent.len() as i64)
    }
    async fn answer_callback(&self, _id: &str, _text: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, _k: Option<&Keyboard>) -> Result<(), TgError> {
        self.edited.lock().unwrap().push((chat_id, message_id, html.to_string()));
        Ok(())
    }
    async fn set_chat_commands(&self, chat_id: i64, commands: &[(&str, &str)]) -> Result<(), TgError> {
        self.commands
            .lock()
            .unwrap()
            .push((chat_id, commands.iter().map(|(c, d)| (c.to_string(), d.to_string())).collect()));
        Ok(())
    }
    async fn clear_default_commands(&self) -> Result<(), TgError> {
        *self.cleared_default.lock().unwrap() += 1;
        Ok(())
    }
    async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<(), TgError> {
        self.deleted.lock().unwrap().push((chat_id, message_id));
        Ok(())
    }
    async fn get_file(&self, _file_id: &str) -> Result<FileInfo, TgError> {
        Err(TgError::BadRequest("none".into()))
    }
    async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
        Err(TgError::BadRequest("none".into()))
    }
}

fn msg(update_id: i64, chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({"update_id": update_id, "message": {"message_id": 10, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"}, "text": text}})).unwrap()
}

fn group_msg(update_id: i64, chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({"update_id": update_id, "message": {"message_id": 10, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "group"}, "text": text}})).unwrap()
}

fn tap(update_id: i64, chat: i64, data: &str) -> Update {
    serde_json::from_value(json!({"update_id": update_id, "callback_query": {"id": "cb1", "from": {"id": chat, "is_bot": false}, "data": data,
        "message": {"message_id": 77, "chat": {"id": chat, "type": "private"}, "text": "x"}}})).unwrap()
}

fn texts(replies: &[Reply]) -> String {
    replies
        .iter()
        .filter_map(|r| match r {
            Reply::Send { text, .. } | Reply::Menu { text, .. } => Some(text.clone()),
            Reply::AnswerCallback { text: Some(t), .. } => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn runtime(members: Vec<Member>) -> (Arc<StaffRuntime>, Arc<FakeApi>) {
    let api = Arc::new(FakeApi::default());
    let rt = Arc::new(StaffRuntime::new(api.clone(), members, None));
    (rt, api)
}

fn ctx_with(staff: Arc<StaffRuntime>) -> Ctx {
    Ctx {
        status: Default::default(),
        admin_chat_id: 0,
        state: Default::default(),
        store: crate::mm::photo_repo::PhotoStore::new(std::env::temp_dir().join("mm_staff_test_photos")),
        bot: crate::telegram::repo::Bot::Staff,
        staff: Some(staff),
    }
}

fn owner(chat: i64) -> Member {
    Member { chat_id: chat, role: Role::Owner, name: Some("boss".into()) }
}
fn matchmaker(chat: i64) -> Member {
    Member { chat_id: chat, role: Role::Matchmaker, name: None }
}

#[tokio::test]
async fn an_unknown_private_chat_is_refused_once_an_hour_and_groups_get_nothing() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    let first = handle_update(&pool, &msg(1, 500, "/start"), &ctx).await.unwrap();
    assert!(texts(&first).contains("staff list"), "{}", texts(&first));
    let second = handle_update(&pool, &msg(2, 500, "/start"), &ctx).await.unwrap();
    assert!(second.is_empty(), "a repeat within the hour gets nothing");
    let group = handle_update(&pool, &group_msg(3, 500, "/start"), &ctx).await.unwrap();
    assert!(group.is_empty());
}

#[tokio::test]
async fn a_matchmaker_cannot_reach_ops_and_nothing_is_audited() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![matchmaker(2)]);
    let ctx = ctx_with(rt);
    let replies = handle_update(&pool, &msg(1, 2, "/ops"), &ctx).await.unwrap();
    // The default language is Persian, so the denial renders in Persian.
    let denied = crate::staff::render::not_permitted(Locale::Fa);
    assert!(texts(&replies).contains(&denied), "{}", texts(&replies));
    let reply = handle_update(&pool, &tap(2, 2, "ops:pause"), &ctx).await.unwrap();
    assert!(texts(&reply).contains(&denied), "{}", texts(&reply));
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log").fetch_one(&pool).await.unwrap();
    assert_eq!(audits, 0);
}

#[tokio::test]
async fn an_owner_pause_and_resume_are_audited_as_operator_with_the_staff_chat() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(9)]);
    let ctx = ctx_with(rt);
    handle_update(&pool, &tap(1, 9, "ops:pause"), &ctx).await.unwrap();
    handle_update(&pool, &tap(2, 9, "ops:resume"), &ctx).await.unwrap();
    let rows: Vec<(String, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT actor, action, staff_chat_id, detail FROM mm_audit_log ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, "operator");
    assert_eq!(rows[0].1, "agent_paused");
    assert_eq!(rows[0].2, 9);
    assert_eq!(rows[0].3.as_deref(), Some("staff_bot:manual"));
    assert_eq!(rows[1].1, "agent_resumed");
    assert_eq!(rows[1].3.as_deref(), Some("staff_bot"));
}

#[tokio::test]
async fn a_reload_adds_and_removes_members_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("matchwise.toml");
    std::fs::write(&path, "[server]\ndata_dir = \"/tmp/mm-reload\"\n[ai]\nprovider=\"none\"\nbase_url=\"http://127.0.0.1:1\"\n").unwrap();
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    let mut env = BTreeMap::new();
    env.insert("MATCHWISE_STAFF_TOKEN".to_string(), "123456789:AAH6yq3nb2gS9l0vXW1pQ7rT4uY8zK".to_string());
    let cfg = crate::runtime::config::RuntimeConfig::default();
    let reload = ReloadContext {
        config: Arc::new(Mutex::new(cfg)),
        config_path: Some(path.clone() as PathBuf),
        token: None,
        env,
    };
    let rt = Arc::new(StaffRuntime::new(api.clone(), vec![owner(1)], Some(reload)));
    let ctx = ctx_with(rt.clone());
    // Render the reload confirmation in English for a stable assertion.
    crate::staff::state::set_locale(&pool, 1, Locale::En).await.unwrap();

    // A member added by reload becomes reachable immediately.
    std::fs::write(
        &path,
        "[server]\ndata_dir = \"/tmp/mm-reload\"\n[ai]\nprovider=\"none\"\nbase_url=\"http://127.0.0.1:1\"\n[[staff.members]]\nchat_id = 1\nrole = \"owner\"\n[[staff.members]]\nchat_id = 5\nrole = \"matchmaker\"\n",
    )
    .unwrap();
    let reply = handle_update(&pool, &msg(1, 1, "/ops reload"), &ctx).await.unwrap();
    assert!(texts(&reply).contains("Reloaded"), "{}", texts(&reply));
    assert_eq!(rt.role_of(5), Some(Role::Matchmaker));
    // Scoped commands were re-pushed and the default scope cleared.
    assert!(*api.cleared_default.lock().unwrap() >= 1);
    assert!(api.commands.lock().unwrap().iter().any(|(chat, _)| *chat == 5));

    // A member removed by reload is refused.
    std::fs::write(
        &path,
        "[server]\ndata_dir = \"/tmp/mm-reload\"\n[ai]\nprovider=\"none\"\nbase_url=\"http://127.0.0.1:1\"\n[[staff.members]]\nchat_id = 1\nrole = \"owner\"\n",
    )
    .unwrap();
    handle_update(&pool, &msg(2, 1, "/ops reload"), &ctx).await.unwrap();
    assert_eq!(rt.role_of(5), None);
    let refused = handle_update(&pool, &msg(3, 5, "/start"), &ctx).await.unwrap();
    assert!(texts(&refused).contains("staff list"), "{}", texts(&refused));
}

#[tokio::test]
async fn the_home_menu_edits_in_place_and_callback_data_fits() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(3)]);
    let ctx = ctx_with(rt);
    // Pre-seed a known menu message id.
    crate::staff::state::set_menu_message(&pool, 3, 55).await.unwrap();
    let replies = handle_update(&pool, &msg(1, 3, "/menu"), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::Menu { message_id: Some(55), .. })), "{replies:?}");
    for token in phase_one_tokens() {
        assert!(token.len() <= MAX_CALLBACK_BYTES, "too long: {token}");
    }
}

#[tokio::test]
async fn language_setting_survives_a_restart() {
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    {
        let rt = Arc::new(StaffRuntime::new(api.clone(), vec![owner(1)], None));
        let ctx = ctx_with(rt);
        handle_update(&pool, &tap(1, 1, "lang:set:en"), &ctx).await.unwrap();
    }
    let rt = Arc::new(StaffRuntime::new(api.clone(), vec![owner(1)], None));
    let ctx = ctx_with(rt);
    let replies = handle_update(&pool, &msg(2, 1, "/start"), &ctx).await.unwrap();
    // The home menu is rendered in English after the restart.
    assert!(texts(&replies).contains("Matchwise staff"), "{}", texts(&replies));
}

#[tokio::test]
async fn make_profile_helper_compiles() {
    // Keep the Profile import meaningful for the harness.
    let _ = Profile::new("p1");
    let _ = Locale::Fa;
}

// ------------------------------------------------------------------ oversight

async fn seed_profile(pool: &SqlitePool, id: &str, fields: &[(&str, Value, Provenance)]) {
    let mut profile = Profile::new(id);
    for (key, value, source) in fields {
        profile.set(key, value.clone(), *source);
    }
    MmRepository::insert_profile(pool, &profile).await.unwrap();
}

fn find_button(replies: &[Reply], prefix: &str) -> Option<String> {
    for reply in replies {
        if let Reply::Send { keyboard: Some(kb), .. } = reply {
            for row in kb {
                for b in row {
                    if b.callback_data.starts_with(prefix) {
                        return Some(b.callback_data.clone());
                    }
                }
            }
        }
    }
    None
}

async fn english(pool: &SqlitePool, chat: i64) {
    crate::staff::state::set_locale(pool, chat, Locale::En).await.unwrap();
}

#[tokio::test]
async fn a_sensitive_value_is_masked_in_the_card_html() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(
        &pool,
        "p1",
        &[("full_name", Value::Text("Sara".into()), Provenance::User), ("phone", Value::Text("+989121234567".into()), Provenance::User)],
    )
    .await;

    let replies = handle_update(&pool, &tap(1, 1, "pr:open:p1"), &ctx).await.unwrap();
    let text = texts(&replies);
    assert!(text.contains("Sara"), "the name is shown: {text}");
    assert!(!text.contains("989121234567"), "the phone must never appear: {text}");
    assert!(text.contains("•••"), "the value is masked: {text}");
    assert!(find_button(&replies, "pr:rev:").is_some(), "a reveal button is offered");
    assert!(find_button(&replies, "pr:pv:").is_some(), "a photo-view button is offered");
}

#[tokio::test]
async fn find_pagination_keeps_the_search_query() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    for i in 0..9 {
        seed_profile(&pool, &format!("p{i}"), &[("full_name", Value::Text(format!("Sara {i}")), Provenance::User)]).await;
    }

    let first = handle_update(&pool, &msg(1, 1, "/find Sara"), &ctx).await.unwrap();
    let next = find_button(&first, "pr:find:").expect("a next-page button");
    let second = handle_update(&pool, &tap(2, 1, &next), &ctx).await.unwrap();
    // A page tap edits the message in place, so read the text out of `Edit` too.
    let text: String = second
        .iter()
        .filter_map(|r| match r {
            Reply::Edit { text, .. } | Reply::Send { text, .. } => Some(text.clone()),
            Reply::AnswerCallback { text: Some(t), .. } => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Sara"), "the page tap kept the search: {text}");
    assert!(text.contains("page 2/2"), "{text}");
}

#[tokio::test]
async fn a_duplicate_offers_archiving_either_side() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[]).await;
    seed_profile(&pool, "p2", &[]).await;
    crate::intake::repo::insert_flag(&pool, "p1", "p2", "phone").await.unwrap();

    let replies = handle_update(&pool, &tap(1, 1, "intake:dups"), &ctx).await.unwrap();
    assert!(find_button(&replies, "intake:dup:1:a").is_some(), "archive the other side");
    assert!(find_button(&replies, "intake:dup:1:t").is_some(), "archive this side");
}

#[tokio::test]
async fn a_reveal_is_audited_by_field_name_only() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[("phone", Value::Text("+989121234567".into()), Provenance::User)]).await;

    let card = handle_update(&pool, &tap(1, 1, "pr:open:p1"), &ctx).await.unwrap();
    let reveal = find_button(&card, "pr:rev:").expect("reveal button");
    let replies = handle_update(&pool, &tap(2, 1, &reveal), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::Ephemeral { .. })), "the reveal is a short-lived message");

    let (action, detail): (String, Option<String>) =
        sqlx::query_as("SELECT action, detail FROM mm_audit_log WHERE action='staff_reveal'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(action, "staff_reveal");
    assert_eq!(detail.as_deref(), Some("phone"), "only the field name is recorded");
}

#[tokio::test]
async fn an_expired_reveal_is_deleted_at_startup() {
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    // A reveal recorded before a restart, already past its delay.
    sqlx::query("INSERT INTO mm_staff_ephemeral (chat_id, message_id, delete_after) VALUES (1, 4242, '2000-01-01T00:00:00Z')")
        .execute(&pool)
        .await
        .unwrap();
    let removed = crate::staff::ephemeral::sweep(&pool, api.as_ref()).await.unwrap();
    assert_eq!(removed, 1);
    assert_eq!(api.deleted.lock().unwrap().as_slice(), &[(1, 4242)]);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_staff_ephemeral").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_staff_edit_is_stored_as_matchmaker_and_audited() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[("city", Value::Text("Shiraz".into()), Provenance::User)]).await;

    let picker = handle_update(&pool, &tap(1, 1, "pr:edit:p1"), &ctx).await.unwrap();
    let field_button = find_button(&picker, "pr:ef:").expect("a field button");
    handle_update(&pool, &tap(2, 1, &field_button), &ctx).await.unwrap();
    handle_update(&pool, &msg(3, 1, "Tehran"), &ctx).await.unwrap();

    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    let entry = stored.profile.fields.get("city").unwrap();
    assert_eq!(entry.value, Value::Text("Tehran".into()));
    assert_eq!(entry.source, Provenance::Matchmaker, "a staff edit is matchmaker provenance");
    let (action, detail): (String, Option<String>) =
        sqlx::query_as("SELECT action, detail FROM mm_audit_log WHERE action='staff_edit_field'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(action, "staff_edit_field");
    assert_eq!(detail.as_deref(), Some("city"));
}

async fn seed_suggestion(pool: &SqlitePool, profile_id: &str, field: &str, value: Value) -> i64 {
    let run = crate::ai::repo::insert_run(pool, Some(profile_id), None, "extract", "rules", "rules", false, "h", None, &json!({}))
        .await
        .unwrap();
    crate::ai::repo::insert_suggestion(pool, profile_id, run, "field", field, &json!(value), "e", 0.4, false, "m", "ai")
        .await
        .unwrap()
}

#[tokio::test]
async fn a_leftover_suggestion_can_be_verified() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[]).await;
    let id = seed_suggestion(&pool, "p1", "city", Value::Text("Tehran".into())).await;

    handle_update(&pool, &tap(1, 1, &format!("pr:sugv:{id}")), &ctx).await.unwrap();
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.fields.get("city").unwrap().source, Provenance::Matchmaker, "verify takes responsibility");
}

#[tokio::test]
async fn a_leftover_suggestion_can_be_edited_and_accepted() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[]).await;
    let id = seed_suggestion(&pool, "p1", "city", Value::Text("Tehran".into())).await;

    handle_update(&pool, &tap(1, 1, &format!("pr:suge:{id}")), &ctx).await.unwrap();
    handle_update(&pool, &msg(2, 1, "Shiraz"), &ctx).await.unwrap();
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.fields.get("city").unwrap().value, Value::Text("Shiraz".into()));
    assert_eq!(stored.profile.fields.get("city").unwrap().source, Provenance::Matchmaker);
}

#[tokio::test]
async fn a_photo_view_is_audited() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[]).await;
    sqlx::query(
        "INSERT INTO mm_profile_photos (id, profile_id, mime, size_bytes, position, status, created_at)
         VALUES ('ph1', 'p1', 'image/jpeg', 10, 0, 'ready', '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let replies = handle_update(&pool, &tap(1, 1, "pr:pv:p1"), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::SendPhotos { photo_ids, .. } if photo_ids == &vec!["ph1".to_string()])));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='staff_photo_view'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}
