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
    removed_keyboards: Mutex<Vec<i64>>,
    reply_keyboards: Mutex<Vec<crate::telegram::types::ReplyKeyboardMarkup>>,
    sent: Mutex<Vec<(i64, String)>>,
    edited: Mutex<Vec<(i64, i64, String)>>,
    commands: Mutex<Vec<(i64, Vec<(String, String)>)>>,
    cleared_default: Mutex<u32>,
    deleted: Mutex<Vec<(i64, i64)>>,
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    downloads: Mutex<usize>,
    fail_edits: Mutex<bool>,
    /// When set, `download_file` sleeps this long so a job can be observed "running".
    download_delay: Mutex<Option<std::time::Duration>>,
}

#[async_trait]
impl TelegramApi for FakeApi {
    async fn send_remove_keyboard(&self, chat_id: i64, html: &str) -> Result<i64, TgError> {
        self.removed_keyboards.lock().unwrap().push(chat_id);
        self.send_message(chat_id, html, None).await
    }
    async fn send_reply_keyboard(&self, _chat_id: i64, _html: &str, markup: &crate::telegram::types::ReplyKeyboardMarkup) -> Result<i64, TgError> {
        self.reply_keyboards.lock().unwrap().push(markup.clone());
        Ok(1)
    }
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
        if *self.fail_edits.lock().unwrap() {
            return Err(TgError::BadRequest("message to edit not found".into()));
        }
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
        let delay = *self.download_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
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
            Reply::Send { text, .. } | Reply::Menu { text, .. } | Reply::RemoveKeyboard { text, .. } => Some(text.clone()),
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
        jobs: None,
        pump: None,
    }
}

fn owner(chat: i64) -> Member {
    Member { chat_id: chat, role: Role::Owner, name: Some("boss".into()) }
}
fn matchmaker(chat: i64) -> Member {
    Member { chat_id: chat, role: Role::Matchmaker, name: None }
}

#[tokio::test]
async fn bottom_menu_bypasses_staff_flow_and_refreshes_after_demotion() {
    let pool = test_pool().await;
    let (runtime, api) = runtime(vec![owner(1)]);
    let context = ctx_with(runtime.clone());
    english(&pool, 1).await;
    for flow in ["profile_edit", "inbox_reply", "inbox_request_info", "match_note", "batch_upload"] {
        crate::staff::state::set_state(&pool, 1, Some(&json!({"flow": flow}))).await.unwrap();
        let replies = handle_update(&pool, &msg(1, 1, "پروفایل‌ها"), &context).await.unwrap();
        assert!(find_button(&replies, "home:back").is_none(), "{flow}");
        assert!(crate::staff::state::get(&pool, 1).await.unwrap().unwrap().state.is_none(), "{flow}");
    }
    crate::telegram::worker::process_update(&pool, api.as_ref(), msg(2, 1, "/menu"), &context).await.unwrap();
    runtime.replace_members(vec![matchmaker(1)]);
    crate::telegram::worker::process_update(&pool, api.as_ref(), msg(3, 1, "Ops"), &context).await.unwrap();
    let keyboards = api.reply_keyboards.lock().unwrap();
    assert_eq!(keyboards.len(), 2);
    assert_eq!(keyboards[0].keyboard.iter().flatten().count(), 7);
    assert_eq!(keyboards[1].keyboard.iter().flatten().count(), 5);
    assert!(api.sent.lock().unwrap().iter().any(|(_, text)| text == &super::render::not_permitted(Locale::En)));
}

#[tokio::test]
async fn bottom_menu_revoked_staff_loses_keyboard_on_an_inline_tap() {
    let pool = test_pool().await;
    let (runtime, api) = runtime(vec![owner(1)]);
    let context = ctx_with(runtime.clone());
    crate::telegram::worker::process_update(&pool, api.as_ref(), msg(1, 1, "/menu"), &context).await.unwrap();
    runtime.replace_members(vec![]);
    for id in [2, 3] {
        crate::telegram::worker::process_update(&pool, api.as_ref(), tap(id, 1, "home:open:profiles"), &context).await.unwrap();
    }
    assert_eq!(*api.removed_keyboards.lock().unwrap(), [1]);
    assert!(api.commands.lock().unwrap().last().unwrap().1.is_empty());
    assert!(api.edited.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bottom_menu_each_staff_destination_opens_a_fresh_screen() {
    let pool = test_pool().await;
    let (runtime, _) = runtime(vec![owner(1)]);
    let context = ctx_with(runtime);
    english(&pool, 1).await;
    for (entry, heading) in super::menu::ENTRIES.iter().zip([
        "Profiles", "Intake", "Matches", "Inbox", "Agent", "Settings", "Operation",
    ]) {
        for label in [entry.en, entry.fa] {
            let replies = handle_update(&pool, &msg(1, 1, label), &context).await.unwrap();
            assert!(texts(&replies).contains(heading), "{label}: {replies:?}");
            assert!(!replies.iter().any(|reply| matches!(reply, Reply::Menu { message_id: Some(_), .. } | Reply::Edit { .. })));
            assert!(find_button(&replies, "home:back").is_none(), "{label}");
        }
    }
}

#[tokio::test]
async fn identity_review_detail_shows_safe_context_and_opaque_ids() {
    let pool = test_pool().await;
    let (runtime, _) = runtime(vec![owner(1)]);
    let ctx = ctx_with(runtime);
    let mut profile = Profile::new("opaque-id");
    profile.set("full_name", Value::Text("Private Name".into()), Provenance::User);
    profile.set("phone", Value::Text("+989121234567".into()), Provenance::User);
    crate::mm::repository::MmRepository::insert_profile(&pool, &profile).await.unwrap();
    sqlx::query("INSERT INTO mm_onboarding_sessions (chat_id, telegram_user_id, state, challenge,
        candidate_profile_ids, review_reason, match_type, created_at, updated_at)
        VALUES (100, 100, 'review', 'test', ?, 'Username alone', 'Telegram username', datetime('now'), datetime('now'))")
        .bind(r#"["opaque-id"]"#).execute(&pool).await.unwrap();
    let replies = handle_update(&pool, &tap(1, 1, "ib:id:100"), &ctx).await.unwrap();
    let rendered = format!("{replies:?}");
    assert!(rendered.contains("opaque-i"));
    assert!(rendered.contains("فقط نام کاربری مطابقت دارد") && rendered.contains("نام کاربری تلگرام"));
    assert!(!rendered.contains("Private Name") && !rendered.contains("+989121234567"));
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
    assert!(reply.iter().any(|reply| matches!(reply, Reply::Menu { keyboard, .. }
        if keyboard.iter().flatten().any(|button| button.callback_data == "home:back" && button.text == "بازگشت"))));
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
    let reload = ReloadContext::new(Arc::new(Mutex::new(cfg)), Some(path.clone() as PathBuf), None, env);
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
async fn phase_zero_staff_reply_invariants() {
    use crate::telegram::tests::assert_reply_payloads;

    let pool = test_pool().await;
    let (runtime, _) = runtime(vec![owner(1)]);
    let ctx = ctx_with(runtime);
    let profile = uuid::Uuid::new_v4().to_string();
    seed_profile(&pool, &profile, &[]).await;
    let open = format!("pr:open:{profile}");
    let edit = format!("pr:edit:{profile}");
    for (index, (chat, data)) in [
        (1, open.as_str()),
        (1, edit.as_str()),
        (1, "unknown"),
        (2, open.as_str()),
    ].into_iter().enumerate() {
        let update = tap(index as i64, chat, data);
        let replies = handle_update(&pool, &update, &ctx).await.unwrap();
        assert_reply_payloads(&replies);
        let answers: Vec<_> = replies.iter().filter_map(|reply| match reply {
            Reply::AnswerCallback { id, .. } => Some(id.as_str()),
            _ => None,
        }).collect();
        assert_eq!(answers, ["cb1"], "{chat}: {data}");
    }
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
async fn a_deleted_menu_message_falls_back_to_a_fresh_menu() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(3)]);
    let ctx = ctx_with(rt);
    crate::staff::state::set_menu_message(&pool, 3, 55).await.unwrap();
    *api.fail_edits.lock().unwrap() = true;

    let reply = Reply::Menu { chat_id: 3, message_id: Some(55), text: "menu".into(), keyboard: vec![] };
    crate::telegram::worker::deliver_reply(&pool, api.as_ref(), &reply, &ctx).await;

    assert_eq!(api.sent.lock().unwrap().len(), 1, "a fresh menu is sent when the stored one is gone");
    let stored = crate::staff::state::get(&pool, 3).await.unwrap().unwrap();
    assert_eq!(stored.menu_message_id, Some(101), "the new message id is remembered");
}

#[tokio::test]
async fn tapping_profiles_from_the_home_menu_opens_the_list() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;

    let replies = handle_update(&pool, &tap(1, 1, "home:open:profiles"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Profiles"), "{}", texts(&replies));
    assert!(callbacks(&replies).iter().any(|data| data == "pr:open:p1"), "{:?}", callbacks(&replies));

    // With no profiles at all the screen still answers instead of staying silent.
    let empty = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&empty, 1).await;
    let replies = handle_update(&empty, &tap(1, 1, "home:open:profiles"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Profiles"), "{}", texts(&replies));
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
        if let Reply::Send { keyboard: Some(kb), .. } | Reply::Menu { keyboard: kb, .. } = reply {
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

/// A 1×1 PNG, enough for `infer` to recognise an image.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00,
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00,
    0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01,
    0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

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

#[tokio::test]
async fn the_field_prompt_offers_one_cancel_and_no_skip() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[("city", Value::Text("Shiraz".into()), Provenance::User)]).await;

    let picker = handle_update(&pool, &tap(1, 1, "pr:edit:p1"), &ctx).await.unwrap();
    let field_button = find_button(&picker, "pr:ef:").expect("a field button");
    let prompt = handle_update(&pool, &tap(2, 1, &field_button), &ctx).await.unwrap();
    assert!(find_button(&prompt, "flow:cancel").is_some(), "the edit prompt offers Cancel");
    assert!(find_button(&prompt, "pf:skip").is_none(), "the duplicate skip button is gone: {prompt:?}");
    let labels = prompt
        .iter()
        .filter_map(|r| match r {
            Reply::Send { keyboard: Some(kb), .. } | Reply::Menu { keyboard: kb, .. } => Some(kb.iter().flatten().map(|b| b.text.clone()).collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert!(labels.iter().any(|l| l == "✖ Cancel, keep current value"), "{labels:?}");
}

#[tokio::test]
async fn cancelling_a_field_edit_returns_the_card_and_keeps_the_value() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[("city", Value::Text("Shiraz".into()), Provenance::User)]).await;

    let picker = handle_update(&pool, &tap(1, 1, "pr:edit:p1"), &ctx).await.unwrap();
    let field_button = find_button(&picker, "pr:ef:").expect("a field button");
    handle_update(&pool, &tap(2, 1, &field_button), &ctx).await.unwrap();
    let cancelled = handle_update(&pool, &tap(3, 1, "flow:cancel"), &ctx).await.unwrap();
    let text = texts(&cancelled);
    assert!(text.contains("Cancelled; nothing changed."), "{text}");
    assert!(text.contains("Shiraz"), "the card follows the toast: {text}");
    assert!(crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).is_none());
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert_eq!(stored.profile.fields.get("city").unwrap().value, Value::Text("Shiraz".into()));
}

#[tokio::test]
async fn a_duplicate_photo_is_not_reported_as_added_and_the_flow_stays_open() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    crate::staff::state::set_locale(&pool, 1, Locale::Fa).await.unwrap();
    seed_profile(&pool, "pdup", &[("full_name", Value::Text("Sara".into()), Provenance::User)]).await;
    api.files.lock().unwrap().insert("dup".into(), PNG.to_vec());

    handle_update(&pool, &tap(1, 1, "pr:pha:pdup"), &ctx).await.unwrap();
    let first = handle_update(&pool, &routed_photo(2, 10, 1, "dup"), &ctx).await.unwrap();
    assert!(texts(&first).contains("افزوده شد"), "the first photo is added: {}", texts(&first));
    let second = handle_update(&pool, &routed_photo(3, 11, 1, "dup"), &ctx).await.unwrap();
    let text = texts(&second);
    assert!(text.contains("ذخیره نشد"), "the duplicate is refused: {text}");
    assert!(!text.contains("افزوده شد"), "nothing claims success: {text}");
    assert!(find_button(&second, "flow:cancel").is_some(), "the prompt stays actionable");
    assert_eq!(
        crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).and_then(|s| s.get("flow").and_then(|f| f.as_str().map(String::from))).as_deref(),
        Some("profile_photo_add"),
        "the flow stays open for the rest of an album"
    );
    let photos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profile_photos WHERE profile_id='pdup'").fetch_one(&pool).await.unwrap();
    assert_eq!(photos, 1);
}

#[tokio::test]
async fn two_album_photos_are_both_attached_and_done_clears_the_flow() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "padd", &[("full_name", Value::Text("Sara".into()), Provenance::User)]).await;
    let mut second = PNG.to_vec();
    second.push(0);
    api.files.lock().unwrap().insert("img1".into(), PNG.to_vec());
    api.files.lock().unwrap().insert("img2".into(), second);

    handle_update(&pool, &tap(1, 1, "pr:pha:padd"), &ctx).await.unwrap();
    handle_update(&pool, &routed_photo(2, 10, 1, "img1"), &ctx).await.unwrap();
    handle_update(&pool, &routed_photo(3, 11, 1, "img2"), &ctx).await.unwrap();

    let photos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profile_photos WHERE profile_id='padd'").fetch_one(&pool).await.unwrap();
    assert_eq!(photos, 2, "both album photos are attached");
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue").fetch_one(&pool).await.unwrap();
    assert_eq!(queued, 0, "nothing falls through to intake");

    let done = handle_update(&pool, &tap(4, 1, "pr:phx:padd"), &ctx).await.unwrap();
    assert!(texts(&done).contains("Photos</b> (2)"), "the photo list is shown: {}", texts(&done));
    assert!(crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).is_none(), "Done clears the flow");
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
    let reload = ReloadContext::new(Arc::new(Mutex::new(config)), None, None, BTreeMap::new());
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
async fn a_batch_cancel_button_stops_only_the_queued_rows() {
    let pool = test_pool().await;
    let (rt, api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    api.files.lock().unwrap().insert("f6".into(), br#"["Sara, 30", "Reza, 40", "Mina, 28"]"#.to_vec());
    let replies = handle_update(&pool, &doc_msg(1, 1, "f6", Some("people.json"), Some("application/json"), Some(40)), &ctx).await.unwrap();
    let (_, prefix) = batch_receipts(&replies).into_iter().next().expect("a batch summary");
    // one row is already being processed; the rest are still queued
    sqlx::query("UPDATE mm_intake_queue SET status='processing' WHERE source_key=?")
        .bind(format!("{prefix}1"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES ('btok','batch_cancel',?,1,'2026-01-01T00:00:00Z')")
        .bind(&prefix)
        .execute(&pool)
        .await
        .unwrap();

    let replies = handle_update(&pool, &tap(2, 1, "in:bcx:btok"), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::AnswerCallback { .. })), "the press is answered: {replies:?}");
    assert!(replies.iter().any(|r| matches!(r, Reply::Edit { .. })), "the summary is edited in place: {replies:?}");
    let cancelled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue WHERE status='cancelled'").fetch_one(&pool).await.unwrap();
    assert_eq!(cancelled, 2, "only the queued rows are cancelled");
    let processing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue WHERE status='processing'").fetch_one(&pool).await.unwrap();
    assert_eq!(processing, 1, "a row already processing finishes normally");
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
            ("gender", Value::Text(if id.ends_with('b') || id.starts_with("cand") || name == "B" { "male" } else { "female" }.into()), Provenance::User),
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
async fn staff_search_explains_missing_gender_in_persian() {
    let pool = test_pool().await;
    seed_profile(&pool, "target", &[]).await;
    let rule = rule_set(&pool).await;
    let replies = super::find_matches::run(&pool, "target", &rule, 1, Locale::Fa).await;
    assert!(replies.iter().any(|reply| matches!(reply, Reply::Send { text, .. } if text == "ابتدا جنسیت این فرد را تعیین کنید.")));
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
async fn the_invite_link_uses_the_candidate_bot_whatever_started_first() {
    let pool = test_pool().await;
    seed_person(&pool, "p1", "Sara").await;
    for (started, candidate, staff) in [
        ([crate::telegram::repo::Bot::Candidate, crate::telegram::repo::Bot::Staff], "candidate_one", "staff_one"),
        ([crate::telegram::repo::Bot::Staff, crate::telegram::repo::Bot::Candidate], "candidate_two", "staff_two"),
    ] {
        for bot in started {
            let username = if bot == crate::telegram::repo::Bot::Candidate { candidate } else { staff };
            let key = crate::telegram::worker::username_meta_key(bot);
            crate::telegram::repo::set_meta(&pool, key, username).await.unwrap();
        }
        assert_eq!(
            crate::telegram::repo::get_meta(&pool, "telegram_bot_username").await.unwrap().as_deref(),
            Some(candidate)
        );
        assert_eq!(
            crate::telegram::repo::get_meta(&pool, "telegram_staff_bot_username").await.unwrap().as_deref(),
            Some(staff)
        );
        let replies = super::inbox::invite_message(&pool, "p1", 1, Locale::En).await;
        let text = replies
            .iter()
            .find_map(|r| match r {
                Reply::Ephemeral { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("an invite is shown");
        assert!(text.contains(&format!("https://t.me/{candidate}?start=")), "{text}");
        assert!(!text.contains(staff), "the staff bot is never the link target: {text}");
        assert!(text.contains("deleted after 10 minutes"), "{text}");
    }
}

#[tokio::test]
async fn an_invite_without_a_candidate_username_shows_start_and_a_note() {
    let pool = test_pool().await;
    seed_person(&pool, "p1", "Sara").await;
    let replies = super::inbox::invite_message(&pool, "p1", 1, Locale::En).await;
    let text = replies
        .iter()
        .find_map(|r| match r {
            Reply::Ephemeral { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("an invite is shown");
    assert!(text.contains("/start "), "the code is paired with /start: {text}");
    assert!(text.contains("has not been started"), "{text}");
}

#[test]
fn the_invite_expiry_is_readable_iran_time() {
    let expires = "2026-12-15T07:06:00Z"; // 10:36 in Iran
    let fa = super::inbox::format_expiry(Locale::Fa, expires);
    assert!(fa.contains("۲۴ آذر ۱۴۰۵") && fa.contains("۱۰:۳۶"), "{fa}");
    assert!(!fa.contains('T') && !fa.contains('Z'), "no raw RFC3339 text: {fa}");
    let en = super::inbox::format_expiry(Locale::En, expires);
    assert!(en.contains("15 Dec 2026, 10:36 Iran time"), "{en}");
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

// ------------------------------------------------------------------ phase 5: settings, key, overrides, advanced config, export, questionnaires

fn reload_context(dir: &tempfile::TempDir) -> (PathBuf, BTreeMap<String, String>, ReloadContext) {
    let path = dir.path().join("matchwise.toml");
    std::fs::write(
        &path,
        "[server]\ndata_dir = \"/tmp/mm-p5\"\n[ai]\nprovider=\"none\"\nbase_url=\"http://127.0.0.1:1\"\n[[staff.members]]\nchat_id = 1\nrole = \"owner\"\n",
    )
    .unwrap();
    let mut env = BTreeMap::new();
    env.insert("MATCHWISE_STAFF_TOKEN".into(), "123456789:AAH6yq3nb2gS9l0vXW1pQ7rT4uY8zK".into());
    let reload = ReloadContext::new(
        Arc::new(Mutex::new(crate::runtime::config::RuntimeConfig::default())),
        Some(path.clone()),
        None,
        env.clone(),
    );
    (path, env, reload)
}

async fn insert_proposed_step(pool: &SqlitePool, run_id: i64) -> i64 {
    sqlx::query(
        "INSERT INTO mm_agent_steps (run_id, turn, action, status, observation, actor, created_at) VALUES (?, 1, ?, 'proposed', '{}', 'agent', ?)",
    )
    .bind(run_id)
    .bind(r#"{"tool":"finish","args":{}}"#)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn insert_scheduled_step(pool: &SqlitePool, run_id: i64) -> i64 {
    sqlx::query(
        "INSERT INTO mm_agent_steps (run_id, turn, action, status, observation, actor, created_at) VALUES (?, 2, ?, 'scheduled', '{}', 'agent', ?)",
    )
    .bind(run_id)
    .bind(r#"{"tool":"finish","args":{}}"#)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

#[tokio::test]
async fn the_api_key_message_is_deleted_and_never_echoed() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    handle_update(&pool, &tap(1, 1, "st:ai:key"), &ctx).await.unwrap();
    let secret = "sk-live-TOPSECRET-1234567890";
    let replies = handle_update(&pool, &msg(2, 1, secret), &ctx).await.unwrap();
    // The message carrying the key is deleted before any reply.
    assert!(api.deleted.lock().unwrap().iter().any(|(c, m)| *c == 1 && *m == 10), "deleted: {:?}", api.deleted.lock().unwrap());
    // The key is stored in the database and resolves from there.
    assert_eq!(crate::ai::settings::load_db_key(&pool).await.unwrap().as_deref(), Some(secret));
    assert_eq!(crate::ai::settings::resolve_key(&pool).await.unwrap().map(|(k, s)| (k, s)), Some((secret.to_string(), "database")));
    // No reply, audit row or staff state holds the key.
    assert!(api.sent.lock().unwrap().iter().all(|(_, t)| !t.contains(secret)));
    let state: Option<String> = sqlx::query_scalar("SELECT state FROM mm_staff_state WHERE chat_id = 1").fetch_optional(&pool).await.unwrap().flatten();
    assert!(state.as_deref().map_or(true, |s| !s.contains(secret)), "{state:?}");
    let audit: Vec<(String, Option<String>)> = sqlx::query_as("SELECT action, detail FROM mm_audit_log").fetch_all(&pool).await.unwrap();
    assert!(audit.iter().all(|(_, d)| d.as_deref().map_or(true, |d| !d.contains(secret))));
    assert!(audit.iter().any(|(a, _)| a == "ai_key_saved"));
    assert!(texts(&replies).contains("Key saved"), "{}", texts(&replies));
}

#[tokio::test]
async fn a_test_connection_error_that_contains_the_key_is_redacted() {
    let redacted = crate::staff::settings::redact_key("provider rejected sk-secret-42", Some("sk-secret-42"));
    assert!(!redacted.contains("sk-secret-42"), "{redacted}");
    assert!(redacted.contains("•••"), "{redacted}");
    assert_eq!(crate::staff::settings::redact_key("plain", None), "plain");
}

#[tokio::test]
async fn a_matchmaker_is_refused_every_settings_and_owner_agent_callback() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![matchmaker(2)]);
    let ctx = ctx_with(rt);
    english(&pool, 2).await;
    let denied = crate::staff::render::not_permitted(Locale::En);
    for data in [
        "st:home",
        "st:ai",
        "st:intake",
        "st:adv",
        "cf:ok",
        "ag:pause",
        "ag:resume",
        "ag:lvl",
        "ag:setlvl:l2",
        "ag:bud",
        "ag:bud:model_calls_per_day",
    ] {
        let replies = handle_update(&pool, &tap(1, 2, data), &ctx).await.unwrap();
        assert!(texts(&replies).contains(&denied), "not refused: {data} -> {}", texts(&replies));
    }
    let overrides: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_settings_overrides").fetch_one(&pool).await.unwrap();
    assert_eq!(overrides, 0);
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log").fetch_one(&pool).await.unwrap();
    assert_eq!(audits, 0);
}

#[tokio::test]
async fn effective_merges_bot_overrides_over_the_file() {
    let pool = test_pool().await;
    let mut file = crate::runtime::config::RuntimeConfig::default();
    file.intake.concurrency = 2;
    crate::runtime::overrides::set(&pool, "intake.concurrency", &json!(6), None).await.unwrap();
    let effective = crate::runtime::overrides::effective(&file, &pool).await.unwrap();
    assert_eq!(effective.intake.concurrency, 6);
}

#[tokio::test]
async fn a_bot_override_survives_a_reload_and_reset_restores_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (path, env, reload) = reload_context(&dir);
    let pool = test_pool().await;
    let rt = Arc::new(StaffRuntime::new(Arc::new(FakeApi::default()), vec![owner(1)], Some(reload)));
    crate::runtime::overrides::set(&pool, "intake.concurrency", &json!(5), Some(1)).await.unwrap();
    let outcome = crate::runtime::headless::reload_config(
        &pool,
        rt.reload().unwrap().config.as_ref(),
        Some(&path),
        None,
        &env,
        "test",
        Some(1),
        Some(rt.as_ref()),
    )
    .await;
    assert!(outcome.is_ok(), "reload failed");
    assert_eq!(rt.reload().unwrap().config.lock().unwrap().intake.concurrency, 5, "the override survives a reload");
    // Reset to file removes the intake override and puts the default back.
    let config = crate::staff::settings::reset_intake(&pool, rt.as_ref(), 1).await.unwrap();
    assert_eq!(config.intake.concurrency, 2);
    let row: Option<String> = sqlx::query_scalar("SELECT value FROM mm_settings_overrides WHERE key='intake.concurrency'").fetch_optional(&pool).await.unwrap();
    assert!(row.is_none(), "reset removed the override: {row:?}");
}

#[tokio::test]
async fn an_invalid_override_is_rolled_back_with_its_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (_path, _env, reload) = reload_context(&dir);
    let pool = test_pool().await;
    let rt = Arc::new(StaffRuntime::new(Arc::new(FakeApi::default()), vec![owner(1)], Some(reload)));
    // Intake ranges are only checked when intake is on, so switch it on first.
    crate::runtime::overrides::set(&pool, "intake.enabled", &json!(true), Some(1)).await.unwrap();
    let error = crate::staff::settings::save_override(&pool, rt.as_ref(), 1, "intake.concurrency", json!(99)).await;
    let message = error.expect_err("an out-of-range override is refused");
    assert!(message.contains("concurrency"), "{message}");
    let row: Option<String> = sqlx::query_scalar("SELECT value FROM mm_settings_overrides WHERE key='intake.concurrency'").fetch_optional(&pool).await.unwrap();
    assert!(row.is_none(), "the invalid override was rolled back: {row:?}");
    assert_eq!(rt.reload().unwrap().config.lock().unwrap().intake.concurrency, 2, "the running config is unchanged");
}

#[tokio::test]
async fn an_intake_change_restarts_the_worker_and_turning_it_off_stops_it() {
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    let reload = ReloadContext::new(Arc::new(Mutex::new(crate::runtime::config::RuntimeConfig::default())), None, None, BTreeMap::new());
    let rt = Arc::new(StaffRuntime::new(api.clone(), vec![owner(1)], Some(reload)));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_builder = seen.clone();
    let pool_builder = pool.clone();
    let api_builder: Arc<dyn TelegramApi> = api.clone();
    rt.set_intake_deps(Arc::new(move |config: &crate::runtime::config::RuntimeConfig| {
        seen_builder.lock().unwrap().push(config.intake.concurrency);
        let alerter = Arc::new(crate::telegram::alerts::Alerter::new(
            pool_builder.clone(),
            api_builder.clone(),
            vec![1],
            false,
            std::time::Duration::from_secs(3600),
        ));
        Arc::new(crate::intake::worker::WorkerDeps {
            pool: pool_builder.clone(),
            store: crate::mm::photo_repo::PhotoStore::new(std::env::temp_dir().join("mm_restart_test")),
            staff_api: Some(api_builder.clone()),
            alerter,
            config: crate::intake::worker::IntakeWorkerConfig {
                concurrency: config.intake.concurrency,
                model_calls_per_day: config.intake.model_calls_per_day,
                max_attempts: config.intake.max_attempts,
                tick: std::time::Duration::from_secs(5),
                quiet_secs: config.intake.quiet_secs,
            },
            status: None,
        })
    }));
    let mut on = crate::runtime::config::RuntimeConfig::default();
    on.intake.enabled = true;
    on.intake.concurrency = 3;
    rt.restart_intake(&on).await;
    assert!(rt.reload().unwrap().intake.is_running().await, "turning intake on starts the worker");
    assert_eq!(*seen.lock().unwrap(), vec![3]);
    let mut off = on.clone();
    off.intake.enabled = false;
    rt.restart_intake(&off).await;
    assert!(!rt.reload().unwrap().intake.is_running().await, "turning intake off stops the worker");
}

#[tokio::test]
async fn a_rule_set_download_round_trips_through_an_upload_as_a_new_version() {
    let pool = test_pool().await;
    let id = rule_set(&pool).await;
    let replies = crate::staff::advanced::download_rule_set(&pool, 1, &id, Locale::En).await;
    let bytes = replies
        .iter()
        .find_map(|r| match r {
            Reply::Document { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .expect("a document");
    let confirm = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "rs", &bytes).await;
    let token = confirm
        .iter()
        .find_map(|r| match r {
            Reply::Send { keyboard: Some(kb), .. } => kb
                .iter()
                .flatten()
                .find_map(|b| b.callback_data.strip_prefix("st:adv:upok:").map(str::to_string)),
            _ => None,
        })
        .expect("a confirm token");
    let out = crate::staff::advanced::confirm_upload(&pool, 1, &token, Locale::En).await;
    assert!(texts(&out).contains("Saved"), "{}", texts(&out));
    let latest = crate::mm::rules_commands::get_rule_set(&pool, &id, None).await.unwrap();
    assert_eq!(latest.current_version, 2, "a new version is created");
    let first = crate::mm::rules_commands::get_rule_set(&pool, &id, Some(1)).await.unwrap();
    assert_eq!(first.version, 1, "the earlier version is still readable");
    assert_eq!(latest.version, 2, "the latest version is the new one");
}

#[tokio::test]
async fn invalid_uploads_save_nothing() {
    let pool = test_pool().await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_rule_sets").fetch_one(&pool).await.unwrap();
    // Bad JSON.
    let bad = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "rs", b"not json").await;
    assert!(texts(&bad).contains("Not saved"), "{}", texts(&bad));
    // Non-UTF-8.
    let binary = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "rs", &[0xff, 0xfe, 0x00]).await;
    assert!(texts(&binary).to_uppercase().contains("UTF-8"), "{}", texts(&binary));
    // Too big.
    let big = vec![b' '; 1024 * 1024 + 1];
    let too_big = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "rs", &big).await;
    assert!(texts(&too_big).contains("1 MB"), "{}", texts(&too_big));
    // Failed validation (a scoring config with an out-of-range threshold).
    let invalid = json!({"name": "bad", "definition": {"mixed_threshold": 200.0, "strong_threshold": 75.0}});
    let failed = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "sc", invalid.to_string().as_bytes()).await;
    assert!(texts(&failed).contains("Not saved"), "{}", texts(&failed));
    // A built-in field key is refused.
    let fields = crate::staff::advanced::download_fields(&pool, 1, Locale::En).await;
    let field_bytes = fields
        .iter()
        .find_map(|r| match r {
            Reply::Document { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .expect("fields document");
    let refused = crate::staff::advanced::handle_bytes(&pool, 1, Locale::En, "f", &field_bytes).await;
    assert!(texts(&refused).contains("built-in"), "{}", texts(&refused));
    // An expired upload handle saves nothing.
    sqlx::query("INSERT INTO mm_staff_handles (token, kind, target_id, chat_id, created_at) VALUES ('upexpired', 'upload', '{}', 1, '2000-01-01T00:00:00Z')")
        .execute(&pool)
        .await
        .unwrap();
    let expired = crate::staff::advanced::confirm_upload(&pool, 1, "upexpired", Locale::En).await;
    assert!(texts(&expired).to_lowercase().contains("expired"), "{}", texts(&expired));
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_rule_sets").fetch_one(&pool).await.unwrap();
    assert_eq!(before, after, "no invalid upload wrote a rule set");
}

#[tokio::test]
async fn a_proposal_is_rejected_through_decide_proposal_and_a_stale_one_is_refused() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;
    let run_id = crate::agent::repo::start(&pool, "p1", None, Some("manual")).await.unwrap();
    let step_id = insert_proposed_step(&pool, run_id).await;
    let list = handle_update(&pool, &tap(1, 1, "ag:props"), &ctx).await.unwrap();
    let reject = find_button(&list, "ag:pr:").expect("a reject button");
    let out = handle_update(&pool, &tap(2, 1, &reject), &ctx).await.unwrap();
    assert!(!texts(&out).contains("failed"), "{}", texts(&out));
    let status: String = sqlx::query_scalar("SELECT status FROM mm_agent_steps WHERE id = ?").bind(step_id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "rejected");
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action = 'agent_proposal_decided'").fetch_one(&pool).await.unwrap();
    assert_eq!(audit, 1);
    // The same token is now stale and changes nothing.
    let stale = handle_update(&pool, &tap(3, 1, &reject), &ctx).await.unwrap();
    assert!(texts(&stale).contains(&crate::staff::render::stale_button(Locale::En)), "{}", texts(&stale));
    let status_after: String = sqlx::query_scalar("SELECT status FROM mm_agent_steps WHERE id = ?").bind(step_id).fetch_one(&pool).await.unwrap();
    assert_eq!(status_after, "rejected");
}

#[tokio::test]
async fn veto_moves_a_scheduled_step_to_vetoed() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;
    let run_id = crate::agent::repo::start(&pool, "p1", None, Some("manual")).await.unwrap();
    let step_id = insert_scheduled_step(&pool, run_id).await;
    let out = handle_update(&pool, &tap(1, 1, &format!("ag:veto:{step_id}")), &ctx).await.unwrap();
    assert!(!texts(&out).contains("failed"), "{}", texts(&out));
    let status: String = sqlx::query_scalar("SELECT status FROM mm_agent_steps WHERE id = ?").bind(step_id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "vetoed");
}

#[tokio::test]
async fn undo_all_intake_restores_settled_values_and_skips_changed_ones() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(
        &pool,
        "p1",
        &[
            ("full_name", Value::Text("Sara".into()), Provenance::User),
            ("city", Value::Text("Tehran".into()), Provenance::AiInferred),
            ("age", Value::Num(30.0), Provenance::User),
        ],
    )
    .await;
    let stored = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    let city = serde_json::to_value(stored.profile.fields.get("city").unwrap()).unwrap();
    let age = serde_json::to_value(stored.profile.fields.get("age").unwrap()).unwrap();
    crate::mm::autonomy_repo::AutonomyRepo::insert_action(&pool, "p1", "city", "field", None, &city, None, "system", None).await.unwrap();
    crate::mm::autonomy_repo::AutonomyRepo::insert_action(&pool, "p1", "age", "field", None, &age, None, "system", None).await.unwrap();
    // A person changes age after the intake applied it, so that one is skipped.
    let mut profile = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    profile.profile.set("age", Value::Num(31.0), Provenance::User);
    MmRepository::update_profile_data(&pool, &profile.profile).await.unwrap();
    let out = handle_update(&pool, &tap(1, 1, "ag:undoall:p1"), &ctx).await.unwrap();
    let text = texts(&out);
    assert!(text.contains("Restored 1") && text.contains("1 skipped"), "{text}");
    let after = MmRepository::get_profile(&pool, "p1").await.unwrap().unwrap();
    assert!(after.profile.get("city").is_none(), "the intake value was removed");
    assert_eq!(after.profile.get("age"), Some(&Value::Num(31.0)), "the later edit is kept");
}

#[tokio::test]
async fn the_outcomes_export_matches_the_columns_and_carries_no_personal_data() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![matchmaker(2)]);
    let ctx = ctx_with(rt);
    english(&pool, 2).await;
    seed_person(&pool, "pa", "Mina Secretname").await;
    seed_person(&pool, "pb", "Reza").await;
    let rule = rule_set(&pool).await;
    seed_match(&pool, &rule, "pa", "pb", MatchStatus::Approved, card_json(true, 70.0)).await;
    // Nothing is sent before the warning is confirmed.
    let warn = handle_update(&pool, &tap(1, 2, "ex:warn"), &ctx).await.unwrap();
    assert!(warn.iter().all(|r| !matches!(r, Reply::Document { .. })), "no file before confirm");
    let confirmation = handle_update(&pool, &tap(2, 2, "ex:pick:outcomes"), &ctx).await.unwrap();
    assert!(texts(&confirmation).contains("Telegram’s servers"));
    assert!(confirmation.iter().any(|reply| matches!(reply, Reply::Menu { keyboard, .. }
        if keyboard.iter().flatten().any(|button| button.text == "Export data"
            && button.style == Some(crate::telegram::types::ButtonStyle::Primary)))));
    assert!(confirmation.iter().all(|reply| !matches!(reply, Reply::Document { .. })));
    let out = handle_update(&pool, &tap(2, 2, "ex:send:outcomes"), &ctx).await.unwrap();
    let csv = out
        .iter()
        .find_map(|r| match r {
            Reply::Document { bytes, filename, .. } if filename.ends_with(".csv") => Some(bytes.clone()),
            _ => None,
        })
        .expect("a csv file");
    let expected = crate::mm::export_commands::build_export(&pool).await.unwrap().columns;
    let text = String::from_utf8(csv).unwrap();
    assert_eq!(text.lines().next().unwrap(), expected.join(","), "header matches ExportDoc.columns");
    let json = out
        .iter()
        .find_map(|r| match r {
            Reply::Document { bytes, filename, .. } if filename.ends_with(".json") => Some(bytes.clone()),
            _ => None,
        })
        .expect("a json file");
    let json_text = String::from_utf8(json).unwrap();
    assert!(!json_text.contains("Secretname") && !json_text.contains("Mina") && !json_text.contains("Reza"), "no names: {json_text}");
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action = 'staff_export' AND detail = 'outcomes'").fetch_one(&pool).await.unwrap();
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn assigning_a_questionnaire_notifies_and_a_duplicate_is_refused_and_scores_are_ephemeral() {
    let pool = test_pool().await;
    crate::questionnaires::repo::ensure_builtin(&pool).await.unwrap();
    let (rt, _api) = runtime(vec![matchmaker(2)]);
    let ctx = ctx_with(rt);
    english(&pool, 2).await;
    seed_person(&pool, "p1", "Sara").await;
    link_profile(&pool, "p1", 555).await;
    let list = handle_update(&pool, &tap(1, 2, "qn:as:p1"), &ctx).await.unwrap();
    let assign = find_button(&list, "qn:a:").expect("an assign button");
    let out = handle_update(&pool, &tap(2, 2, &assign), &ctx).await.unwrap();
    assert!(texts(&out).contains("Assigned"), "{}", texts(&out));
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_outbox WHERE profile_id = 'p1' AND kind = 'questionnaire_assigned'").fetch_one(&pool).await.unwrap();
    assert_eq!(queued, 1, "the candidate is notified");
    // Assigning the same open instrument again is refused.
    let dup = handle_update(&pool, &tap(3, 2, &assign), &ctx).await.unwrap();
    let dup_text = texts(&dup).to_lowercase();
    assert!(dup_text.contains("open") || dup_text.contains("already"), "{}", texts(&dup));
    // Answer every item so scores exist, then view them.
    let response_id: i64 = sqlx::query_scalar("SELECT id FROM mm_questionnaire_responses WHERE profile_id = 'p1'").fetch_one(&pool).await.unwrap();
    let instrument = crate::questionnaires::repo::get_instrument(&pool, "mini_ipip", None).await.unwrap().unwrap().instrument;
    for item in &instrument.items {
        crate::questionnaires::service::record_answer(&pool, response_id, &item.id, 4).await.unwrap();
    }
    let scores = handle_update(&pool, &tap(4, 2, &format!("qn:s:{response_id}")), &ctx).await.unwrap();
    assert!(scores.iter().any(|r| matches!(r, Reply::Ephemeral { delete_after_secs: 600, .. })), "scores are ephemeral: {scores:?}");
    let audited: Vec<Option<String>> = sqlx::query_scalar("SELECT detail FROM mm_audit_log WHERE action = 'staff_view_responses'").fetch_all(&pool).await.unwrap();
    assert_eq!(audited.len(), 1);
    assert_eq!(audited[0].as_deref(), Some(response_id.to_string().as_str()), "the audit holds the id, never the values");
}

#[tokio::test]
async fn the_consent_confirm_text_carries_live_counts_and_withdrawing_closes_the_gate() {
    let pool = test_pool().await;
    seed_person(&pool, "p1", "Sara").await;
    seed_person(&pool, "p2", "Reza").await;
    crate::ai::settings::store_db_key(&pool, "sk-test-123").await.unwrap();
    crate::ai::settings::save_config(
        &pool,
        &crate::ai::settings::AiConfig {
            provider: "openai_compatible".into(),
            model: "gpt-4.1-mini".into(),
            base_url: "https://api.openai.com/v1".into(),
            local_include_sensitive: true,
        },
    )
    .await
    .unwrap();
    let mut config = crate::runtime::config::RuntimeConfig::default();
    config.ai.provider = "openai_compatible".into();
    let (text, _keyboard) = crate::staff::settings::consent_screen(&pool, &config, Locale::En).await;
    assert!(text.contains("all 2 profiles and 0 queued posts"), "{text}");
    assert!(text.contains("openai_compatible"), "{text}");
    // Give consent: the gate opens (key present, consent given).
    crate::staff::settings::set_consent(&pool, 1, true, Locale::En).await;
    assert_eq!(crate::mm::autonomy::ai_gate(&pool).await.unwrap(), matchmaking_core::autonomy::AiGate::Open);
    // Withdraw: the gate is no longer open.
    crate::staff::settings::set_consent(&pool, 1, false, Locale::En).await;
    assert_ne!(crate::mm::autonomy::ai_gate(&pool).await.unwrap(), matchmaking_core::autonomy::AiGate::Open);
}

#[tokio::test]
async fn an_owner_can_open_every_settings_advanced_and_agent_screen() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    for data in [
        "st:home",
        "st:ai",
        "st:ai:prov",
        "st:ai:model",
        "st:consent",
        "st:presets",
        "st:sharing",
        "st:reg",
        "st:block",
        "st:intake",
        "st:adv",
        "st:adv:rs",
        "st:adv:sc",
        "st:adv:q",
        "st:adv:f",
        "st:adv:up",
    ] {
        let replies = handle_update(&pool, &tap(1, 1, data), &ctx).await.unwrap();
        assert!(!texts(&replies).contains("failed"), "{data}: {}", texts(&replies));
    }
    for data in ["ag:runs:0", "ag:sched:0", "ag:props", "ag:lvl", "ag:bud"] {
        let replies = handle_update(&pool, &tap(2, 1, data), &ctx).await.unwrap();
        assert!(!texts(&replies).contains("failed"), "{data}: {}", texts(&replies));
    }
}

// ------------------------------------------------------------------ M14 phase 6: claiming and deletion

async fn scalar(pool: &SqlitePool, sql: &str, binds: &[&str]) -> i64 {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.fetch_one(pool).await.unwrap()
}

/// A profile with a linked chat, one stored photo, an intake note, a queue row, a duplicate flag and an inbox event.
async fn seed_erasable(pool: &SqlitePool, ctx: &Ctx, id: &str) -> PathBuf {
    seed_profile(
        pool,
        id,
        &[
            ("full_name", Value::Text("Sara".into()), Provenance::User),
            ("phone", Value::Text("+989121234567".into()), Provenance::User),
        ],
    )
    .await;
    link_profile(pool, id, 100).await;

    let file = ctx.store.save(id, b"jpeg-bytes", "image/jpeg").unwrap();
    let path = ctx.store.path_for(id, &file.stored_name).unwrap();
    let row = crate::mm::photo_repo::PhotoRow {
        id: format!("ph-{id}"),
        profile_id: id.into(),
        stored_name: Some(file.stored_name.clone()),
        original_name: None,
        mime: "image/jpeg".into(),
        size_bytes: 10,
        sha256: None,
        position: 0,
        source: "upload".into(),
        status: "ready".into(),
        telegram_file_id: None,
        download_attempts: 0,
        ack_message_id: None,
        created_at: "2026-01-01T00:00:00Z".into(),
    };
    crate::mm::photo_repo::PhotoRepo::append(pool, &row).await.unwrap();

    sqlx::query("INSERT INTO mm_intake_notes (profile_id, org_id, batch_id, note_text, label, created_at) VALUES (?, 'default', 'b1', 'raw text', 'entry', '2026-01-01T00:00:00Z')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mm_intake_queue (org_id, source_kind, source_key, status, profile_id, first_at, last_at, created_at, updated_at) VALUES ('default', 'forward', ?, 'done', ?, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
        .bind(format!("key-{id}"))
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    crate::intake::repo::insert_flag(pool, id, "other", "phone").await.unwrap();
    crate::mm::inbox::record(pool, "duplicate", id, None).await.unwrap();
    path
}

#[tokio::test]
async fn the_link_view_offers_create_invite_only_when_the_profile_has_no_link() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;

    let unlinked = handle_update(&pool, &tap(1, 1, "pr:link:p1"), &ctx).await.unwrap();
    assert!(
        callbacks(&unlinked).iter().any(|data| data == "pr:inv:p1"),
        "an unlinked profile can get an invite: {:?}",
        callbacks(&unlinked)
    );

    link_profile(&pool, "p1", 100).await;
    let linked = handle_update(&pool, &tap(2, 1, "pr:link:p1"), &ctx).await.unwrap();
    assert!(!callbacks(&linked).iter().any(|data| data == "pr:inv:p1"), "a linked profile needs no invite");
}

#[tokio::test]
async fn resolving_a_delete_request_erases_the_person_and_queues_a_farewell() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let id = "erase1";
    let path = seed_erasable(&pool, &ctx, id).await;
    let request: i64 = sqlx::query("INSERT INTO mm_data_requests (profile_id, kind, status, created_at) VALUES (?, 'deletion', 'open', '2026-01-01T00:00:00Z')")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

    let confirm = handle_update(&pool, &tap(1, 1, &format!("ib:drd:{request}")), &ctx).await.unwrap();
    assert!(
        callbacks(&confirm).iter().any(|data| data == &format!("ib:drok:{request}")),
        "erasing asks once: {:?}",
        callbacks(&confirm)
    );

    let done = handle_update(&pool, &tap(2, 1, &format!("ib:drok:{request}")), &ctx).await.unwrap();
    assert!(!texts(&done).contains("failed"), "{}", texts(&done));

    assert!(MmRepository::get_profile(&pool, id).await.unwrap().is_none(), "the profile is gone");
    assert!(!path.exists(), "the photo file is removed");
    assert!(!path.parent().unwrap().exists(), "the photo folder is removed");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_notes WHERE profile_id = ?", &[id]).await, 0);
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue WHERE profile_id = ?", &[id]).await, 0);
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_staff_inbox_events WHERE profile_id = ?", &[id]).await, 0);
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM mm_duplicate_flags WHERE profile_id = ? OR other_profile_id = ?", &[id, id]).await,
        0
    );
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_profile_photos WHERE profile_id = ?", &[id]).await, 0);
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_data_requests WHERE profile_id = ?", &[id]).await, 0);
    let farewells: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_candidate_farewells WHERE chat_id = 100").fetch_one(&pool).await.unwrap();
    assert_eq!(farewells, 1, "one farewell is queued for the linked chat");

    let audit: (String, Option<String>) =
        sqlx::query_as("SELECT actor, detail FROM mm_audit_log WHERE action = 'staff_data_erased' AND entity_id = ?")
            .bind(request.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audit.0, "matchmaker");
    assert!(audit.1.is_none(), "the audit records no values");
}

#[tokio::test]
async fn deleting_a_profile_card_erases_photos_queue_rows_and_matches() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    let id = "erase2";
    let path = seed_erasable(&pool, &ctx, id).await;
    let rule = rule_set(&pool).await;
    seed_person(&pool, "erase2b", "Ali").await;
    let match_id = seed_match(&pool, &rule, id, "erase2b", MatchStatus::Approved, card_json(true, 60.0)).await;

    let replies = handle_update(&pool, &tap(1, 1, &format!("pr:delok:{id}")), &ctx).await.unwrap();
    assert!(!texts(&replies).contains("failed"), "{}", texts(&replies));

    assert!(MmRepository::get_profile(&pool, id).await.unwrap().is_none());
    assert!(!path.parent().unwrap().exists(), "the photo folder is removed");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue WHERE profile_id = ?", &[id]).await, 0);
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM mm_matches WHERE profile_a = ? OR profile_b = ?", &[id, id]).await,
        0
    );
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_match_events WHERE match_id = ?", &[&match_id]).await, 0);
    assert!(MmRepository::get_profile(&pool, "erase2b").await.unwrap().is_some(), "the other person is untouched");
}

// ------------------------------------------------------------------ phase 1: routing, flows and length

fn routed_text(update_id: i64, message_id: i64, chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {"message_id": message_id, "date": 1000, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"}, "text": text}
    }))
    .unwrap()
}

fn routed_photo(update_id: i64, message_id: i64, chat: i64, file_id: &str) -> Update {
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {"message_id": message_id, "date": 1000, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"},
            "photo": [{"file_id": file_id, "width": 100, "height": 100}]}
    }))
    .unwrap()
}

fn routed_forward(update_id: i64, message_id: i64, chat: i64, text: &str) -> Update {
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {"message_id": message_id, "date": 1000, "from": {"id": chat, "is_bot": false}, "chat": {"id": chat, "type": "private"},
            "text": text, "forward_origin": {"type": "user", "date": 900}}
    }))
    .unwrap()
}

/// The text of one of the extraction fixtures, so the routing tests use the same template the core tests lock in.
fn fixture_text(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../matchmaking-core/tests/fixtures/extraction")
        .join(name);
    let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["text"].as_str().unwrap().to_string()
}

async fn first_row_photo_count(pool: &SqlitePool) -> usize {
    let photos: String = sqlx::query_scalar("SELECT photos FROM mm_intake_queue ORDER BY id LIMIT 1").fetch_one(pool).await.unwrap();
    serde_json::from_str::<Vec<String>>(&photos).unwrap().len()
}

#[tokio::test]
async fn typed_text_with_intake_on_searches_and_queues_nothing() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;

    let replies = handle_update(&pool, &routed_text(1, 10, 1, "Sara"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Profiles"), "typed text runs a search: {}", texts(&replies));
    assert!(find_button(&replies, "it:add:").is_some(), "the Add-as-new-profile row is offered with intake on");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 0, "no bundle is opened");
}

#[tokio::test]
async fn typed_text_with_intake_off_still_searches() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], false);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(&pool, &routed_text(1, 10, 1, "Sara"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Profiles"), "{}", texts(&replies));
    assert!(find_button(&replies, "it:add:").is_none(), "no Add row when intake is off");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 0);
}

#[tokio::test]
async fn template_variants_each_open_exactly_one_bundle() {
    for name in ["labelled-template-emoji.json", "labelled-template-no-emoji.json", "labelled-template-wrong-emoji.json"] {
        let pool = test_pool().await;
        let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
        let ctx = ctx_with(rt);
        english(&pool, 1).await;
        let text = fixture_text(name);
        let replies = handle_update(&pool, &routed_text(1, 10, 1, &text), &ctx).await.unwrap();
        assert!(replies.iter().any(|r| matches!(r, Reply::Receipt { .. })), "{name} must collect: {replies:?}");
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue WHERE status='collecting'", &[]).await,
            1,
            "{name} opens one bundle",
        );
    }
}

#[tokio::test]
async fn a_photo_before_or_after_the_template_joins_the_same_bundle() {
    let template = fixture_text("labelled-template-emoji.json");

    // Photo first, then the template: photos-before-text.
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    handle_update(&pool, &routed_photo(1, 20, 1, "ph-before"), &ctx).await.unwrap();
    handle_update(&pool, &routed_text(2, 21, 1, &template), &ctx).await.unwrap();
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 1, "photo-before joins the template");
    assert_eq!(first_row_photo_count(&pool).await, 1);

    // Template first, then the photo.
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    handle_update(&pool, &routed_text(1, 22, 1, &template), &ctx).await.unwrap();
    handle_update(&pool, &routed_photo(2, 23, 1, "ph-after"), &ctx).await.unwrap();
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 1, "the photo joins the template");
    assert_eq!(first_row_photo_count(&pool).await, 1);
}

#[tokio::test]
async fn typed_text_does_not_join_an_open_photo_bundle() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    handle_update(&pool, &routed_photo(1, 30, 1, "ph-1"), &ctx).await.unwrap();
    let replies = handle_update(&pool, &routed_text(2, 31, 1, "Sara"), &ctx).await.unwrap();
    assert!(texts(&replies).contains("Profiles"), "typed text runs a search: {}", texts(&replies));
    let text: String = sqlx::query_scalar("SELECT text FROM mm_intake_queue LIMIT 1").fetch_one(&pool).await.unwrap();
    assert!(text.trim().is_empty(), "the search did not join the bundle: {text:?}");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 1);
}

#[tokio::test]
async fn a_forwarded_short_text_goes_to_intake() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(&pool, &routed_forward(1, 40, 1, "See this profile"), &ctx).await.unwrap();
    assert!(replies.iter().any(|r| matches!(r, Reply::Receipt { .. })), "{replies:?}");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 1);
}

#[tokio::test]
async fn add_as_new_profile_queues_one_bundle_even_when_tapped_twice() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;

    let replies = handle_update(&pool, &routed_text(1, 50, 1, "Sara the candidate"), &ctx).await.unwrap();
    let add = find_button(&replies, "it:add:").expect("the Add row");
    handle_update(&pool, &tap(2, 1, &add), &ctx).await.unwrap();
    handle_update(&pool, &tap(3, 1, &add), &ctx).await.unwrap();
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue", &[]).await, 1, "exactly one bundle");
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM mm_intake_queue WHERE status='collecting'", &[]).await,
        1,
    );
}

#[tokio::test]
async fn an_idle_flow_is_cancelled_and_its_text_is_not_delivered() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;
    crate::staff::state::set_state(&pool, 1, Some(&json!({"flow": "inbox_reply", "profile_id": "p1"}))).await.unwrap();
    sqlx::query("UPDATE mm_staff_state SET updated_at=? WHERE chat_id=?")
        .bind("2020-01-01T00:00:00Z")
        .bind(1)
        .execute(&pool)
        .await
        .unwrap();

    let replies = handle_update(&pool, &routed_text(1, 10, 1, "Hello there"), &ctx).await.unwrap();
    let text = texts(&replies);
    assert!(text.contains("was cancelled"), "the idle flow is cancelled: {text}");
    assert!(text.contains("Profiles"), "and the message is routed normally: {text}");
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM mm_outbox WHERE profile_id = ?", &["p1"]).await, 0, "nothing reaches the candidate");
    assert!(
        crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).is_none(),
        "the flow is cleared",
    );
}

#[tokio::test]
async fn flow_cancel_clears_the_flow() {
    let pool = test_pool().await;
    let (rt, _api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;

    let replies = handle_update(&pool, &tap(1, 1, "pr:pha:p1"), &ctx).await.unwrap();
    assert!(find_button(&replies, "flow:cancel").is_some(), "the prompt offers Cancel");
    assert!(crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).is_some());
    handle_update(&pool, &tap(2, 1, "flow:cancel"), &ctx).await.unwrap();
    assert!(crate::staff::state::get(&pool, 1).await.unwrap().and_then(|s| s.state).is_none(), "the flow is cleared");
}

#[tokio::test]
async fn flow_prompts_offer_cancel_and_name_their_target() {
    let pool = test_pool().await;
    let (rt, _api) = runtime_with_intake(vec![owner(1)], true);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_person(&pool, "p1", "Sara").await;

    let batch = handle_update(&pool, &msg(1, 1, "/batch"), &ctx).await.unwrap();
    assert!(find_button(&batch, "flow:cancel").is_some(), "the batch prompt offers Cancel");
    crate::staff::state::clear_state(&pool, 1).await.unwrap();

    let reply = handle_update(&pool, &tap(2, 1, "ib:rep:p1"), &ctx).await.unwrap();
    assert!(find_button(&reply, "flow:cancel").is_some(), "the reply prompt offers Cancel");
    assert!(texts(&reply).contains("Sara"), "the reply prompt names the target: {}", texts(&reply));
    crate::staff::state::clear_state(&pool, 1).await.unwrap();

    let budget = handle_update(&pool, &tap(3, 1, "ag:bud:model_calls_per_day"), &ctx).await.unwrap();
    assert!(find_button(&budget, "flow:cancel").is_some(), "the budget prompt offers Cancel");
}

#[test]
fn the_generic_error_follows_the_locale() {
    let fa = crate::staff::render::error_reply(1, Locale::Fa, "ABC123");
    let en = crate::staff::render::error_reply(1, Locale::En, "ABC123");
    assert!(texts(&[fa]).contains("کد پیگیری ABC123"));
    assert!(texts(&[en]).contains("Ref ABC123"));
}

#[test]
fn fit_html_cuts_at_a_newline_and_keeps_tags_balanced() {
    let line = "<b>نام:</b> مقدار\n";
    let long = line.repeat(600);
    let out = crate::telegram::render::fit_html(&long, crate::telegram::render::MAX_MESSAGE_CHARS);
    assert!(out.chars().count() <= 4096, "delivered {} chars", out.chars().count());
    assert!(out.contains("… (+"), "the truncation is marked");
    for line in out.lines() {
        assert_eq!(line.matches("<b>").count(), line.matches("</b>").count(), "{line}");
    }
}

#[test]
fn rendered_lines_open_and_close_tags_on_the_same_line() {
    for text in [
        crate::staff::render::home_title(Locale::En),
        crate::staff::render::home_title(Locale::Fa),
        crate::staff::render::help(Locale::Fa),
        crate::staff::render::welcome(Locale::Fa),
    ] {
        for line in text.lines() {
            assert_eq!(line.matches("<b>").count(), line.matches("</b>").count(), "{line}");
        }
    }
}

#[tokio::test]
async fn a_long_card_is_trimmed_before_it_is_sent() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    let text = "<b>سرفصل</b> مقدار\n".repeat(600);
    crate::telegram::worker::deliver_reply(&pool, api.as_ref(), &Reply::text(1, text), &ctx).await;
    let sent = api.sent.lock().unwrap().clone();
    let last = &sent.last().unwrap().1;
    assert!(last.chars().count() <= 4096, "delivered {} chars", last.chars().count());
    assert!(last.contains("… (+"), "the trim is marked: {last}");
}

#[test]
fn failure_categories_are_plain_language_and_never_leak_the_raw_error() {
    use super::render::{failure, Failure};
    assert_eq!(Failure::classify("Agent paused or AI configuration changed"), Failure::AiPaused);
    assert_eq!(Failure::classify("AI gate is closed"), Failure::AiPaused);
    assert_eq!(Failure::classify("model_call_limit:day"), Failure::AiPaused);
    assert_eq!(Failure::classify("AI is turned off. Choose a provider on the AI page."), Failure::AiUnavailable);
    assert_eq!(Failure::classify("network problem: connection reset"), Failure::Telegram);
    assert_eq!(Failure::classify("that took too long"), Failure::TimedOut);
    assert_eq!(Failure::classify("the file is not UTF-8 text"), Failure::FileUnreadable);
    // An unrecognised error is never shown verbatim.
    let internal = Failure::classify("unexpected token abc123 in the scoring pipeline");
    assert_eq!(internal, Failure::Internal);
    let text = failure(Locale::En, internal);
    assert!(!text.contains("abc123"), "{text}");
    assert!(text.contains("Check the current state before trying again"), "{text}");
}

// ------------------------------------------------------------------ durable job runner

fn jobs_runner(pool: &SqlitePool, api: Arc<FakeApi>) -> Arc<crate::staff::jobs::JobRunner> {
    let config = crate::staff::jobs::JobRunnerConfig {
        max_concurrent: 2,
        retry_delays: Vec::new(),
        ai_deadline: std::time::Duration::from_secs(5),
        other_deadline: std::time::Duration::from_secs(5),
        soft_ai: std::time::Duration::from_secs(120),
        soft_agent: std::time::Duration::from_secs(300),
        soft_other: std::time::Duration::from_secs(30),
        tick: std::time::Duration::from_millis(10),
        long_wait_after: std::time::Duration::from_secs(30),
        long_wait_every: std::time::Duration::from_secs(15),
    };
    crate::staff::jobs::JobRunner::manual(pool.clone(), api, None, config)
}

fn ctx_with_jobs(staff: Arc<StaffRuntime>, jobs: Arc<crate::staff::jobs::JobRunner>) -> Ctx {
    let mut c = ctx_with(staff);
    c.jobs = Some(jobs);
    c
}

fn job_id(replies: &[Reply]) -> i64 {
    replies
        .iter()
        .find_map(|r| match r {
            Reply::JobStatus { job_id, .. } => Some(*job_id),
            _ => None,
        })
        .expect("a job status reply")
}

#[tokio::test]
async fn a_slow_export_is_enqueued_and_returns_at_once() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![matchmaker(2)]);
    let jobs = jobs_runner(&pool, api.clone());
    let ctx = ctx_with_jobs(rt, jobs.clone());
    english(&pool, 2).await;
    let out = handle_update(&pool, &tap(1, 2, "ex:send:outcomes"), &ctx).await.unwrap();
    assert!(out.iter().any(|r| matches!(r, Reply::JobStatus { .. })), "enqueued, not run inline: {out:?}");
    assert!(out.iter().all(|r| !matches!(r, Reply::Document { .. })), "no file before the job runs");
    let status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE kind='export'").fetch_one(&pool).await.unwrap();
    assert_eq!(status, "queued");
    let id = job_id(&out);
    let check = handle_update(&pool, &tap(10, 2, &format!("jb:s:{id}")), &ctx).await.unwrap();
    assert_eq!(job_id(&check), id);

    assert_eq!(jobs.run_pending().await, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE kind='export'").fetch_one(&pool).await.unwrap();
    assert_eq!(status, "succeeded");
}

#[tokio::test]
async fn malformed_staff_button_gets_one_answer_and_recovery() {
    let pool = test_pool().await;
    let (runtime, _) = runtime(vec![owner(1)]);
    let ctx = ctx_with(runtime);
    for data in ["cf:typo", "ex:send:missing", "jb:s:0", "home:open:future"] {
        let replies = handle_update(&pool, &tap(1, 1, data), &ctx).await.unwrap();
        assert_eq!(replies.iter().filter(|reply| matches!(reply, Reply::AnswerCallback { .. })).count(), 1);
        assert!(replies.iter().any(|reply| matches!(reply, Reply::Menu { keyboard, .. }
            if keyboard.iter().flatten().any(|button| button.callback_data == "home:back"))));
    }
}

#[tokio::test]
async fn staff_worker_failure_shows_reference_without_database_details() {
    let pool = test_pool().await;
    let (runtime, api) = runtime(vec![owner(1)]);
    let ctx = ctx_with(runtime);
    english(&pool, 1).await;
    sqlx::query("DROP TABLE mm_staff_jobs").execute(&pool).await.unwrap();
    crate::telegram::worker::process_update(&pool, api.as_ref(), tap(5, 1, "home:open:agent"), &ctx).await.unwrap();
    let sent = api.sent.lock().unwrap();
    assert!(sent.iter().any(|(_, message)| message.contains("Ref ") && !message.contains("mm_staff_jobs")), "{sent:?}");
}

#[tokio::test]
async fn a_repeat_press_reuses_the_active_job() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let jobs = jobs_runner(&pool, api);
    let ctx = ctx_with_jobs(rt, jobs);
    let first = handle_update(&pool, &tap(1, 1, "ex:send:outcomes"), &ctx).await.unwrap();
    let second = handle_update(&pool, &tap(2, 1, "ex:send:outcomes"), &ctx).await.unwrap();
    assert_eq!(job_id(&first), job_id(&second), "the same status message is re-shown");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_staff_jobs").fetch_one(&pool).await.unwrap();
    assert_eq!(count, 1, "no second job is started");
}

#[tokio::test]
async fn a_queued_job_is_cancelled_outright() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let jobs = jobs_runner(&pool, api);
    let ctx = ctx_with_jobs(rt, jobs.clone());
    let out = handle_update(&pool, &tap(1, 1, "ex:send:outcomes"), &ctx).await.unwrap();
    let id = job_id(&out);
    handle_update(&pool, &tap(2, 1, &format!("jb:c:{id}")), &ctx).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "cancelled");
    assert_eq!(jobs.run_pending().await, 0, "a cancelled job never runs");
}

#[tokio::test]
async fn an_ai_job_without_a_model_fails_with_a_plain_category() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let jobs = jobs_runner(&pool, api);
    let ctx = ctx_with_jobs(rt, jobs.clone());
    let out = handle_update(&pool, &tap(1, 1, "mt:aa:nope"), &ctx).await.unwrap();
    let id = job_id(&out);
    jobs.run_pending().await;
    let (status, category, stage): (String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT status, error_category, stage FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "failed");
    assert!(category.is_some(), "a category is recorded");
    let stage = stage.unwrap_or_default();
    assert!(!stage.contains("Failed:"), "no raw error in the status text: {stage}");
}

#[tokio::test]
async fn restart_requeues_analysis_but_fails_an_interrupted_agent_run() {
    let pool = test_pool().await;
    sqlx::query("INSERT INTO mm_staff_jobs (chat_id, kind, status, created_at, updated_at) VALUES (1, 'ai_analysis', 'running', '2020', '2020')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mm_staff_jobs (chat_id, kind, status, created_at, updated_at) VALUES (1, 'agent_run', 'running', '2020', '2020')")
        .execute(&pool)
        .await
        .unwrap();
    crate::staff::jobs::recover(&pool).await.unwrap();
    let ai: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE kind='ai_analysis'").fetch_one(&pool).await.unwrap();
    let agent: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE kind='agent_run'").fetch_one(&pool).await.unwrap();
    assert_eq!(ai, "queued", "analysis resumes after a restart");
    assert_eq!(agent, "failed", "an interrupted agent run is never applied twice");
}

#[tokio::test]
async fn delivering_a_job_status_stores_its_message_id() {
    let pool = test_pool().await;
    let (rt, api) = runtime(vec![owner(1)]);
    let jobs = jobs_runner(&pool, api.clone());
    let ctx = ctx_with(rt);
    let spec = crate::staff::jobs::JobSpec {
        kind: crate::staff::jobs::JobKind::Export,
        chat_id: 1,
        locale: Locale::En,
        payload: json!({ "which": "outcomes" }),
        dedupe_key: "export:outcomes:1".into(),
        initial_text: "Step 1 of 1: Building the file".into(),
    };
    let reply = jobs.enqueue(spec).await.unwrap();
    let id = job_id(std::slice::from_ref(&reply));
    assert!(crate::telegram::worker::deliver_reply(&pool, api.as_ref(), &reply, &ctx).await);
    let mid: Option<i64> = sqlx::query_scalar("SELECT message_id FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
    assert!(mid.is_some(), "the status message id is stored on the job");
}

#[tokio::test]
async fn a_running_job_does_not_block_another_chats_menu() {
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    *api.download_delay.lock().unwrap() = Some(std::time::Duration::from_millis(800));
    api.files.lock().unwrap().insert("f1".into(), b"Entry one\n\nEntry two\n".to_vec());
    let rt = Arc::new(StaffRuntime::new(api.clone(), vec![owner(1), matchmaker(2)], None));
    let config = crate::staff::jobs::JobRunnerConfig {
        max_concurrent: 2,
        retry_delays: Vec::new(),
        ai_deadline: std::time::Duration::from_secs(30),
        other_deadline: std::time::Duration::from_secs(30),
        soft_ai: std::time::Duration::from_secs(120),
        soft_agent: std::time::Duration::from_secs(300),
        soft_other: std::time::Duration::from_secs(30),
        tick: std::time::Duration::from_millis(10),
        long_wait_after: std::time::Duration::from_secs(30),
        long_wait_every: std::time::Duration::from_secs(15),
    };
    let lifetime = tokio_util::sync::CancellationToken::new();
    let jobs = crate::staff::jobs::JobRunner::spawn(pool.clone(), api.clone(), None, config, lifetime.clone());
    let mut ctx = ctx_with(rt);
    ctx.jobs = Some(jobs.clone());

    let spec = crate::staff::jobs::JobSpec {
        kind: crate::staff::jobs::JobKind::BatchParse,
        chat_id: 1,
        locale: Locale::En,
        payload: json!({ "file_id": "f1", "uid": "u1", "date": 0, "doc_kind": "txt" }),
        dedupe_key: "batch_parse:u1:1".into(),
        initial_text: "Step 1 of 3: Checking the file".into(),
    };
    let reply = jobs.enqueue(spec).await.unwrap();
    let id = job_id(std::slice::from_ref(&reply));

    // Wait until the runner has claimed the job and is inside the slow download.
    let mut running = false;
    for _ in 0..200 {
        let status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
        if status == "running" {
            running = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(running, "the job reached the running state");

    // Another chat's /menu is answered promptly while that job holds the runner.
    let started = std::time::Instant::now();
    let out = handle_update(&pool, &msg(9, 2, "/menu"), &ctx).await.unwrap();
    let elapsed = started.elapsed();
    assert!(!out.is_empty(), "a menu reply");
    assert!(elapsed < std::time::Duration::from_millis(300), "the menu was answered while the job ran: {elapsed:?}");
    let status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "running", "the job was still running when the menu was answered");

    // Let it finish cleanly.
    let mut finished = String::new();
    for _ in 0..300 {
        finished = sqlx::query_scalar("SELECT status FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
        if finished == "succeeded" || finished == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(finished, "succeeded", "the slow job still completed");
    lifetime.cancel();
}

#[test]
fn the_heartbeat_has_no_percentage_and_mentions_long_runs() {
    let short = crate::staff::render::job_still_working(Locale::En, 35, false);
    assert!(short.contains("Still working"), "{short}");
    assert!(!short.contains('%'), "no percentage for model work: {short}");
    let long = crate::staff::render::job_still_working(Locale::En, 200, true);
    assert!(long.contains("taking longer than usual"), "{long}");
    assert!(long.contains("keep using the bot"), "{long}");
    assert!(!long.contains('%'), "{long}");
}

#[tokio::test]
async fn navigation_edits_screens_but_preserves_receipts_and_operations() {
    let pool = test_pool().await;
    let (rt, _) = runtime(vec![owner(1)]);
    let ctx = ctx_with(rt);
    english(&pool, 1).await;
    seed_profile(&pool, "p1", &[("city", Value::Text("Shiraz".into()), Provenance::User)]).await;
    let intake = crate::intake::repo::insert_collecting(
        &pool, crate::intake::segment::SourceKind::Forward, "fw:1:10", 1, "intro", &[], 0
    ).await.unwrap();
    crate::intake::repo::close_collecting(&pool, intake).await.unwrap();
    sqlx::query("INSERT INTO mm_staff_jobs(chat_id, kind, status, created_at, updated_at) VALUES (1, 'agent_run', 'queued', '', '')")
        .execute(&pool).await.unwrap();
    let area = handle_update(&pool, &tap(1, 1, "home:open:profiles"), &ctx).await.unwrap();
    assert!(matches!(&area[1], Reply::Menu { message_id: Some(77), .. }));
    assert!(find_button(&area, "home:back").is_some());
    crate::intake::repo::set_receipt(&pool, intake, 77).await.unwrap();
    let card = handle_update(&pool, &tap(2, 1, "pr:open:p1"), &ctx).await.unwrap();
    assert!(card.iter().any(|reply| matches!(reply, Reply::Send { keyboard: Some(_), .. })));
    assert!(!card.iter().any(|reply| matches!(reply, Reply::Menu { .. })));
    for update in [tap(3, 1, "home:back"), msg(4, 1, "/menu")] {
        let picker = handle_update(&pool, &tap(5, 1, "pr:edit:p1"), &ctx).await.unwrap();
        let field = find_button(&picker, "pr:ef:").unwrap();
        handle_update(&pool, &tap(6, 1, &field), &ctx).await.unwrap();
        let home = handle_update(&pool, &update, &ctx).await.unwrap();
        assert!(texts(&home).contains("unfinished step"));
        assert!(find_button(&home, "home:back").is_none());
        assert!(crate::staff::state::get(&pool, 1).await.unwrap().unwrap().state.is_none());
    }
    assert_eq!(crate::intake::repo::get(&pool, intake).await.unwrap().unwrap().status, "queued");
    let job_status: String = sqlx::query_scalar("SELECT status FROM mm_staff_jobs").fetch_one(&pool).await.unwrap();
    assert_eq!(job_status, "queued");
}

#[tokio::test]
async fn a_new_job_pump_delivers_an_undelivered_final_stage() {
    let pool = test_pool().await;
    let api = Arc::new(FakeApi::default());
    let pump = crate::telegram::status::StatusPump::manual(pool.clone(), api.clone(), crate::telegram::repo::Bot::Staff);
    let runner = crate::staff::jobs::JobRunner::manual(pool.clone(), api.clone(), Some(pump.clone()), Default::default());
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO mm_staff_jobs (chat_id,kind,status,stage,message_id,created_at,updated_at)
         VALUES (1,'agent_run','failed','Please try this again',77,'','') RETURNING id"
    ).fetch_one(&pool).await.unwrap();
    runner.restore_messages().await;
    assert_eq!(pump.process_at(std::time::Instant::now()).await, 1);
    let dirty: i64 = sqlx::query_scalar("SELECT message_dirty FROM mm_staff_jobs WHERE id=?").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(dirty, 0);
}

#[tokio::test]
async fn stranger_cannot_confirm_introduction_payment() {
    let pool = test_pool().await;
    let (staff, _) = runtime(vec![owner(1), matchmaker(2)]);
    let ctx = ctx_with(staff);
    let replies = handle_update(&pool, &tap(1, 500, "pc:a:some-match"), &ctx).await.unwrap();
    assert!(replies.iter().all(|reply| matches!(reply, Reply::AnswerCallback { .. })));
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_audit_log WHERE action='chat_pay_a'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(audits, 0);
}
