//! Staff bot tests: a fake Telegram API, an in-memory database, and real updates through the engine.

use super::access::{Member, Role};
use super::engine::{handle_update, phase_one_tokens, MAX_CALLBACK_BYTES};
use super::{ReloadContext, StaffRuntime};
use crate::telegram::api::{BotInfo, FileInfo, TelegramApi, TgError};
use crate::telegram::types::{Keyboard, Reply, Update};
use crate::telegram::worker::Ctx;
use crate::mm::repository::MmRepository;
use crate::mm::match_repo::MatchRepo;
use async_trait::async_trait;
use matchmaking_core::autonomy::Actor;
use matchmaking_core::{can_record_outcome, can_record_responses, Locale, MatchStatus, Profile, Provenance, Value};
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
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    downloads: Mutex<usize>,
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
    async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError> {
        match self.files.lock().unwrap().get(file_id) {
            Some(bytes) => Ok(FileInfo { file_id: file_id.into(), file_path: format!("files/{file_id}"), file_size: Some(bytes.len() as i64) }),
            None => Err(TgError::BadRequest("none".into())),
        }
    }
    async fn download_file(&self, file: &FileInfo) -> Result<Vec<u8>, TgError> {
        *self.downloads.lock().unwrap() += 1;
        match self.files.lock().unwrap().get(&file.file_id) {
            Some(bytes) => Ok(bytes.clone()),
            None => Err(TgError::BadRequest("none".into())),
        }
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

// ------------------------------------------------------------------ document intake

fn runtime_with_intake(members: Vec<Member>, enabled: bool) -> (Arc<StaffRuntime>, Arc<FakeApi>) {
    let api = Arc::new(FakeApi::default());
    let mut config = crate::runtime::config::RuntimeConfig::default();
    config.intake.enabled = enabled;
    let reload = ReloadContext {
        config: Arc::new(Mutex::new(config)),
        config_path: None,
        token: None,
        env: BTreeMap::new(),
    };
    let rt = Arc::new(StaffRuntime::new(api.clone(), members, Some(reload)));
    (rt, api)
}

fn doc_msg(update_id: i64, chat: i64, file_id: &str, file_name: Option<&str>, mime: Option<&str>, size: Option<i64>) -> Update {
    let mut document = json!({"file_id": file_id, "file_unique_id": format!("uniq-{file_id}")});
    if let Some(name) = file_name {
        document["file_name"] = json!(name);
    }
    if let Some(mime) = mime {
        document["mime_type"] = json!(mime);
    }
    if let Some(size) = size {
        document["file_size"] = json!(size);
    }
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {
            "message_id": 10,
            "date": 1000,
            "from": {"id": chat, "is_bot": false},
            "chat": {"id": chat, "type": "private"},
            "document": document
        }
    }))
    .unwrap()
}

fn batch_receipts(replies: &[Reply]) -> Vec<(i64, String)> {
    replies
        .iter()
        .filter_map(|r| match r {
            Reply::BatchReceipt { chat_id, key_prefix, .. } => Some((*chat_id, key_prefix.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn batch_then_a_file_gives_one_summary_and_the_rows_carry_its_receipt() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    api.files.lock().unwrap().insert("f1".into(), b"Sara, 30\n---\nReza, 40".to_vec());

    let ask = handle_update(&pool, &msg(1, 1, "/batch"), &ctx).await.unwrap();
    assert!(texts(&ask).contains("Send a .txt or .json file"), "{}", texts(&ask));

    let replies = handle_update(&pool, &doc_msg(2, 1, "f1", Some("people.txt"), Some("text/plain"), Some(19)), &ctx).await.unwrap();
    let receipts = batch_receipts(&replies);
    assert_eq!(receipts.len(), 1, "one summary for the whole file");
    assert_eq!(receipts[0].1, "doc:uniq-f1:");

    // Deliver the summary the way the worker does, then check every row points at it.
    for reply in &replies {
        crate::telegram::worker::deliver_reply(&pool, api.as_ref(), reply, &ctx).await;
    }
    let ids: Vec<Option<i64>> = sqlx::query_scalar("SELECT receipt_message_id FROM mm_intake_queue ORDER BY source_key").fetch_all(&pool).await.unwrap();
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(|id| id.is_some() && id == &ids[0]), "every row in the batch shares the summary: {ids:?}");
}

#[tokio::test]
async fn a_file_sent_with_no_flow_open_is_batched() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    api.files.lock().unwrap().insert("f2".into(), br#"["Sara, 30", "Reza, 40"]"#.to_vec());

    let replies = handle_update(&pool, &doc_msg(1, 1, "f2", Some("people.json"), Some("application/json"), Some(20)), &ctx).await.unwrap();
    assert_eq!(batch_receipts(&replies).len(), 1);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_intake_queue").fetch_one(&pool).await.unwrap(), 2);
}

#[tokio::test]
async fn a_pdf_is_refused() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    api.files.lock().unwrap().insert("f3".into(), b"%PDF".to_vec());

    let replies = handle_update(&pool, &doc_msg(1, 1, "f3", Some("people.pdf"), Some("application/pdf"), Some(4)), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Only .txt or .json files"), "{}", texts(&replies));
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_intake_queue").fetch_one(&pool).await.unwrap(), 0);
    assert_eq!(*api.downloads.lock().unwrap(), 0, "a refused kind is never downloaded");
}

#[tokio::test]
async fn a_file_over_two_megabytes_is_refused_without_downloading() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(
        &pool,
        &doc_msg(1, 1, "f4", Some("big.txt"), Some("text/plain"), Some(crate::intake::document::MAX_DOCUMENT_BYTES as i64 + 1)),
        &ctx,
    )
    .await
    .unwrap();
    assert!(texts(&replies).contains("larger than 2 MB"), "{}", texts(&replies));
    assert_eq!(*api.downloads.lock().unwrap(), 0, "the declared size is checked before downloading");
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_intake_queue").fetch_one(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn batch_is_refused_when_intake_is_off() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], false);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(&pool, &msg(1, 1, "/batch"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Intake is disabled"), "{}", texts(&replies));
    let state = crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state);
    assert!(state.is_none(), "no flow is opened when intake is off");
}

#[tokio::test]
async fn a_matchmaker_can_use_batch() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![matchmaker(2)], true);
    let ctx = ctx_with(rt);
    english(&pool, 2).await;

    let replies = handle_update(&pool, &msg(1, 2, "/batch"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Send a .txt or .json file"), "{}", texts(&replies));
}

#[tokio::test]
async fn the_batch_audit_holds_no_text() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    api.files.lock().unwrap().insert("f5".into(), b"Sara, 30, secret phone +989121234567".to_vec());

    handle_update(&pool, &doc_msg(1, 1, "f5", Some("people.txt"), Some("text/plain"), Some(40)), &ctx).await.unwrap();
    let (action, entity, entity_id, detail): (String, String, String, Option<String>) =
        sqlx::query_as("SELECT action, entity, entity_id, detail FROM mm_audit_log WHERE action='staff_batch_upload'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(action, "staff_batch_upload");
    assert_eq!(entity, "intake");
    assert_eq!(entity_id, "uniq-f5");
    assert!(detail.is_none(), "the audit records the file id, never its contents");
}

#[tokio::test]
async fn an_image_document_with_no_flow_open_still_goes_to_photo_intake() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(&pool, &doc_msg(1, 1, "img", Some("photo.png"), Some("image/png"), Some(100)), &ctx).await.unwrap();
    assert!(batch_receipts(&replies).is_empty(), "an image is not a batch");
    assert!(replies.iter().any(|r| matches!(r, Reply::Receipt { .. })), "the image is collected as a photo: {replies:?}");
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

// ------------------------------------------------------------------ phase 4: matching, lifecycle and inbox

async fn rule_set(pool: &SqlitePool) -> String {
    MmRepository::create_rule_set(pool, &format!("rs-{}", uuid::Uuid::new_v4().simple()), "", &matchmaking_core::default_ruleset(), None)
        .await
        .unwrap()
}

async fn seed_person(pool: &SqlitePool, id: &str, name: &str) {
    seed_profile(
        pool,
        id,
        &[
            ("full_name", Value::Text(name.into()), Provenance::User),
            ("age", Value::Num(30.0), Provenance::User),
            ("city", Value::Text("Shiraz".into()), Provenance::User),
        ],
    )
    .await;
}

/// Link a profile the way the invite + consent path leaves it: consented, notifications on.
async fn link_profile(pool: &SqlitePool, profile_id: &str, chat: i64) {
    sqlx::query(
        "INSERT INTO mm_telegram_links (profile_id, chat_id, telegram_user_id, linked_at, consent_version, consented_at, notifications_enabled)
         VALUES (?, ?, ?, '2026-01-01T00:00:00Z', 4, '2026-01-01T00:00:00Z', 1)",
    )
    .bind(profile_id)
    .bind(chat)
    .bind(chat)
    .execute(pool)
    .await
    .unwrap();
}

fn card_json(eligible: bool, score: f64) -> serde_json::Value {
    json!({"eligible": eligible, "ranking_score": score, "overall": score, "confidence": 0.9, "dimensions": []})
}

async fn seed_match(pool: &SqlitePool, rule: &str, a: &str, b: &str, status: MatchStatus, card: serde_json::Value) -> String {
    MatchRepo::create(pool, a, b, None, rule, 1, None, None, status, &card).await.unwrap()
}

fn callbacks(replies: &[Reply]) -> Vec<String> {
    let mut out = Vec::new();
    for reply in replies {
        let keyboard = match reply {
            Reply::Send { keyboard: Some(kb), .. } => Some(kb),
            Reply::Menu { keyboard, .. } => Some(keyboard),
            Reply::Edit { keyboard: Some(kb), .. } => Some(kb),
            _ => None,
        };
        if let Some(keyboard) = keyboard {
            for row in keyboard {
                for button in row {
                    out.push(button.callback_data.clone());
                }
            }
        }
    }
    out
}

async fn handle_json(pool: &SqlitePool, token: &str) -> serde_json::Value {
    let raw: String = sqlx::query_scalar("SELECT target_id FROM mm_staff_handles WHERE token = ?")
        .bind(token)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// The transition targets offered by a rendered card, decoded from their handles.
async fn transition_targets(pool: &SqlitePool, replies: &[Reply]) -> Vec<MatchStatus> {
    let mut out = Vec::new();
    for data in callbacks(replies) {
        if let Some(token) = data.strip_prefix("mt:t:") {
            let target = handle_json(pool, token).await;
            if let Some(to) = target.get("to").and_then(|v| v.as_str()) {
                out.push(to.parse().unwrap());
            }
        }
    }
    out
}

async fn transition_token_to(pool: &SqlitePool, replies: &[Reply], to: &str) -> String {
    for data in callbacks(replies) {
        if let Some(token) = data.strip_prefix("mt:t:") {
            let target = handle_json(pool, token).await;
            if target.get("to").and_then(|v| v.as_str()) == Some(to) {
                return token.to_string();
            }
        }
    }
    panic!("no transition token to {to}");
}

fn all_statuses() -> Vec<MatchStatus> {
    vec![
        MatchStatus::Identified,
        MatchStatus::Recommended,
        MatchStatus::Reviewed,
        MatchStatus::Approved,
        MatchStatus::IntroductionProposed,
        MatchStatus::BothInterested,
        MatchStatus::ContactExchanged,
        MatchStatus::Conversation,
        MatchStatus::Meeting,
        MatchStatus::Feedback,
        MatchStatus::Closed,
        MatchStatus::Rejected,
        MatchStatus::Declined,
        MatchStatus::Stopped,
    ]
}

#[tokio::test]
async fn transition_buttons_match_the_state_machine() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    for (index, status) in all_statuses().into_iter().enumerate() {
        let a = format!("a{index}");
        let b = format!("b{index}");
        seed_person(&pool, &a, "A").await;
        seed_person(&pool, &b, "B").await;
        let id = seed_match(&pool, &rule, &a, &b, status, card_json(true, 70.0)).await;
        let replies = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
        let mut offered: Vec<&str> = transition_targets(&pool, &replies).await.iter().map(|s| s.as_str()).collect();
        let mut expected: Vec<&str> = status.allowed_next().iter().map(|s| s.as_str()).collect();
        offered.sort_unstable();
        expected.sort_unstable();
        assert_eq!(offered, expected, "status {status:?}");
    }
}

#[tokio::test]
async fn response_and_outcome_buttons_follow_the_lifecycle() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    for (index, status) in [
        MatchStatus::Approved,
        MatchStatus::IntroductionProposed,
        MatchStatus::BothInterested,
        MatchStatus::ContactExchanged,
    ]
    .into_iter()
    .enumerate()
    {
        let a = format!("ra{index}");
        let b = format!("rb{index}");
        seed_person(&pool, &a, "A").await;
        seed_person(&pool, &b, "B").await;
        let id = seed_match(&pool, &rule, &a, &b, status, card_json(true, 70.0)).await;
        let replies = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
        let data = callbacks(&replies);
        let has_responses = data.iter().any(|d| d.starts_with("mt:r:"));
        let has_outcomes = data.iter().any(|d| d.starts_with("mt:o:"));
        assert_eq!(has_responses, can_record_responses(status), "responses for {status:?}");
        assert_eq!(has_outcomes, can_record_outcome(status), "outcomes for {status:?}");
    }
}

#[tokio::test]
async fn a_stale_transition_tap_changes_nothing() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "pa", "Sara").await;
    seed_person(&pool, "pb", "Ali").await;
    let id = seed_match(&pool, &rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;
    let card = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
    let token = transition_token_to(&pool, &card, "rejected").await;

    // Someone moves the match on before the old card is tapped.
    sqlx::query("UPDATE mm_matches SET status = 'reviewed' WHERE id = ?").bind(&id).execute(&pool).await.unwrap();
    let replies = handle_update(&pool, &tap(2, 1, &format!("mt:t:{token}")), &ctx).await.unwrap();
    assert!(texts(&replies).contains(&crate::staff::render::stale_button(Locale::En)), "{}", texts(&replies));
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::Reviewed);
}

#[tokio::test]
async fn reject_and_override_require_reason_text_and_the_audit_holds_no_text() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;

    // A reject asks for a reason and never puts it in the audit log.
    seed_person(&pool, "ja", "Sara").await;
    seed_person(&pool, "jb", "Ali").await;
    let reject_id = seed_match(&pool, &rule, "ja", "jb", MatchStatus::Approved, card_json(true, 70.0)).await;
    let card = handle_update(&pool, &tap(1, 1, &format!("mt:open:{reject_id}")), &ctx).await.unwrap();
    let token = transition_token_to(&pool, &card, "rejected").await;
    let prompt = handle_update(&pool, &tap(2, 1, &format!("mt:t:{token}")), &ctx).await.unwrap();
    assert!(texts(&prompt).to_lowercase().contains("reason"), "{}", texts(&prompt));
    assert_eq!(MatchRepo::get(&pool, &reject_id).await.unwrap().unwrap().status, MatchStatus::Approved, "no move before a reason");
    handle_update(&pool, &msg(3, 1, "personal reasons"), &ctx).await.unwrap();
    assert_eq!(MatchRepo::get(&pool, &reject_id).await.unwrap().unwrap().status, MatchStatus::Rejected);
    let (detail,): (Option<String>,) =
        sqlx::query_as("SELECT detail FROM mm_audit_log WHERE action='staff_match_transition' AND entity_id=? ORDER BY id DESC LIMIT 1")
            .bind(&reject_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(detail.as_deref(), Some("approved->rejected"), "the audit keeps only the status pair");
    let (event_detail,): (Option<String>,) =
        sqlx::query_as("SELECT detail FROM mm_match_events WHERE match_id=? AND kind='status_changed' ORDER BY id DESC LIMIT 1")
            .bind(&reject_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event_detail.as_deref(), Some("personal reasons"), "free text stays in the match history");

    // An override needs at least three characters and is audited without the text.
    seed_person(&pool, "oa", "Mina").await;
    seed_person(&pool, "ob", "Reza").await;
    let override_id = seed_match(&pool, &rule, "oa", "ob", MatchStatus::Recommended, card_json(false, 10.0)).await;
    let card = handle_update(&pool, &tap(4, 1, &format!("mt:open:{override_id}")), &ctx).await.unwrap();
    let token = transition_token_to(&pool, &card, "approved").await;
    let prompt = handle_update(&pool, &tap(5, 1, &format!("mt:t:{token}")), &ctx).await.unwrap();
    assert!(texts(&prompt).to_lowercase().contains("override"), "{}", texts(&prompt));
    handle_update(&pool, &msg(6, 1, "ab"), &ctx).await.unwrap();
    assert_eq!(MatchRepo::get(&pool, &override_id).await.unwrap().unwrap().status, MatchStatus::Recommended, "a short reason is refused");
    handle_update(&pool, &msg(7, 1, "abc"), &ctx).await.unwrap();
    assert_eq!(MatchRepo::get(&pool, &override_id).await.unwrap().unwrap().status, MatchStatus::Approved);
    let (detail,): (Option<String>,) =
        sqlx::query_as("SELECT detail FROM mm_audit_log WHERE action='staff_match_transition' AND entity_id=? ORDER BY id DESC LIMIT 1")
            .bind(&override_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(detail.as_deref(), Some("recommended->approved (override)"));
}

#[tokio::test]
async fn undo_of_an_agent_transition_restores_the_previous_status() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "ua", "Sara").await;
    seed_person(&pool, "ub", "Ali").await;
    let id = seed_match(&pool, &rule, "ua", "ub", MatchStatus::Identified, card_json(true, 70.0)).await;
    MatchRepo::record_transition_as(&pool, Actor::agent_deterministic(), &id, MatchStatus::Identified, MatchStatus::Recommended, None, None, None)
        .await
        .unwrap();

    let card = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
    let undo = callbacks(&card).into_iter().find(|d| d.starts_with("mt:u:")).expect("undo button");
    handle_update(&pool, &tap(2, 1, &undo), &ctx).await.unwrap();
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::Identified);
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='staff_match_undo'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn find_matches_pages_from_the_cache_and_create_match_works() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let _rule = rule_set(&pool).await;
    seed_person(&pool, "target", "Sara").await;
    for i in 0..10 {
        seed_person(&pool, &format!("cand{i}"), &format!("Candidate {i}")).await;
    }

    let first = handle_update(&pool, &tap(1, 1, "fm:start:target"), &ctx).await.unwrap();
    let data = callbacks(&first);
    assert_eq!(data.iter().filter(|d| d.starts_with("fm:c:")).count(), 8, "eight rows per page");
    let next = data.iter().find(|d| d.starts_with("fm:p:")).cloned().expect("a next-page button");
    let second = handle_update(&pool, &tap(2, 1, &next), &ctx).await.unwrap();
    assert_eq!(callbacks(&second).iter().filter(|d| d.starts_with("fm:c:")).count(), 2, "the rest on page two");

    let create = data.iter().find(|d| d.starts_with("fm:c:")).cloned().unwrap();
    handle_update(&pool, &tap(3, 1, &create), &ctx).await.unwrap();
    let matches: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_matches").fetch_one(&pool).await.unwrap();
    assert_eq!(matches, 1);
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='staff_create_match'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn an_introduction_to_an_unlinked_side_is_held() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "pa", "Sara").await;
    seed_person(&pool, "pb", "Ali").await;
    link_profile(&pool, "pa", 100).await;
    let id = seed_match(&pool, &rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;
    let card = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
    let token = transition_token_to(&pool, &card, "introduction_proposed").await;

    let replies = handle_update(&pool, &tap(2, 1, &format!("mt:t:{token}")), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Held"), "{}", texts(&replies));
    assert_eq!(MatchRepo::get(&pool, &id).await.unwrap().unwrap().status, MatchStatus::Approved, "the move is refused");
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_invite_needed WHERE profile_id='pb' AND match_id=? AND resolved_at IS NULL")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(open, 1, "an invite-needed item is raised for the unlinked side");
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_staff_inbox_events WHERE kind='invite_needed'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events, 1, "an inbox event is queued");
    let outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE bot='candidate'").fetch_one(&pool).await.unwrap();
    assert_eq!(outbox, 0, "nothing is sent to either side");
}

#[tokio::test]
async fn create_invite_sends_an_ephemeral_link_the_sweeper_deletes() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "pa", "Sara").await;
    seed_person(&pool, "pb", "Ali").await;
    link_profile(&pool, "pa", 100).await;
    let id = seed_match(&pool, &rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;
    let card = handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap();
    let token = transition_token_to(&pool, &card, "introduction_proposed").await;
    handle_update(&pool, &tap(2, 1, &format!("mt:t:{token}")), &ctx).await.unwrap();
    let item: i64 = sqlx::query_scalar("SELECT id FROM mm_invite_needed WHERE profile_id='pb' AND resolved_at IS NULL")
        .fetch_one(&pool)
        .await
        .unwrap();

    let replies = handle_update(&pool, &tap(3, 1, &format!("ib:ci:{item}")), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::Ephemeral { .. })), "the invite is shown briefly: {replies:?}");
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='staff_invite_created'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audited, 1);

    for reply in &replies {
        crate::telegram::worker::deliver_reply(&pool, api.as_ref(), reply, &ctx).await;
    }
    sqlx::query("UPDATE mm_staff_ephemeral SET delete_after = '2000-01-01T00:00:00Z'").execute(&pool).await.unwrap();
    let removed = crate::staff::ephemeral::sweep(&pool, api.as_ref()).await.unwrap();
    assert!(removed >= 1);
    assert!(api.deleted.lock().unwrap().iter().any(|(chat, _)| *chat == 1));
}

#[tokio::test]
async fn a_reply_lands_in_the_candidate_outbox_and_messages() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;
    link_profile(&pool, "p1", 100).await;

    handle_update(&pool, &tap(1, 1, "ib:rep:p1"), &ctx).await.unwrap();
    let sent = handle_update(&pool, &msg(2, 1, "Hello from your matchmaker"), &ctx).await.unwrap();
    let outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE profile_id='p1' AND kind='staff_message'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(outbox, 1, "the reply is queued for delivery: {}", texts(&sent));
    let (direction, text): (String, String) =
        sqlx::query_as("SELECT direction, text FROM mm_telegram_messages WHERE profile_id='p1' ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(direction, "out");
    assert_eq!(text, "Hello from your matchmaker");
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='staff_inbox_reply'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn request_info_reaches_only_the_chosen_side() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    // p1 is missing the city field; p2 is a bystander.
    seed_profile(
        &pool,
        "p1",
        &[("full_name", Value::Text("Sara".into()), Provenance::User), ("age", Value::Num(30.0), Provenance::User)],
    )
    .await;
    seed_person(&pool, "p2", "Ali").await;
    link_profile(&pool, "p1", 100).await;
    link_profile(&pool, "p2", 200).await;

    let picker = handle_update(&pool, &tap(1, 1, "ib:ri:p1"), &ctx).await.unwrap();
    let field = callbacks(&picker).into_iter().find(|d| d.starts_with("ib:rif:")).expect("a field button");
    handle_update(&pool, &tap(2, 1, &field), &ctx).await.unwrap();
    let sent = handle_update(&pool, &msg(3, 1, "Please tell us your city"), &ctx).await.unwrap();

    let to_chosen: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE profile_id='p1' AND kind='request_info'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let to_other: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE profile_id='p2'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(to_chosen, 1, "the chosen side is asked: {}", texts(&sent));
    assert_eq!(to_other, 0, "the other side is never contacted");
}

#[tokio::test]
async fn every_new_callback_token_fits() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let _rule = rule_set(&pool).await;
    seed_person(&pool, "target", "Sara").await;
    for i in 0..3 {
        seed_person(&pool, &format!("cand{i}"), &format!("Candidate {i}")).await;
    }
    seed_person(&pool, "pa", "Mina").await;
    seed_person(&pool, "pb", "Reza").await;
    let id = seed_match(&pool, &_rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;

    let mut tokens = Vec::new();
    tokens.extend(callbacks(&handle_update(&pool, &tap(1, 1, &format!("mt:open:{id}")), &ctx).await.unwrap()));
    tokens.extend(callbacks(&handle_update(&pool, &tap(2, 1, "fm:start:target"), &ctx).await.unwrap()));
    tokens.extend(callbacks(&handle_update(&pool, &tap(3, 1, "ib:home"), &ctx).await.unwrap()));
    for token in tokens {
        assert!(token.len() <= crate::staff::engine::MAX_CALLBACK_BYTES, "too long: {token}");
    }
}

#[tokio::test]
async fn push_fan_out_reaches_every_member_once_without_message_text() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1), matchmaker(2)]);
    seed_person(&pool, "p1", "Sara").await;
    crate::telegram::repo::add_inbound_message(&pool, "p1", "my secret phone number", None).await.unwrap();

    assert_eq!(super::inbox::push_pending(&pool, rt.as_ref()).await, 1);
    let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM mm_outbox WHERE bot='staff'").fetch_all(&pool).await.unwrap();
    assert_eq!(texts.len(), 2, "one notice per member");
    assert!(texts.iter().all(|text| !text.contains("secret")), "message text never leaves the thread: {texts:?}");

    // A second unread message from the same profile does not push again.
    crate::telegram::repo::add_inbound_message(&pool, "p1", "a second message", None).await.unwrap();
    assert_eq!(super::inbox::push_pending(&pool, rt.as_ref()).await, 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE bot='staff'").fetch_one(&pool).await.unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
async fn consent_release_resolves_invites_and_enqueues_the_agent() {
    let pool = test_pool().await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "pa", "Sara").await;
    seed_person(&pool, "pb", "Ali").await;
    link_profile(&pool, "pa", 100).await;
    let id = seed_match(&pool, &rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;
    let row = MatchRepo::get(&pool, &id).await.unwrap().unwrap();
    crate::mm::invite::hold_for_invite(&pool, &row).await.unwrap();

    let released = crate::mm::invite::release(&pool, "pb").await.unwrap();
    assert_eq!(released, vec![id.clone()]);
    assert_eq!(crate::mm::invite::open_count(&pool).await.unwrap(), 0);
    let reasons: Vec<String> = sqlx::query_scalar("SELECT reason FROM mm_agent_work WHERE profile_id IN ('pa','pb') ORDER BY profile_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(reasons, vec!["registration".to_string(), "registration".to_string()], "both sides are woken");
}

#[tokio::test]
async fn duplicates_never_appear_in_find_matches_or_create_match() {
    let pool = test_pool().await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "target", "Sara").await;
    seed_person(&pool, "cand1", "Twin").await;
    seed_person(&pool, "cand2", "Other").await;
    crate::intake::repo::insert_flag(&pool, "target", "cand1", "phone").await.unwrap();

    let (candidates, _) = crate::mm::rules_commands::find_matches_with_total(&pool, "target", &rule, None, true).await.unwrap();
    assert!(candidates.iter().all(|c| c.summary.id != "cand1"), "a flagged duplicate is never a candidate");
    assert!(candidates.iter().any(|c| c.summary.id == "cand2"));

    let error = crate::mm::match_commands::create_match_as(&pool, "target", "cand1", &rule, Some("target"), Locale::En, Actor::Matchmaker)
        .await
        .unwrap_err();
    assert!(error.to_lowercase().contains("duplicate"), "{error}");
}

#[tokio::test]
async fn paging_across_thirty_matches_and_candidates() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let rule = rule_set(&pool).await;
    for i in 0..30 {
        let a = format!("ma{i}");
        let b = format!("mb{i}");
        seed_person(&pool, &a, "A").await;
        seed_person(&pool, &b, "B").await;
        seed_match(&pool, &rule, &a, &b, MatchStatus::Identified, card_json(true, 70.0)).await;
    }
    let (text, keyboard) = super::matches::list_screen(&pool, None, 0, Locale::En).await;
    assert_eq!(keyboard.iter().flatten().filter(|b| b.callback_data.starts_with("mt:open:")).count(), 8);
    assert!(text.contains("page 1/4"), "{text}");
    let (_, last) = super::matches::list_screen(&pool, None, 3, Locale::En).await;
    assert_eq!(last.iter().flatten().filter(|b| b.callback_data.starts_with("mt:open:")).count(), 6);

    // The match-seeding profiles are not candidates for this person.
    sqlx::query("UPDATE mm_profiles SET status = 'draft' WHERE id LIKE 'ma%' OR id LIKE 'mb%'").execute(&pool).await.unwrap();
    seed_person(&pool, "target", "Target").await;
    for i in 0..30 {
        seed_person(&pool, &format!("cand{i}"), &format!("Candidate {i}")).await;
    }
    let mut replies = handle_update(&pool, &tap(1, 1, "fm:start:target"), &ctx).await.unwrap();
    assert_eq!(callbacks(&replies).iter().filter(|d| d.starts_with("fm:c:")).count(), 8);
    for step in 2..=4 {
        let next = callbacks(&replies)
            .into_iter()
            .filter(|d| d.starts_with("fm:p:"))
            .max_by_key(|d| d.rsplit(':').next().and_then(|p| p.parse::<usize>().ok()).unwrap_or(0))
            .expect("a next page");
        replies = handle_update(&pool, &tap(step, 1, &next), &ctx).await.unwrap();
    }
    assert_eq!(callbacks(&replies).iter().filter(|d| d.starts_with("fm:c:")).count(), 6, "the last page holds the rest");
}

#[tokio::test]
#[ignore = "seeds 20,000 profiles; run in release to record the M14 timings"]
async fn scale_twenty_thousand_profiles() {
    let pool = test_pool().await;
    let rule = rule_set(&pool).await;
    let mut tx = pool.begin().await.unwrap();
    for i in 0..20_000 {
        let id = format!("s{i}");
        let mut profile = Profile::new(&id);
        profile.set("full_name", Value::Text(format!("Person {i}")), Provenance::User);
        profile.set("age", Value::Num(30.0), Provenance::User);
        profile.set("city", Value::Text("Shiraz".into()), Provenance::User);
        MmRepository::insert_profile(&mut *tx, &profile).await.unwrap();
    }
    tx.commit().await.unwrap();

    let started = std::time::Instant::now();
    let (candidates, _) = crate::mm::rules_commands::find_matches_with_total(&pool, "s0", &rule, Some(50), false).await.unwrap();
    let scoring = started.elapsed();
    let started = std::time::Instant::now();
    let _ = super::matches::list_screen(&pool, None, 0, Locale::En).await;
    let page = started.elapsed();
    eprintln!("scale: find_matches_with_total(20k) = {scoring:?}; staff matches page = {page:?}");
    assert!(!candidates.is_empty());
    assert!(scoring.as_secs_f64() < 10.0, "scoring took {scoring:?}");
    assert!(page.as_secs_f64() < 1.0, "a staff matches page took {page:?}");
}
