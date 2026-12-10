//! Staff bot tests: a fake Telegram API, an in-memory database, and real updates through the engine.

use super::access::{Member, Role};
use super::engine::{handle_update, phase_one_tokens, MAX_CALLBACK_BYTES};
use super::{ReloadContext, StaffRuntime};
use crate::telegram::api::{BotInfo, FileInfo, TelegramApi, TgError};
use crate::telegram::types::{Keyboard, Reply, Update};
use crate::telegram::worker::Ctx;
use async_trait::async_trait;
use matchmaking_core::{Locale, Profile};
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
