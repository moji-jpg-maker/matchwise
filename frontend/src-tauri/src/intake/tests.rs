//! Intake tests: the export importer is idempotent, the queue dedups across sources and by phone, the live
//! collectors accumulate one bundle per person, and `settle_intake` fills a profile from every suggestion without a
//! human step. No model is involved: suggestions are inserted directly so confidence and ambiguity are exact.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use matchmaking_core::autonomy::{Actor, AiGate, AutonomyPolicy, Level};
use matchmaking_core::{Locale, Profile, Provenance, Value};
use serde_json::json;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

use super::import::import_channel;
use super::document::{self, DocError, DocKind, MAX_DOCUMENT_BYTES};
use super::live;
use super::receipt;
use super::repo;
use super::segment::{segment, ForwardOrigin, OriginKind, SegmentConfig, SourceKind, Unit};
use super::worker::{self, Blocked, IntakeWorkerConfig, WorkerDeps};
use crate::ai::backend::{AiError, LlmBackend};
use crate::ai::repo as ai_repo;
use crate::ai::settings::{AiConfig, Mode};
use crate::mm::autonomy::settle_intake_with;
use crate::mm::autonomy_repo::AutonomyRepo;
use crate::mm::intake_repo::IntakeRepo;
use crate::mm::photo_repo::{PhotoRepo, PhotoStore};
use crate::mm::repository::MmRepository;
use crate::staff::{ReloadContext, StaffRuntime};
use crate::telegram::alerts::Alerter;
use crate::telegram::api::{BotInfo, FileInfo, TelegramApi, TgError};
use crate::telegram::types::{Message, Reply};
use crate::telegram::worker::Ctx;

async fn test_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

fn txt(text: &str) -> Value {
    Value::Text(text.into())
}

async fn profile_with(pool: &SqlitePool, id: &str, fields: &[(&str, Value, Provenance)]) {
    let mut profile = Profile::new(id);
    for (key, value, source) in fields {
        profile.set(key, value.clone(), *source);
    }
    MmRepository::insert_profile(pool, &profile).await.unwrap();
}

// ------------------------------------------------------------------ import idempotency

fn write_export(dir: &std::path::Path, json: &str) {
    fs::create_dir_all(dir.join("photos")).unwrap();
    fs::write(dir.join("photos/a.jpg"), b"jpeg").unwrap();
    fs::write(dir.join("result.json"), json).unwrap();
}

const EXPORT_JSON: &str = r#"{
    "id": 1234567890,
    "messages": [
        {"id": 1, "type": "message", "date_unixtime": "1000", "text": "Sara, 30, Tehran", "photo": "photos/a.jpg"},
        {"id": 2, "type": "message", "date_unixtime": "2000", "text": "Reza, 40, Shiraz"}
    ]
}"#;

async fn queued_total(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn re_running_the_import_adds_no_rows() {
    let pool = test_pool().await;
    let dir = tempfile::tempdir().unwrap();
    write_export(dir.path(), EXPORT_JSON);

    let first = import_channel(&pool, dir.path(), false).await.unwrap();
    assert_eq!(first.inserted, 2);
    assert_eq!(first.duplicates, 0);
    assert_eq!(queued_total(&pool).await, 2);

    let again = import_channel(&pool, dir.path(), false).await.unwrap();
    assert_eq!(again.inserted, 0, "a second import must not add rows");
    assert_eq!(again.duplicates, 2, "both bundles are already queued");
    assert_eq!(queued_total(&pool).await, 2);
}

#[tokio::test]
async fn a_dry_run_writes_nothing() {
    let pool = test_pool().await;
    let dir = tempfile::tempdir().unwrap();
    write_export(dir.path(), EXPORT_JSON);

    let report = import_channel(&pool, dir.path(), true).await.unwrap();
    assert!(report.dry_run);
    assert_eq!(report.bundles, 2);
    assert_eq!(report.inserted, 2, "the dry run reports what it would add");
    assert_eq!(queued_total(&pool).await, 0, "the dry run writes nothing");
}

#[tokio::test]
async fn photos_posted_before_their_profile_stay_with_it_through_the_importer() {
    let pool = test_pool().await;
    let dir = tempfile::tempdir().unwrap();
    // Sara, then Reza's photo 50 s later, then Reza 2 s after the photo. Greedy joining gave the photo to Sara.
    write_export(
        dir.path(),
        r#"{
            "id": 1234567890,
            "messages": [
                {"id": 1, "type": "message", "date_unixtime": "1000", "text": "Sara, 30, Tehran"},
                {"id": 2, "type": "message", "date_unixtime": "1050", "photo": "photos/a.jpg"},
                {"id": 3, "type": "message", "date_unixtime": "1052", "text": "Reza, 40, Shiraz"}
            ]
        }"#,
    );

    let report = import_channel(&pool, dir.path(), false).await.unwrap();
    assert_eq!(report.bundles, 2);
    assert_eq!(report.orphans, 0);
    assert_eq!(report.association.by_gap, 1, "the photo was placed by the gap before it");
    assert_eq!(report.association.unplaced, 0);

    let sara = repo::find_by_source_key(&pool, "ch:-1001234567890:1").await.unwrap().unwrap();
    let reza = repo::find_by_source_key(&pool, "ch:-1001234567890:2").await.unwrap().unwrap();
    assert!(sara.photos.is_empty(), "Sara must not receive Reza's photo");
    assert_eq!(reza.photos.len(), 1);
    assert!(reza.text.starts_with("Reza"));
}

// ------------------------------------------------------------------ dedup

#[tokio::test]
async fn a_forward_of_an_exported_channel_post_is_skipped() {
    let pool = test_pool().await;

    let export_unit = Unit {
        message_id: 7,
        date: 1000,
        media_group_id: None,
        text: Some("Sara, 30, Tehran".into()),
        photos: vec![],
        origin: None,
    };
    let export_bundle = segment(&[export_unit], &SegmentConfig::new(SourceKind::Export, 0).with_channel(1234567890))
        .pop()
        .unwrap();
    assert_eq!(export_bundle.source_key, "ch:-1001234567890:7");
    assert!(repo::insert_bundle(&pool, &export_bundle, None).await.unwrap().inserted);

    let forward_unit = Unit {
        message_id: 50,
        date: 1000,
        media_group_id: None,
        text: Some("Sara, 30, Tehran".into()),
        photos: vec![],
        origin: Some(ForwardOrigin {
            kind: OriginKind::Channel,
            chat_id: Some(1234567890),
            message_id: Some(7),
            date: Some(1000),
        }),
    };
    let forward_bundle = segment(&[forward_unit], &SegmentConfig::new(SourceKind::Forward, -200)).pop().unwrap();
    assert_eq!(forward_bundle.source_key, export_bundle.source_key, "the forward shares the export's key");

    let outcome = repo::insert_bundle(&pool, &forward_bundle, Some(-200)).await.unwrap();
    assert!(outcome.duplicate && !outcome.inserted, "the forwarded post must not create a second row");
    assert_eq!(queued_total(&pool).await, 1);
}

#[tokio::test]
async fn the_same_normalized_text_is_skipped() {
    let pool = test_pool().await;

    let first = segment(
        &[Unit { message_id: 1, date: 1000, media_group_id: None, text: Some("Mina, 28, Yazd".into()), photos: vec![], origin: None }],
        &SegmentConfig::new(SourceKind::Forward, -1),
    )
    .pop()
    .unwrap();
    let second = segment(
        &[Unit { message_id: 2, date: 2000, media_group_id: None, text: Some("  mina,   28,   yazd ".into()), photos: vec![], origin: None }],
        &SegmentConfig::new(SourceKind::Forward, -1),
    )
    .pop()
    .unwrap();
    assert_ne!(first.source_key, second.source_key, "different posts, different keys");

    assert!(repo::insert_bundle(&pool, &first, Some(-1)).await.unwrap().inserted);
    let outcome = repo::insert_bundle(&pool, &second, Some(-1)).await.unwrap();
    assert!(outcome.duplicate && !outcome.inserted, "the same person pasted twice is one row");
    assert_eq!(queued_total(&pool).await, 1);
}

#[tokio::test]
async fn a_phone_match_flags_the_pair_and_keeps_both_active() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[("phone", txt("+98 912 345 6789"), Provenance::User)]).await;
    profile_with(&pool, "p2", &[("phone", txt("09123456789"), Provenance::User)]).await;

    let other = repo::phone_match(&pool, "p2", "09123456789").await.unwrap();
    assert_eq!(other.as_deref(), Some("p1"), "the same number normalizes equal");
    repo::insert_flag(&pool, "p2", other.as_deref().unwrap(), "phone").await.unwrap();

    let flags = repo::open_flags(&pool).await.unwrap();
    assert_eq!(flags.len(), 1);
    assert_eq!(flags[0].reason, "phone");

    // Both profiles stay active; the flag is only for the operator.
    for id in ["p1", "p2"] {
        let stored = MmRepository::get_profile(&pool, id).await.unwrap().unwrap();
        assert_eq!(stored.status, "active");
    }
}

#[tokio::test]
async fn flag_phone_duplicate_raises_one_flag_and_keeps_both_active() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[("phone", txt("+98 912 345 6789"), Provenance::User)]).await;
    profile_with(&pool, "p2", &[("phone", txt("09123456789"), Provenance::User)]).await;
    profile_with(&pool, "p3", &[("full_name", txt("No phone"), Provenance::User)]).await;

    assert!(repo::flag_phone_duplicate(&pool, "p2").await.unwrap());
    // Calling it again is idempotent: the open flag is not duplicated.
    assert!(repo::flag_phone_duplicate(&pool, "p2").await.unwrap());
    assert_eq!(repo::open_flags(&pool).await.unwrap().len(), 1);
    assert!(!repo::flag_phone_duplicate(&pool, "p3").await.unwrap(), "a profile without a phone is not flagged");

    for id in ["p1", "p2"] {
        assert_eq!(MmRepository::get_profile(&pool, id).await.unwrap().unwrap().status, "active");
    }
}

// ------------------------------------------------------------------ live accumulation

fn message(id: i64, chat: i64, date: i64, text: Option<&str>, photo: Option<&str>) -> Message {
    let mut value = json!({
        "message_id": id,
        "date": date,
        "from": {"id": chat, "is_bot": false},
        "chat": {"id": chat, "type": "private"},
    });
    if let Some(text) = text {
        value["text"] = json!(text);
    }
    if let Some(file_id) = photo {
        value["photo"] = json!([{"file_id": file_id, "width": 800, "height": 800, "file_size": 90_000}]);
    }
    serde_json::from_value(value).unwrap()
}

fn receipts(replies: &[Reply]) -> Vec<(i64, Option<i64>, String)> {
    replies
        .iter()
        .filter_map(|r| match r {
            Reply::Receipt { queue_id, message_id, text, .. } => Some((*queue_id, *message_id, text.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_text_and_photos_accumulate_into_one_queued_bundle() {
    let pool = test_pool().await;
    let chat = -200;
    crate::staff::state::set_locale(&pool, chat, Locale::En).await.unwrap();

    let first = live::collect_staff_message(&pool, chat, &message(1, chat, 1000, Some("Sara, 30"), None)).await.unwrap();
    let (queue_id, message_id, text) = receipts(&first).pop().unwrap();
    assert_eq!(message_id, None, "the first receipt has no message yet");
    assert!(text.contains("Collecting"));

    // The worker remembers the receipt message id; later edits reuse it.
    repo::set_receipt(&pool, queue_id, 500).await.unwrap();
    let second = live::collect_staff_message(&pool, chat, &message(2, chat, 1005, None, Some("file-1"))).await.unwrap();
    let (same_id, message_id, _) = receipts(&second).pop().unwrap();
    assert_eq!(same_id, queue_id, "the photo joins the open bundle");
    assert_eq!(message_id, Some(500), "the receipt is edited in place");

    let closed = repo::close_quiet(&pool, 20, 1030).await.unwrap();
    assert_eq!(closed, vec![queue_id]);
    let row = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(row.status, "queued");
    assert_eq!(row.text, "Sara, 30");
    assert_eq!(row.photos, vec!["file-1".to_string()]);
}

#[tokio::test]
async fn a_photo_bundle_with_no_text_closes_as_orphan() {
    let pool = test_pool().await;
    let chat = -201;
    crate::staff::state::set_locale(&pool, chat, Locale::Fa).await.unwrap();
    let replies = live::collect_staff_message(&pool, chat, &message(1, chat, 1000, None, Some("file-1"))).await.unwrap();
    let (queue_id, _, text) = receipts(&replies).pop().unwrap();
    assert!(text.contains("منتظر متن معرفی"), "the first receipt waits for text: {text}");

    repo::close_quiet(&pool, 20, 1030).await.unwrap();
    let row = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(row.status, "orphan", "photos with no text never become a profile");
    let closed = receipt::closed_text(Locale::Fa, &row, None);
    assert!(closed.contains("ذخیره نشد"), "the orphan receipt says nothing was saved: {closed}");
    assert!(!closed.contains("در صف") && !closed.contains("Queued"), "it is never called queued: {closed}");
    let keyboard = receipt::closed_keyboard(Locale::Fa, &row).expect("the orphan receipt offers a find button");
    assert!(keyboard.iter().flatten().any(|b| b.callback_data == "pr:find:0"), "{keyboard:?}");
    let photos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profile_photos").fetch_one(&pool).await.unwrap();
    assert_eq!(photos, 0, "nothing was saved for an orphan");
}

#[tokio::test]
async fn a_second_text_starts_a_new_person_and_queues_the_first() {
    let pool = test_pool().await;
    let chat = -202;
    crate::staff::state::set_locale(&pool, chat, Locale::En).await.unwrap();
    let first = live::collect_staff_message(&pool, chat, &message(1, chat, 1000, Some("Sara, 30"), None)).await.unwrap();
    let (first_id, _, _) = receipts(&first).pop().unwrap();

    let second = live::collect_staff_message(&pool, chat, &message(2, chat, 1001, Some("Reza, 40"), None)).await.unwrap();
    let got = receipts(&second);
    assert!(got.iter().any(|(id, _, text)| *id == first_id && text.contains("Queued")), "the first person is queued");
    let (second_id, _, _) = got.last().unwrap();
    assert_ne!(*second_id, first_id);

    assert_eq!(repo::get(&pool, first_id).await.unwrap().unwrap().status, "queued");
    assert_eq!(repo::get(&pool, *second_id).await.unwrap().unwrap().status, "collecting");
}

#[tokio::test]
async fn a_second_photo_outside_the_window_closes_the_first_as_an_orphan() {
    let pool = test_pool().await;
    let chat = -203;
    crate::staff::state::set_locale(&pool, chat, Locale::Fa).await.unwrap();
    let first = live::collect_staff_message(&pool, chat, &message(1, chat, 1000, None, Some("file-1"))).await.unwrap();
    let (first_id, _, _) = receipts(&first).pop().unwrap();

    let second = live::collect_staff_message(&pool, chat, &message(2, chat, 1030, None, Some("file-2"))).await.unwrap();
    let closed = second
        .iter()
        .find_map(|r| match r {
            Reply::Receipt { queue_id, text, keyboard, .. } if *queue_id == first_id => Some((text.clone(), keyboard.clone())),
            _ => None,
        })
        .expect("the first row is closed with a receipt");
    assert!(closed.0.contains("ذخیره نشد"), "the closed row says it was not saved: {}", closed.0);
    assert!(
        closed.1.unwrap().iter().flatten().any(|b| b.callback_data == "pr:find:0"),
        "the orphan receipt offers the find button"
    );
    assert_eq!(repo::get(&pool, first_id).await.unwrap().unwrap().status, "orphan");
}

#[tokio::test]
async fn a_persian_chat_gets_persian_receipts() {
    let pool = test_pool().await;
    let chat = -204;
    crate::staff::state::set_locale(&pool, chat, Locale::Fa).await.unwrap();
    let replies = live::collect_staff_message(&pool, chat, &message(1, chat, 1000, Some("سارا، ۳۰"), None)).await.unwrap();
    let (queue_id, _, text) = receipts(&replies).pop().unwrap();
    assert!(text.contains("در حال جمع‌آوری"), "{text}");
    repo::close_quiet(&pool, 20, 1030).await.unwrap();
    let row = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(row.status, "queued");
    assert!(receipt::closed_text(Locale::Fa, &row, None).contains("در صف ساخت پروفایل"), "the queued receipt is Persian");
}

#[test]
fn the_created_receipt_warns_when_fewer_photos_were_saved() {
    let (text, _) = receipt::created_text(Locale::En, "p1", "Sara", 3, 2, 1, false);
    assert!(text.contains("1 photo") && text.contains("not saved"), "{text}");
    let (text, _) = receipt::created_text(Locale::Fa, "p1", "سارا", 3, 2, 1, false);
    assert!(text.contains("ذخیره نشد"), "{text}");
    let (text, _) = receipt::created_text(Locale::En, "p1", "Sara", 3, 2, 2, false);
    assert!(!text.contains("not saved"), "no warning when every photo was saved: {text}");
}

struct NoApi;

#[async_trait]
impl TelegramApi for NoApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 7, username: "staff_bot".into() })
    }
    async fn get_updates(&self, _offset: i64, _timeout_secs: u32) -> Result<Vec<crate::telegram::types::Update>, TgError> {
        Ok(vec![])
    }
    async fn send_message(&self, _chat_id: i64, _html: &str, _keyboard: Option<&crate::telegram::types::Keyboard>) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn answer_callback(&self, _id: &str, _text: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _chat_id: i64, _message_id: i64, _keyboard: Option<&crate::telegram::types::Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
    async fn get_file(&self, _file_id: &str) -> Result<FileInfo, TgError> {
        Err(TgError::BadRequest("none".into()))
    }
    async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
        Err(TgError::BadRequest("none".into()))
    }
}

fn ctx_with_channels(channels: Vec<i64>) -> Ctx {
    let mut config = crate::runtime::config::RuntimeConfig::default();
    config.intake.enabled = true;
    config.intake.channels = channels;
    let reload = ReloadContext::new(Arc::new(Mutex::new(config)), None, None, BTreeMap::new());
    let staff = Arc::new(StaffRuntime::new(Arc::new(NoApi), vec![], Some(reload)));
    Ctx {
        status: Default::default(),
        admin_chat_id: 0,
        state: Default::default(),
        store: crate::mm::photo_repo::PhotoStore::new(std::env::temp_dir().join("mm_intake_live_test_photos")),
        bot: crate::telegram::repo::Bot::Staff,
        staff: Some(staff),
        jobs: None,
        pump: None,
    }
}

#[tokio::test]
async fn posts_from_a_non_allowlisted_channel_are_ignored() {
    let pool = test_pool().await;
    let ctx = ctx_with_channels(vec![-100777]);
    let post = message(1, -100999, 1000, Some("Sara, 30"), None);

    let replies = live::handle_channel_post(&pool, &ctx, &post).await.unwrap();
    assert!(replies.is_empty(), "a channel that is not on the list is ignored");
    assert_eq!(queued_total(&pool).await, 0);
}

#[tokio::test]
async fn channel_posts_are_ignored_when_intake_is_off() {
    let pool = test_pool().await;
    let ctx = ctx_with_channels(vec![-100777]);
    // Switch intake off through the same handle a reload would change.
    if let Some(staff) = &ctx.staff {
        if let Some(reload) = staff.reload() {
            reload.config.lock().unwrap().intake.enabled = false;
        }
    }
    let post = message(1, -100777, 1000, Some("Sara, 30"), None);

    let replies = live::handle_channel_post(&pool, &ctx, &post).await.unwrap();
    assert!(replies.is_empty(), "intake is off, so even an allowlisted channel is ignored");
    assert_eq!(queued_total(&pool).await, 0);
}

#[tokio::test]
async fn an_allowlisted_channel_post_is_queued() {
    let pool = test_pool().await;
    let channel = -100777;
    let ctx = ctx_with_channels(vec![channel]);
    let post = message(1, channel, 1000, Some("Sara, 30"), Some("file-1"));

    let replies = live::handle_channel_post(&pool, &ctx, &post).await.unwrap();
    let (queue_id, _, _) = receipts(&replies).pop().unwrap();

    repo::close_quiet(&pool, 20, 1200).await.unwrap();
    let row = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(row.status, "queued");
    assert_eq!(row.source_kind, "channel");
    assert_eq!(row.source_key, format!("ch:{channel}:1"));
}

// ------------------------------------------------------------------ settle_intake auto-fill

async fn run_with(pool: &SqlitePool, suggestions: &[(&str, Value, f64, bool, &str)]) -> i64 {
    let run = ai_repo::insert_run(pool, Some("p1"), None, "extract", "rules", "rules", false, "h", None, &json!({})).await.unwrap();
    for (field, value, confidence, conflict, source) in suggestions {
        ai_repo::insert_suggestion(pool, "p1", run, "field", field, &json!(value), "evidence", *confidence, *conflict, "model", source)
            .await
            .unwrap();
    }
    run
}

async fn suggestion_status(pool: &SqlitePool, run: i64, field: &str, source: &str) -> String {
    ai_repo::suggestions_for_run(pool, run)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.field == field && row.source == source)
        .unwrap()
        .status
}

async fn field_of(pool: &SqlitePool, field: &str) -> Option<matchmaking_core::profile::Entry> {
    MmRepository::get_profile(pool, "p1").await.unwrap().unwrap().profile.fields.get(field).cloned()
}

async fn settle(pool: &SqlitePool, run: i64, policy: &AutonomyPolicy, gate: AiGate) -> usize {
    settle_intake_with(pool, "p1", run, policy, gate, Actor::System).await.unwrap()
}

#[tokio::test]
async fn every_low_confidence_and_ambiguous_suggestion_is_applied_and_undoable() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[("about", txt("existing"), Provenance::AiInferred)]).await;
    let run = run_with(
        &pool,
        &[("city", txt("Tehran"), 0.20, true, "ai"), ("occupation", txt("Nurse"), 0.30, true, "rule")],
    )
    .await;

    let accepted = settle(&pool, run, &AutonomyPolicy::preset(Level::L2Supervised), AiGate::Open).await;
    assert_eq!(accepted, 2, "intake skips the confidence threshold and ambiguity");
    assert_eq!(field_of(&pool, "city").await.unwrap().value, txt("Tehran"));
    assert_eq!(field_of(&pool, "occupation").await.unwrap().source, Provenance::RuleExtracted);

    let actions = AutonomyRepo::active_actions(&pool, "p1").await.unwrap();
    assert_eq!(actions.len(), 2, "each applied field is an undoable action");
    assert!(actions.iter().any(|a| a.field == "city"));
}

#[tokio::test]
async fn a_human_value_is_never_overwritten() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[("city", txt("Shiraz"), Provenance::User)]).await;
    let run = run_with(&pool, &[("city", txt("Tehran"), 0.99, false, "ai")]).await;

    let accepted = settle(&pool, run, &AutonomyPolicy::preset(Level::L2Supervised), AiGate::Open).await;
    assert_eq!(accepted, 0);
    assert_eq!(field_of(&pool, "city").await.unwrap().value, txt("Shiraz"), "the person's value wins");
    assert_eq!(suggestion_status(&pool, run, "city", "ai").await, "pending", "the suggestion stays for review");
}

#[tokio::test]
async fn the_highest_confidence_wins_and_ai_wins_a_tie() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[]).await;
    let run = run_with(
        &pool,
        &[
            ("city", txt("Low"), 0.40, false, "ai"),
            ("city", txt("High"), 0.90, false, "rule"),
            ("occupation", txt("Rule"), 0.50, false, "rule"),
            ("occupation", txt("Ai"), 0.50, false, "ai"),
        ],
    )
    .await;

    let accepted = settle(&pool, run, &AutonomyPolicy::preset(Level::L2Supervised), AiGate::Open).await;
    assert_eq!(accepted, 2, "one value per field");
    assert_eq!(field_of(&pool, "city").await.unwrap().value, txt("High"), "highest confidence wins");
    assert_eq!(field_of(&pool, "occupation").await.unwrap().value, txt("Ai"), "AI wins a tie");
    assert_eq!(field_of(&pool, "occupation").await.unwrap().source, Provenance::AiInferred);
    assert_eq!(suggestion_status(&pool, run, "city", "ai").await, "pending", "the losing suggestion stays pending");
}

#[tokio::test]
async fn a_paused_policy_holds_every_suggestion() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[]).await;
    let run = run_with(&pool, &[("city", txt("Tehran"), 0.99, false, "ai")]).await;

    let mut policy = AutonomyPolicy::preset(Level::L2Supervised);
    policy.paused = true;
    let accepted = settle(&pool, run, &policy, AiGate::Open).await;
    assert_eq!(accepted, 0);
    assert!(field_of(&pool, "city").await.is_none());
    assert_eq!(suggestion_status(&pool, run, "city", "ai").await, "pending");
}

#[tokio::test]
async fn a_closed_ai_gate_holds_every_suggestion() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[]).await;
    let run = run_with(&pool, &[("city", txt("Tehran"), 0.99, false, "ai")]).await;

    let accepted = settle(&pool, run, &AutonomyPolicy::preset(Level::L2Supervised), AiGate::Closed).await;
    assert_eq!(accepted, 0);
    assert!(field_of(&pool, "city").await.is_none());
}

#[tokio::test]
async fn a_preference_suggestion_is_applied_too() {
    let pool = test_pool().await;
    profile_with(&pool, "p1", &[]).await;
    let run = ai_repo::insert_run(&pool, Some("p1"), None, "extract", "rules", "rules", false, "h", None, &json!({})).await.unwrap();
    let preference = json!({
        "condition": {"field": "city", "op": "eq", "value": "Tehran"},
        "strength": "preferred",
        "importance": 3
    });
    ai_repo::insert_suggestion(&pool, "p1", run, "preference", "city", &preference, "evidence", 0.5, false, "model", "ai")
        .await
        .unwrap();

    let accepted = settle(&pool, run, &AutonomyPolicy::preset(Level::L2Supervised), AiGate::Open).await;
    assert_eq!(accepted, 1);
    let prefs = MmRepository::get_preferences(&pool, "p1").await.unwrap();
    assert_eq!(prefs.len(), 1, "the preference was saved");
    assert_eq!(prefs[0].condition.field, "city");
}

// ------------------------------------------------------------------ worker end-to-end

/// A 1×1 PNG, enough for `infer` to recognise an image.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00,
    0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00,
    0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01,
    0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// A staff API that hands back one PNG and records the receipt edits.
struct PhotoApi {
    edits: Mutex<Vec<(i64, i64, String)>>,
}

#[async_trait]
impl TelegramApi for PhotoApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 7, username: "staff_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<crate::telegram::types::Update>, TgError> {
        Ok(vec![])
    }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&crate::telegram::types::Keyboard>) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn answer_callback(&self, _id: &str, _t: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&crate::telegram::types::Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, _k: Option<&crate::telegram::types::Keyboard>) -> Result<(), TgError> {
        self.edits.lock().unwrap().push((chat_id, message_id, html.to_string()));
        Ok(())
    }
    async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError> {
        Ok(FileInfo { file_id: file_id.into(), file_path: "photos/p.png".into(), file_size: Some(PNG.len() as i64) })
    }
    async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
        Ok(PNG.to_vec())
    }
}

/// A model that fills every field it is asked about with one low-confidence value quoted from the text.
struct ScriptedModel;

#[async_trait]
impl LlmBackend for ScriptedModel {
    async fn complete(&self, _system: &str, user: &str, _json: bool) -> Result<String, AiError> {
        let mut fields = serde_json::Map::new();
        for line in user.lines() {
            let Some(rest) = line.trim_start().strip_prefix("- ") else { continue };
            let Some(key) = rest.split_whitespace().next() else { continue };
            if key.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                fields.insert(key.to_string(), json!({"value": "nurse", "evidence": "nurse", "confidence": 0.05}));
            }
        }
        Ok(json!({ "fields": fields }).to_string())
    }
}

fn local_ai() -> AiConfig {
    AiConfig { provider: "ollama".into(), model: "m".into(), base_url: "http://localhost:11434".into(), local_include_sensitive: true }
}

fn local_mode() -> Mode {
    Mode { is_cloud: false, include_sensitive: true }
}

/// A pool with the AI gate open and the autonomy level at L2, so intake may apply what it extracts.
async fn worker_pool() -> SqlitePool {
    let pool = test_pool().await;
    crate::ai::settings::save_config(&pool, &local_ai()).await.unwrap();
    AutonomyRepo::save_policy(&pool, &AutonomyPolicy::preset(Level::L2Supervised)).await.unwrap();
    pool
}

fn worker_deps(pool: &SqlitePool, api: Arc<PhotoApi>, model_calls_per_day: u32) -> WorkerDeps {
    WorkerDeps {
        pool: pool.clone(),
        store: PhotoStore::new(std::env::temp_dir().join(format!("mm_intake_worker_{}", uuid::Uuid::new_v4()))),
        staff_api: Some(api),
        alerter: Arc::new(Alerter::new(pool.clone(), Arc::new(NoApi), vec![1], true, std::time::Duration::from_secs(3600))),
        config: IntakeWorkerConfig { concurrency: 1, model_calls_per_day, max_attempts: 3, ..Default::default() },
        status: None,
    }
}

async fn enqueue_forward(pool: &SqlitePool, photos: Vec<String>) -> i64 {
    let bundle = super::segment::Bundle {
        source_kind: SourceKind::Forward,
        source_key: format!("fw:-1:{}", uuid::Uuid::new_v4().simple()),
        first_message_id: 1,
        first_at: 1_000,
        last_at: 1_000,
        text: "Sara is 30, lives in Tehran and works as a nurse.".into(),
        photos,
        dropped_photos: 0,
        text_truncated: false,
        orphan: false,
    };
    repo::insert_bundle(pool, &bundle, Some(-1)).await.unwrap().id.unwrap()
}

#[tokio::test]
async fn a_forward_becomes_an_active_profile_with_photos_and_matching_queued() {
    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let deps = worker_deps(&pool, api.clone(), 5000);
    let queue_id = enqueue_forward(&pool, vec!["file-1".into()]).await;
    // A live bundle already has a receipt message the worker edits in place.
    repo::set_receipt(&pool, queue_id, 500).await.unwrap();

    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::process_row_with(&deps, &row, &local_ai(), local_mode(), &ScriptedModel).await.unwrap();

    let done = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(done.status, "done");
    let profile_id = done.profile_id.clone().expect("a profile was created");
    let stored = MmRepository::get_profile(&pool, &profile_id).await.unwrap().unwrap();
    assert_eq!(stored.status, "active");
    assert!(!stored.profile.fields.is_empty(), "the low-confidence model suggestions were applied");
    assert_eq!(PhotoRepo::count(&pool, &profile_id).await.unwrap(), 1, "the forwarded photo was attached");

    let work: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_work WHERE profile_id=? AND reason='intake_batch'")
        .bind(&profile_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(work, 1, "the profile was handed to the matching scheduler");

    assert!(!AutonomyRepo::active_actions(&pool, &profile_id).await.unwrap().is_empty(), "every applied field is undoable");
    let ai_accepted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_ai_suggestions WHERE profile_id=? AND source='ai' AND status='accepted'")
        .bind(&profile_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(ai_accepted > 0, "a low-confidence AI suggestion was applied by intake");
    assert!(!api.edits.lock().unwrap().is_empty(), "the receipt was edited to Created");
}

#[tokio::test]
async fn a_failure_retries_then_ends_failed() {
    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let deps = worker_deps(&pool, api, 5000);
    let queue_id = enqueue_forward(&pool, vec![]).await;

    // A first failure goes back to the queue.
    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::handle_failure(&deps, &row, "boom").await;
    assert_eq!(repo::get(&pool, queue_id).await.unwrap().unwrap().status, "queued");

    // At the attempt limit it ends failed with the error.
    sqlx::query("UPDATE mm_intake_queue SET status='processing', attempts=3 WHERE id=?")
        .bind(queue_id)
        .execute(&pool)
        .await
        .unwrap();
    let row = repo::get(&pool, queue_id).await.unwrap().unwrap();
    worker::handle_failure(&deps, &row, "boom").await;
    let failed = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn an_exhausted_budget_holds_the_queue() {
    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let deps = worker_deps(&pool, api, 1);
    // One intake extraction run already happened today.
    profile_with(&pool, "p1", &[]).await;
    sqlx::query("INSERT INTO mm_intake_notes (profile_id, org_id, batch_id, note_text, label, created_at) VALUES ('p1','default','intake:1','x','Intake',?)")
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    ai_repo::insert_run(&pool, Some("p1"), None, "extract", "m", "m", false, "h", None, &json!({})).await.unwrap();

    assert_eq!(worker::block_reason(&deps).await, Blocked::Budget);

    // While blocked the loop does not claim, so the row stays queued.
    let queue_id = enqueue_forward(&pool, vec![]).await;
    if worker::block_reason(&deps).await == Blocked::Ready {
        let _ = repo::claim_next(&pool).await;
    }
    assert_eq!(repo::get(&pool, queue_id).await.unwrap().unwrap().status, "queued");
}

#[tokio::test]
async fn a_restart_mid_processing_resumes_without_a_second_profile() {
    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let deps = worker_deps(&pool, api, 5000);
    let queue_id = enqueue_forward(&pool, vec![]).await;

    // A crash left the row processing after the profile and its note were already written.
    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    let profile = Profile::new("existing");
    IntakeRepo::insert_profile_with_note(&pool, &profile, "intake:1", "Sara is 30, lives in Tehran and works as a nurse.", "Intake")
        .await
        .unwrap();
    repo::set_profile(&pool, row.id, "existing").await.unwrap();

    assert_eq!(repo::reset_processing(&pool).await.unwrap(), 1);
    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::process_row_with(&deps, &row, &local_ai(), local_mode(), &ScriptedModel).await.unwrap();

    let profiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_profiles").fetch_one(&pool).await.unwrap();
    assert_eq!(profiles, 1, "resume reused the profile it had already created");
    let done = repo::get(&pool, queue_id).await.unwrap().unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(done.profile_id.as_deref(), Some("existing"));
}

// ------------------------------------------------------------------ document intake

async fn source_keys(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT source_key FROM mm_intake_queue ORDER BY source_key").fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn a_txt_file_queues_one_row_per_person_and_keeps_a_heading() {
    let pool = test_pool().await;
    let bytes = b"Sara, 30, Tehran\n---\n# Reza\nReza, 40, Shiraz\n---\nMina, 28, Yazd";
    let parsed = document::parse_document(DocKind::Txt, bytes).unwrap();
    let report = document::enqueue_document(&pool, -5, "uniq-txt", 1_000, parsed).await.unwrap();
    assert_eq!(report.queued, 3);
    assert_eq!(report.skipped, 0);
    assert_eq!(queued_total(&pool).await, 3);
    let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM mm_intake_queue ORDER BY source_key").fetch_all(&pool).await.unwrap();
    assert!(texts.iter().any(|t| t == "Reza\nReza, 40, Shiraz"), "the heading reaches the text: {texts:?}");
    assert_eq!(source_keys(&pool).await, vec!["doc:uniq-txt:1", "doc:uniq-txt:2", "doc:uniq-txt:3"]);
}

#[tokio::test]
async fn a_txt_file_with_blank_line_blocks_queues_one_row_per_person() {
    let pool = test_pool().await;
    let parsed = document::parse_document(DocKind::Txt, b"Sara, 30\n\nReza, 40\n\nMina, 28").unwrap();
    let report = document::enqueue_document(&pool, -5, "uniq-blocks", 1_000, parsed).await.unwrap();
    assert_eq!(report.queued, 3);
    assert_eq!(queued_total(&pool).await, 3);
}

#[tokio::test]
async fn a_json_array_of_strings_queues_one_row_per_item() {
    let pool = test_pool().await;
    let parsed = document::parse_document(DocKind::Json, br#"["Sara, 30", "Reza, 40"]"#).unwrap();
    let report = document::enqueue_document(&pool, -5, "uniq-json", 1_000, parsed).await.unwrap();
    assert_eq!(report.queued, 2);
    assert_eq!(queued_total(&pool).await, 2);
}

#[tokio::test]
async fn malformed_or_non_array_json_is_refused_and_writes_nothing() {
    let pool = test_pool().await;
    assert!(matches!(document::parse_document(DocKind::Json, b"[{\"oops\": true}"), Err(DocError::Invalid(_))));
    assert!(matches!(document::parse_document(DocKind::Json, b"{\"not\": \"an array\"}"), Err(DocError::Invalid(_))));
    assert_eq!(queued_total(&pool).await, 0);
}

#[tokio::test]
async fn an_oversized_or_non_utf8_file_is_refused_and_a_bom_is_accepted() {
    let pool = test_pool().await;
    let big = vec![b'a'; MAX_DOCUMENT_BYTES + 1];
    assert_eq!(document::parse_document(DocKind::Txt, &big), Err(DocError::TooLarge));
    assert_eq!(document::parse_document(DocKind::Txt, &[0xff, 0xfe, 0x00]), Err(DocError::NotUtf8));
    assert_eq!(queued_total(&pool).await, 0);

    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice(b"Sara, 30");
    let parsed = document::parse_document(DocKind::Txt, &with_bom).unwrap();
    assert_eq!(parsed.entries[0].text, "Sara, 30", "the BOM is stripped");
}

#[tokio::test]
async fn re_uploading_the_same_file_adds_nothing_and_a_different_file_with_same_text_is_skipped() {
    let pool = test_pool().await;
    let first = document::parse_document(DocKind::Txt, b"Sara, 30\n---\nReza, 40").unwrap();
    let report = document::enqueue_document(&pool, -5, "same-uid", 1_000, first).await.unwrap();
    assert_eq!(report.queued, 2);

    let again = document::parse_document(DocKind::Txt, b"Sara, 30\n---\nReza, 40").unwrap();
    let report = document::enqueue_document(&pool, -5, "same-uid", 1_000, again).await.unwrap();
    assert_eq!(report.queued, 0);
    assert_eq!(report.skipped, 2, "the same source keys are already queued");
    assert_eq!(queued_total(&pool).await, 2);

    let other = document::parse_document(DocKind::Txt, b"Sara, 30\n---\nReza, 40").unwrap();
    let report = document::enqueue_document(&pool, -5, "other-uid", 1_000, other).await.unwrap();
    assert_eq!(report.queued, 0);
    assert_eq!(report.skipped, 2, "the same text under a different file is skipped by hash");
    assert_eq!(queued_total(&pool).await, 2);
}

#[tokio::test]
async fn empty_entries_are_dropped_and_source_indexes_stay_the_same() {
    let pool = test_pool().await;
    let parsed = document::parse_document(DocKind::Json, br#"["Sara, 30", "   ", "Reza, 40"]"#).unwrap();
    assert_eq!(parsed.dropped.len(), 1);
    let report = document::enqueue_document(&pool, -5, "drop-uid", 1_000, parsed).await.unwrap();
    assert_eq!(report.queued, 2);
    assert_eq!(report.dropped, 1);
    assert_eq!(source_keys(&pool).await, vec!["doc:drop-uid:1", "doc:drop-uid:3"], "the drop does not renumber the rest");
}

#[tokio::test]
async fn batch_counts_matches_only_its_own_prefix_even_when_the_uid_has_an_underscore() {
    let pool = test_pool().await;
    let a = document::parse_document(DocKind::Txt, b"Sara, 30").unwrap();
    document::enqueue_document(&pool, -5, "a_b", 1_000, a).await.unwrap();
    let b = document::parse_document(DocKind::Txt, b"Reza, 40").unwrap();
    document::enqueue_document(&pool, -5, "aXb", 1_000, b).await.unwrap();

    let counts = repo::batch_counts(&pool, "doc:a_b:").await.unwrap();
    assert_eq!(counts.queued, 1, "the underscore is literal, not a LIKE wildcard");
}

struct NoDownloadApi {
    downloads: Mutex<usize>,
    edits: Mutex<Vec<(i64, i64, String)>>,
}

#[async_trait]
impl TelegramApi for NoDownloadApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        Ok(BotInfo { id: 7, username: "staff_bot".into() })
    }
    async fn get_updates(&self, _o: i64, _t: u32) -> Result<Vec<crate::telegram::types::Update>, TgError> {
        Ok(vec![])
    }
    async fn send_message(&self, _c: i64, _h: &str, _k: Option<&crate::telegram::types::Keyboard>) -> Result<i64, TgError> {
        Ok(1)
    }
    async fn answer_callback(&self, _id: &str, _t: Option<&str>) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_markup(&self, _c: i64, _m: i64, _k: Option<&crate::telegram::types::Keyboard>) -> Result<(), TgError> {
        Ok(())
    }
    async fn set_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, _k: Option<&crate::telegram::types::Keyboard>) -> Result<(), TgError> {
        self.edits.lock().unwrap().push((chat_id, message_id, html.to_string()));
        Ok(())
    }
    async fn get_file(&self, _file_id: &str) -> Result<FileInfo, TgError> {
        *self.downloads.lock().unwrap() += 1;
        Err(TgError::BadRequest("a document row has no photos".into()))
    }
    async fn download_file(&self, _file: &FileInfo) -> Result<Vec<u8>, TgError> {
        *self.downloads.lock().unwrap() += 1;
        Err(TgError::BadRequest("a document row has no photos".into()))
    }
}

#[tokio::test]
async fn a_document_row_becomes_an_active_profile_without_downloading_a_photo() {
    let pool = worker_pool().await;
    let api = Arc::new(NoDownloadApi { downloads: Mutex::new(0), edits: Mutex::new(Vec::new()) });
    let deps = WorkerDeps {
        pool: pool.clone(),
        store: PhotoStore::new(std::env::temp_dir().join(format!("mm_intake_doc_{}", uuid::Uuid::new_v4()))),
        staff_api: Some(api.clone()),
        alerter: Arc::new(Alerter::new(pool.clone(), Arc::new(NoApi), vec![1], true, std::time::Duration::from_secs(3600))),
        config: IntakeWorkerConfig { concurrency: 1, model_calls_per_day: 5000, max_attempts: 3, ..Default::default() },
        status: None,
    };
    crate::staff::state::set_locale(&pool, -5, matchmaking_core::Locale::En).await.unwrap();

    let parsed = document::parse_document(DocKind::Txt, b"Sara is 30, lives in Tehran and works as a nurse.").unwrap();
    let report = document::enqueue_document(&pool, -5, "doc-uid", 1_000, parsed).await.unwrap();
    assert_eq!(report.queued, 1);
    repo::set_receipt_for_prefix(&pool, &report.prefix, 700).await.unwrap();

    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::process_row_with(&deps, &row, &local_ai(), local_mode(), &ScriptedModel).await.unwrap();

    let done = repo::get(&pool, row.id).await.unwrap().unwrap();
    assert_eq!(done.status, "done");
    let profile_id = done.profile_id.clone().expect("a profile was created");
    let stored = MmRepository::get_profile(&pool, &profile_id).await.unwrap().unwrap();
    assert_eq!(stored.status, "active");
    assert_eq!(*api.downloads.lock().unwrap(), 0, "a document row has no photos to download");
    let edits = api.edits.lock().unwrap();
    assert!(edits.iter().any(|(_, id, text)| *id == 700 && text.contains("finished")), "the shared summary is edited to finished: {edits:?}");
}

#[test]
fn the_batch_summary_waits_only_when_held_and_marks_the_end() {
    let running = repo::IntakeCounts { queued: 2, done: 1, ..Default::default() };
    let text = receipt::batch_text(Locale::En, receipt::BatchView::Counts(&running), false);
    assert!(!text.contains("Waiting"), "a running batch does not claim it is held: {text}");
    assert!(!text.contains("finished"), "{text}");
    let held = receipt::batch_text(Locale::En, receipt::BatchView::Counts(&running), true);
    assert!(held.contains("Waiting"), "a held batch says so: {held}");
    let done = repo::IntakeCounts { done: 4, failed: 1, ..Default::default() };
    let finished = receipt::batch_text(Locale::En, receipt::BatchView::Counts(&done), true);
    assert!(finished.contains("finished"), "nothing open ends the batch: {finished}");
    assert!(!finished.contains("Waiting"), "a finished batch never says it is waiting: {finished}");
}

#[test]
fn the_progress_bar_matches_the_counts() {
    let running = repo::IntakeCounts { queued: 2, done: 2, ..Default::default() };
    let text = receipt::batch_text(Locale::En, receipt::BatchView::Counts(&running), false);
    assert!(text.contains("▓▓▓▓▓░░░░░ 2 of 4 (50%)"), "the bar shows settled rows out of the total: {text}");
    let stopped = repo::IntakeCounts { cancelled: 3, ..Default::default() };
    let text = receipt::batch_text(Locale::En, receipt::BatchView::Counts(&stopped), false);
    assert!(text.contains("Stopped. 0 profiles created; 3 not processed."), "{text}");
}

#[test]
fn batch_buttons_carry_short_handles_under_the_limit() {
    let handles = receipt::BatchHandles {
        cancel: Some("b1234567890ab".into()),
        resume: None,
        retry: Some("b1234567890ac".into()),
    };
    let keyboard = receipt::batch_keyboard(Locale::En, &handles).unwrap();
    let data: Vec<String> = keyboard.iter().flat_map(|row| row.iter()).map(|b| b.callback_data.clone()).collect();
    assert!(data.iter().any(|d| d == "in:bcx:b1234567890ab"), "{data:?}");
    assert!(data.iter().any(|d| d == "in:brt:b1234567890ac"), "{data:?}");
    assert!(data.iter().all(|d| d.len() <= 64), "callback data stays under Telegram's limit: {data:?}");
}

#[tokio::test]
async fn batch_controls_cancel_only_queued_rows_and_resume_or_retry_them() {
    let pool = test_pool().await;
    let parsed = document::parse_document(DocKind::Txt, b"Sara, 30\n---\nReza, 40\n---\nMina, 28\n---\nAli, 22").unwrap();
    let report = document::enqueue_document(&pool, -5, "ctl-uid", 1_000, parsed).await.unwrap();
    let prefix = &report.prefix;
    // one row is already processing and one has failed; the other two are still queued
    sqlx::query("UPDATE mm_intake_queue SET status='processing' WHERE source_key='doc:ctl-uid:1'").execute(&pool).await.unwrap();
    sqlx::query("UPDATE mm_intake_queue SET status='failed', error='x' WHERE source_key='doc:ctl-uid:2'").execute(&pool).await.unwrap();

    assert_eq!(repo::cancel_remaining(&pool, prefix).await.unwrap(), 2, "only the queued rows are cancelled");
    let counts = repo::batch_counts(&pool, prefix).await.unwrap();
    assert_eq!((counts.cancelled, counts.processing, counts.failed), (2, 1, 1));

    assert_eq!(repo::resume_cancelled(&pool, prefix).await.unwrap(), 2);
    assert_eq!(repo::batch_counts(&pool, prefix).await.unwrap().queued, 2);

    assert_eq!(repo::retry_failed_batch(&pool, prefix).await.unwrap(), 1, "only the failed row is retried");
    let counts = repo::batch_counts(&pool, prefix).await.unwrap();
    assert_eq!((counts.queued, counts.failed), (3, 0));
}

#[test]
fn a_queued_receipt_names_its_place_in_line() {
    let en = receipt::queued_text(Locale::En, Some(3));
    assert!(en.contains("#3 in line"), "{en}");
    let fa = receipt::queued_text(Locale::Fa, Some(3));
    assert!(fa.contains("نوبت ۳"), "{fa}");
    assert!(!receipt::queued_text(Locale::En, None).contains("in line"), "position is optional");
}

#[tokio::test]
async fn retry_duplicate_and_deleted_receipts_follow_durable_state() {
    use crate::telegram::status::{StatusKey, StatusPump};
    use std::time::{Duration, Instant};

    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let mut deps = worker_deps(&pool, api.clone(), 5000);
    let pump = StatusPump::manual(pool.clone(), api.clone(), crate::telegram::repo::Bot::Staff);
    deps.status = Some(pump.clone());
    let id = enqueue_forward(&pool, vec![]).await;
    repo::set_receipt(&pool, id, 500).await.unwrap();
    let initial = repo::get(&pool, id).await.unwrap().unwrap();
    let duplicate = repo::insert_collecting(&pool, SourceKind::Forward, "fw:-1:42", -1, &initial.text, &[], 0).await.unwrap();
    repo::close_collecting(&pool, duplicate).await.unwrap();
    repo::set_receipt(&pool, duplicate, 501).await.unwrap();
    let dup = repo::get(&pool, duplicate).await.unwrap().unwrap();
    let (text, keyboard, _) = receipt::render(&pool, &dup, Locale::Fa, 1, None).await;
    assert!(text.contains("قبلاً دریافت شده") && keyboard.is_none());

    deps.config.max_attempts = 1;
    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::handle_failure(&deps, &row, "private backend detail").await;
    let failed = repo::get(&pool, id).await.unwrap().unwrap();
    let (text, keyboard, final_) = receipt::render(&pool, &failed, Locale::Fa, 1, None).await;
    assert!(final_ && !text.contains("private backend detail"));
    assert_eq!(keyboard.unwrap()[0][0].callback_data, format!("in:rr:{id}"));
    let now = Instant::now();
    pump.process_at(now).await;
    assert!(!repo::get(&pool, id).await.unwrap().unwrap().receipt_dirty);
    assert_eq!(repo::retry_row(&pool, -1, id).await.unwrap().unwrap().attempts, 0);
    let row = repo::claim_next(&pool).await.unwrap().unwrap();
    worker::process_row_with(&deps, &row, &local_ai(), local_mode(), &ScriptedModel).await.unwrap();
    pump.process_at(now + Duration::from_secs(10)).await;
    let (_, keyboard, _) = receipt::render(&pool, &dup, Locale::Fa, 1, None).await;
    assert!(keyboard.unwrap()[0][0].callback_data.starts_with("pr:open:"));
    assert_eq!(pump.message_id(&StatusKey::Receipt(duplicate)), Some(501));

    let done = repo::get(&pool, id).await.unwrap().unwrap();
    sqlx::query("UPDATE mm_intake_queue SET status='processing' WHERE id=?").bind(id).execute(&pool).await.unwrap();
    crate::mm::erase::erase_profile(&pool, &deps.store, done.profile_id.as_deref().unwrap()).await.unwrap();
    worker::handle_failure(&deps, &row, "foreign key failed").await;
    let deleted = repo::get(&pool, id).await.unwrap().unwrap();
    assert!(deleted.text.is_empty() && deleted.photos.is_empty() && deleted.text_hash.is_none() && deleted.profile_id.is_none());
    assert!(deleted.receipt_dirty);
    let new_pump = StatusPump::manual(pool.clone(), api.clone(), crate::telegram::repo::Bot::Staff);
    deps.status = Some(new_pump.clone());
    let deps = Arc::new(deps);
    let runtime = worker::IntakeRuntime::default();
    runtime.start(deps).await;
    new_pump.process_at(now + Duration::from_secs(20)).await;
    runtime.stop().await;
    assert!(api.edits.lock().unwrap().iter().any(|(_, message, text)| *message == 500 && text.contains("پروفایل حذف شد")));
    assert!(!repo::get(&pool, id).await.unwrap().unwrap().receipt_dirty);
}

#[tokio::test]
async fn housekeeping_closes_a_bundle_while_another_row_is_processing() {
    let pool = worker_pool().await;
    let api = Arc::new(PhotoApi { edits: Mutex::new(Vec::new()) });
    let deps = Arc::new(worker_deps(&pool, api, 5000));
    let processing = enqueue_forward(&pool, vec![]).await;
    let claimed = repo::claim_next(&pool).await.unwrap().unwrap();
    assert_eq!(claimed.id, processing);
    let collecting = repo::insert_collecting(
        &pool, SourceKind::Forward, "fw:-1:64", -1, "Another introduction", &[], 0
    ).await.unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(worker::housekeeping(deps, token.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if repo::get(&pool, collecting).await.unwrap().unwrap().status == "queued" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    token.cancel();
    task.await.unwrap();
    assert_eq!(repo::get(&pool, processing).await.unwrap().unwrap().status, "processing");
}
