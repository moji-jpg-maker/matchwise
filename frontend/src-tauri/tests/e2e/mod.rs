use super::*;
use crate::telegram::{api::HttpTelegramApi, repo as telegram_repo, worker::TelegramRuntime};
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server, StatusCode};
use std::{convert::Infallible, sync::Arc, time::Duration};

const TOKEN: &str = "123456:phase0_synthetic_telegram_token";

#[derive(Default)]
struct Wire {
    updates: Vec<Json>,
    requests: Vec<(String, Json)>,
}

struct Bot {
    base: String,
    wire: Arc<Mutex<Wire>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Bot {
    async fn start() -> Self {
        let wire = Arc::new(Mutex::new(Wire::default()));
        let state = wire.clone();
        let server = Server::bind(&([127, 0, 0, 1], 0).into()).serve(make_service_fn(move |_| {
            let state = state.clone();
            async move {
                Ok::<_, Infallible>(service_fn(move |request| respond(state.clone(), request)))
            }
        }));
        Self {
            base: format!("http://{}", server.local_addr()),
            wire,
            server: tokio::spawn(async move { server.await.unwrap() }),
        }
    }

    fn enqueue(&self, chat: i64, text: &str, callback: Option<(i64, &str)>) -> i64 {
        let mut wire = self.wire.lock().unwrap();
        let id = wire.updates.len() as i64 + 1;
        let from = json!({"id":chat,"is_bot":false,"language_code":"en","username":format!("user{chat}")});
        let address = json!({"id":chat,"type":"private"});
        wire.updates.push(match callback {
            Some((message_id, data)) => json!({"update_id":id,"callback_query":{
                "id":format!("callback-{id}"),"from":from,"data":data,
                "message":{"message_id":message_id,"chat":address}
            }}),
            None => json!({"update_id":id,"message":{
                "message_id":id,"from":from,"chat":address,"text":text
            }}),
        });
        id
    }

    async fn button(&self, chat: i64, data: &str) -> i64 {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                {
                    let wire = self.wire.lock().unwrap();
                    for (index, (method, body)) in wire.requests.iter().enumerate() {
                        if method == "sendMessage"
                            && body["chat_id"] == chat
                            && body["reply_markup"]["inline_keyboard"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Json::as_array)
                                .flatten()
                                .any(|button| {
                                    let tail = data.strip_prefix("edit:").unwrap_or(data);
                                    button["callback_data"]
                                        .as_str()
                                        .map_or(false, |actual| actual == data || actual.ends_with(&format!(":{tail}")))
                                })
                        {
                            return index as i64 + 1;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Telegram did not deliver {data} to chat {chat}"))
    }

    /// The first message to `chat` whose keyboard carries a button with this callback-data prefix, plus that data.
    async fn button_prefix(&self, chat: i64, prefix: &str) -> (i64, String) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                {
                    let wire = self.wire.lock().unwrap();
                    for (index, (method, body)) in wire.requests.iter().enumerate() {
                        if method != "sendMessage" || body["chat_id"] != chat {
                            continue;
                        }
                        if let Some(data) = body["reply_markup"]["inline_keyboard"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Json::as_array)
                            .flatten()
                            .filter_map(|button| button["callback_data"].as_str())
                            .find(|data| data.starts_with(prefix))
                        {
                            return (index as i64 + 1, data.to_string());
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Telegram did not deliver a {prefix} button to chat {chat}"))
    }
}

async fn respond(
    state: Arc<Mutex<Wire>>,
    request: Request<Body>,
) -> Result<Response<Body>, hyper::Error> {
    let path = request.uri().path().to_owned();
    let body: Json = serde_json::from_slice(&hyper::body::to_bytes(request.into_body()).await?)
        .unwrap_or(Json::Null);
    let prefix = format!("/bot{TOKEN}/");
    let method = path.strip_prefix(prefix.as_str()).unwrap_or(&path);
    if method == "getUpdates" {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut wire = state.lock().unwrap();
    if method != "getUpdates" {
        wire.requests.push((method.into(), body.clone()));
    }
    if method == "/chat/completions" {
        return Ok(Response::new(Body::from(
            json!({"choices":[{"message":{"content":"OK"}}]}).to_string(),
        )));
    }
    let result = match method {
        "getMe" => json!({"id":123,"username":"phase0_bot"}),
        "getUpdates" => {
            let offset = body["offset"].as_i64().unwrap();
            json!(wire
                .updates
                .iter()
                .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
                .collect::<Vec<_>>())
        }
        "sendMessage" => json!({"message_id":wire.requests.len()}),
        "setMyCommands" | "answerCallbackQuery" | "editMessageReplyMarkup" => json!(true),
        _ => {
            return Ok(Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from(r#"{"ok":false,"error_code":404}"#))
                .unwrap())
        }
    };
    Ok(Response::new(Body::from(
        json!({"ok":true,"result":result}).to_string(),
    )))
}

async fn wait_update(pool: &SqlitePool, id: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while telegram_repo::last_update_id(pool).await.unwrap() < id {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Telegram did not process update {id}"));
}

#[tokio::test]
async fn phase_zero_scripted() {
    flow(None, None).await;
}

#[tokio::test]
async fn phase_zero_deep_doctor() {
    use crate::runtime::doctor::{run, DoctorOptions, Status};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("matchwise.sqlite");
    let key = "0123456789abcdef".repeat(4);
    let provider_key = key.clone();
    let pool =
        crate::database::encryption::open_database(&path, &move |_| Ok(provider_key.clone()))
            .await
            .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    AutonomyRepo::save_policy(&pool, &AutonomyPolicy::preset(Level::L4Autonomous))
        .await
        .unwrap();
    pool.close().await;
    let bot = Bot::start().await;
    let config = temp.path().join("doctor.toml");
    std::fs::write(&config, format!("[telegram]\napi_base = {:?}\n", bot.base)).unwrap();
    let report = run(&DoctorOptions {
        config: Some(config),
        deep: true,
        env: [
            (
                "MATCHWISE_DATA_DIR".into(),
                temp.path().display().to_string(),
            ),
            ("MATCHWISE_DB_KEY".into(), key),
            ("MATCHWISE_AI_BASE_URL".into(), bot.base.clone()),
            ("MATCHWISE_TELEGRAM_TOKEN".into(), TOKEN.into()),
            ("MATCHWISE_TELEGRAM_ADMIN_CHAT_ID".into(), "100".into()),
        ]
        .into_iter()
        .collect(),
        now: chrono::Utc::now(),
        disk_min_bytes: 1,
    })
    .await;
    for name in [
        "config",
        "database",
        "disk",
        "model",
        "telegram",
        "admin_chat",
        "clock",
    ] {
        assert_eq!(
            report.check(name).map(|check| check.status),
            Some(Status::Ok),
            "{}",
            report.render()
        );
    }
    let wire = bot.wire.lock().unwrap();
    assert!(wire
        .requests
        .iter()
        .any(|(method, body)| method == "/chat/completions" && body["max_tokens"] == 64));
    assert!(wire
        .requests
        .iter()
        .any(|(method, body)| method == "sendMessage" && body["chat_id"] == 100));
}

#[tokio::test]
#[ignore = "requires an explicitly opted-in sandbox model and sends synthetic test data"]
async fn phase_zero_live_model() {
    flow(Some(live_model()), None).await;
}

#[tokio::test]
#[ignore = "requires a dedicated sandbox bot and two human-driven test chats"]
async fn phase_zero_live_sandbox() {
    let token = std::env::var("MATCHWISE_TELEGRAM_TOKEN").expect("set MATCHWISE_TELEGRAM_TOKEN");
    assert!(
        !token.trim().is_empty(),
        "MATCHWISE_TELEGRAM_TOKEN is empty"
    );
    flow(Some(live_model()), Some(token)).await;
}

fn live_model() -> (AiConfig, String) {
    let config = AiConfig {
        provider: "openai_compatible".into(),
        model: std::env::var("MATCHWISE_E2E_MODEL").expect("set MATCHWISE_E2E_MODEL"),
        base_url: std::env::var("MATCHWISE_E2E_MODEL_BASE").expect("set MATCHWISE_E2E_MODEL_BASE"),
        local_include_sensitive: false,
    };
    let key = std::env::var("MATCHWISE_AI_API_KEY").expect("set MATCHWISE_AI_API_KEY");
    assert!(!key.trim().is_empty(), "MATCHWISE_AI_API_KEY is empty");
    (config, key)
}

async fn wait_for<F: std::future::Future<Output = bool>>(
    stage: &str,
    mut ready: impl FnMut() -> F,
) {
    tokio::time::timeout(Duration::from_secs(600), async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {stage}"));
}

async fn flow(live: Option<(AiConfig, String)>, token: Option<String>) {
    let _serial = serial().await;
    let is_live = live.is_some();
    let (pool, rules) = setup(Level::L4Autonomous).await;
    let scripted = ScriptedLlmBackend::new(vec![
        call("run_extraction", json!({})),
        json!("accept_extracted"),
        call("find_matches", json!({"rule_set_id":rules})),
        call(
            "create_match",
            json!({"profile_id":"candidate","rule_set_id":rules}),
        ),
        json!("analyse_created"),
        call(
            "transition_match",
            json!({"match_id":"created","to_status":"recommended"}),
        ),
        call(
            "transition_match",
            json!({"match_id":"created","to_status":"reviewed"}),
        ),
        call(
            "transition_match",
            json!({"match_id":"created","to_status":"approved"}),
        ),
        call("propose_introduction", json!({"match_id":"created"})),
        finish(),
    ]);
    let mut session = session(&scripted);
    let live_backend;
    if let Some((config, key)) = live {
        settings::validate_config(&config).unwrap();
        settings::save_config(&pool, &config).await.unwrap();
        let consent = settings::save_consent(&pool, false).await.unwrap();
        let mode = settings::check_gate(&config, Some(&consent), true).unwrap();
        live_backend = crate::ai::backend::HttpBackend::new(
            crate::ai::backend::Kind::OpenAiCompatible,
            &config.base_url,
            &config.model,
            Some(key),
        );
        session = Session {
            backend: &live_backend,
            provider: config.provider.clone(),
            model: config.model.clone(),
            mode,
            locale: Locale::En,
            agent_config: Some(config),
        };
    }
    IntakeRepo::insert_profile_with_note(
        &pool,
        &profile("intake"),
        "phase0",
        "Smoking: never",
        "entry",
    )
    .await
    .unwrap();
    let (bot, api) = match token {
        Some(token) => (None, HttpTelegramApi::new(&token)),
        None => {
            let bot = Bot::start().await;
            let api = HttpTelegramApi::with_base(&bot.base, TOKEN);
            (Some(bot), api)
        }
    };
    let photos = tempfile::tempdir().unwrap();
    let runtime = TelegramRuntime::default();
    let info = runtime
        .start(pool.clone(), Arc::new(api), photos.path().into())
        .await
        .unwrap();

    for (subject, chat) in [("intake", 100), ("candidate", 200)] {
        let invite = telegram_repo::create_invite(&pool, subject).await.unwrap();
        if let Some(bot) = &bot {
            bot.enqueue(chat, &format!("/start {}", invite.code), None);
            let message = bot.button(chat, "consent:y").await;
            let update = bot.enqueue(chat, "", Some((message, "consent:y")));
            wait_update(&pool, update).await;
            wait_update(&pool, bot.enqueue(chat, "/profile", None)).await;
        } else {
            eprintln!(
                "@{}: for {subject}, send /start {}, consent, then /profile from a test account",
                info.username, invite.code
            );
            wait_for(subject, || async {
                telegram_repo::link_by_profile(&pool, subject)
                    .await
                    .unwrap()
                    .is_some_and(|link| link.consented)
            })
            .await;
        }
        assert!(
            telegram_repo::link_by_profile(&pool, subject)
                .await
                .unwrap()
                .unwrap()
                .consented
        );
    }

    super::super::scheduler::enqueue_batch(&pool, "phase0")
        .await
        .unwrap();
    super::super::scheduler::scan(&pool).await.unwrap();
    let _guard = super::super::runtime_lock().lock().await;
    super::super::scheduler::process_next(&pool, &session, &Default::default())
        .await
        .unwrap();
    drop(_guard);
    let runs = repo::runs(&pool).await.unwrap();
    assert_eq!(runs.len(), 1, "expected one intake run");
    assert_eq!(runs[0].profile_id, "intake");
    assert_eq!(runs[0].trigger.as_deref(), Some("intake_batch"));
    assert_eq!(runs[0].status, "finished");
    assert_eq!(runs[0].stop_reason.as_deref(), Some("idle"));
    let trace = repo::traces(&pool, Some(runs[0].id), false).await.unwrap();
    let steps: Vec<_> = trace
        .iter()
        .map(|entry| {
            (
                entry.action.tool.as_str(),
                entry.status.as_str(),
                entry.observation["error"].as_str(),
            )
        })
        .collect();
    if is_live {
        eprintln!("live intake trace: {trace:#?}");
    }
    let stored = MmRepository::get_profile(&pool, "intake")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored
            .profile
            .fields
            .get("smoking")
            .map(|field| field.source),
        Some(Provenance::RuleExtracted),
        "intake steps: {steps:?}"
    );
    let matches = MatchRepo::list(&pool).await.unwrap();
    assert_eq!(
        matches.len(),
        1,
        "agent should create one match; intake steps: {steps:?}"
    );
    let pair = &matches[0].0;
    assert_eq!(pair.status, MatchStatus::IntroductionProposed);
    let id = &pair.id;
    assert!(ai_repo::latest_match_run(&pool, id)
        .await
        .unwrap()
        .is_some());
    assert!(MatchRepo::events(&pool, id)
        .await
        .unwrap()
        .iter()
        .any(|event| event.to_status.as_deref() == Some("recommended")
            && event.actor.starts_with("agent:")));
    let data = format!("intro:y:{id}");
    if let Some(bot) = &bot {
        for chat in [100, 200] {
            let message = bot.button(chat, &data).await;
            wait_update(&pool, bot.enqueue(chat, "", Some((message, &data)))).await;
        }
    } else {
        eprintln!("Accept the introduction from both test accounts.");
        wait_for("both introduction callbacks", || async {
            MatchRepo::get(&pool, id).await.unwrap().unwrap().status
                == MatchStatus::BothInterested
        })
        .await;
    }
    let pair = MatchRepo::get(&pool, id).await.unwrap().unwrap();
    assert_eq!(pair.status, MatchStatus::BothInterested);
    assert_eq!(
        (pair.a_response, pair.b_response),
        (Interest::Interested, Interest::Interested)
    );
    confirm_test_payments(&pool, id).await;
    let reply = "We met for coffee for the first time";
    if let Some(bot) = &bot {
        wait_update(&pool, bot.enqueue(200, reply, None)).await;
    } else {
        eprintln!("From the second test account, send: {reply}");
        wait_for("the candidate reply", || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_agent_inbound")
                .fetch_one(&pool)
                .await
                .unwrap()
                > 0
        })
        .await;
    }
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_inbound")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 1);

    // The real close path: an outcome is recorded at contact_exchanged and the
    // agent closes the match itself. No harness-driven stage transitions.
    let close = ScriptedLlmBackend::new(vec![
        call(
            "record_outcome",
            json!({"match_id":id,"outcome":"first_meeting"}),
        ),
        call(
            "transition_match",
            json!({"match_id":id,"to_status":"closed"}),
        ),
        finish(),
    ]);
    let scripted_close = self::session(&close);
    let close_session = if session.mode.is_cloud {
        &session
    } else {
        &scripted_close
    };
    sqlx::query("DELETE FROM mm_agent_work")
        .execute(&pool)
        .await
        .unwrap();
    super::super::scheduler::enqueue(
        &pool,
        "candidate",
        super::super::scheduler::Trigger::MatchStatus,
    )
    .await
    .unwrap();
    let _guard = super::super::runtime_lock().lock().await;
    super::super::scheduler::process_next(&pool, close_session, &Default::default())
        .await
        .unwrap();
    drop(_guard);
    let run: i64 =
        sqlx::query_scalar("SELECT MAX(id) FROM mm_agent_runs WHERE profile_id='candidate'")
            .fetch_one(&pool)
            .await
            .unwrap();
    if is_live {
        let trace = repo::traces(&pool, Some(run), false).await.unwrap();
        eprintln!("live close trace: {trace:#?}");
    }
    let pair = MatchRepo::get(&pool, id).await.unwrap().unwrap();
    assert_eq!(pair.status, MatchStatus::Closed);
    assert_eq!(pair.outcome, Some(Outcome::FirstMeeting));
    assert_eq!(pair.outcome_by, Some(format!("agent:{run}")));
    runtime.stop().await;
}

// ------------------------------------------------------------------ phase 3: self-service registration

/// A clean database for the registration flow: no seeded profiles, only the registry, rules, settings and policy.
async fn registration_setup() -> (SqlitePool, String) {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    MmRepository::registry(&pool).await.unwrap();
    let rules = MmRepository::create_rule_set(
        &pool,
        "Registration rules",
        "",
        &matchmaking_core::default_ruleset(),
        None,
    )
    .await
    .unwrap();
    settings::save_config(&pool, &config()).await.unwrap();
    AutonomyRepo::save_policy(&pool, &AutonomyPolicy::preset(Level::L4Autonomous))
        .await
        .unwrap();
    telegram_repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap();
    (pool, rules)
}

/// Every required top-level field that applies (no children, no Big Five) in registry order.
fn registration_answers(gender: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("full_name", Value::Text("Sara Karimi".into())),
        ("gender", Value::Text(gender.into())),
        ("date_of_birth", Value::Text("1995-01-01".into())),
        ("province", Value::Text("Fars".into())),
        ("city", Value::Text("Shiraz".into())),
        ("birth_province", Value::Text("Fars".into())),
        ("birth_city", Value::Text("Shiraz".into())),
        ("family_origin", Value::Text("Shiraz".into())),
        ("phone", Value::Text("09123456789".into())),
        ("height_cm", Value::Num(165.0)),
        ("weight_kg", Value::Num(60.0)),
        ("marital_status", Value::Text("never_married".into())),
        ("has_children", Value::Bool(false)),
        ("accepts_children", Value::Bool(true)),
        ("siblings_count", Value::Num(2.0)),
        ("father_occupation", Value::Text("Teacher".into())),
        ("mother_occupation", Value::Text("Nurse".into())),
        ("education", Value::Text("master".into())),
        ("employment_status", Value::Text("employed".into())),
        ("occupation", Value::Text("Engineer".into())),
        ("financial_situation", Value::Text("stable".into())),
        ("religion", Value::Text("Islam".into())),
        ("religiosity", Value::Text("moderate".into())),
        ("smoking", Value::Text("never".into())),
        ("health_notes", Value::Text("None".into())),
        ("lifestyle_notes", Value::Text("Active".into())),
        ("about", Value::Text("I love hiking.".into())),
    ]
}

/// Drive one chat through the whole wizard on the fake bot.
async fn register_chat(bot: &Bot, pool: &SqlitePool, chat: i64) -> String {
    wait_update(pool, bot.enqueue(chat, "/start", None)).await;
    let message = bot.button(chat, "lang:en").await;
    wait_update(pool, bot.enqueue(chat, "", Some((message, "lang:en")))).await;
    let (message, challenge) = bot.button_prefix(chat, "reg:human:").await;
    wait_update(pool, bot.enqueue(chat, "", Some((message, &challenge)))).await;
    let message = bot.button(chat, "reg:consent:y").await;
    wait_update(pool, bot.enqueue(chat, "", Some((message, "reg:consent:y")))).await;
    let phone = format!("09123456{chat:03}");
    wait_update(pool, bot.enqueue(chat, &phone, None)).await;

    // A photo is required for completion; give the draft one directly.
    let profile_id: String = sqlx::query_scalar("SELECT profile_id FROM mm_registrations WHERE chat_id = ?").bind(chat).fetch_one(pool).await.unwrap();
    sqlx::query("INSERT INTO mm_profile_photos (id, profile_id, org_id, mime, size_bytes, position, source, status, created_at) VALUES (?, ?, 'default', 'image/jpeg', 10, 0, 'upload', 'ready', ?)")
        .bind(format!("photo-{chat}")).bind(&profile_id).bind(telegram_repo::now_str()).execute(pool).await.unwrap();

    let registry = MmRepository::registry(pool).await.unwrap();
    for (key, value) in registration_answers(if chat == 100 { "female" } else { "male" }) {
        // Each test chat needs its own phone: a shared one would raise the phone-duplicate flag, and the engine
        // never pairs two flagged profiles, so the scripted match would never be created.
        let value = if key == "phone" {
            Value::Text(phone.clone())
        } else {
            value
        };
        // The wizard is long now; keep the per-minute anti-abuse window from tripping in an instant test run.
        sqlx::query("DELETE FROM mm_registration_events WHERE chat_id = ? AND kind = 'message'").bind(chat).execute(pool).await.unwrap();
        let def = registry.get(key).unwrap().clone();
        match &def.kind {
            matchmaking_core::FieldKind::Bool => {
                let data = format!("edit:b:{}", if matches!(value, Value::Bool(true)) { 1 } else { 0 });
                let message = bot.button(chat, &data).await;
                wait_update(pool, bot.enqueue(chat, "", Some((message, &data)))).await;
            }
            matchmaking_core::FieldKind::Choice(opts) => {
                let Value::Text(chosen) = &value else { panic!("choice needs text") };
                let index = opts.iter().position(|option| option == chosen).unwrap();
                let data = format!("edit:c:{index}");
                let message = bot.button(chat, &data).await;
                wait_update(pool, bot.enqueue(chat, "", Some((message, &data)))).await;
            }
            _ => {
                let text = match value {
                    Value::Text(text) => text,
                    Value::Num(number) => number.to_string(),
                    _ => panic!("unsupported answer"),
                };
                wait_update(pool, bot.enqueue(chat, &text, None)).await;
            }
        }
    }
    // The optional partner-preference section is skipped, then the review gate is confirmed explicitly.
    let message = bot.button(chat, "edit:skipsec").await;
    wait_update(pool, bot.enqueue(chat, "", Some((message, "edit:skipsec")))).await;
    let message = bot.button(chat, "edit:finish").await;
    wait_update(pool, bot.enqueue(chat, "", Some((message, "edit:finish")))).await;
    sqlx::query_scalar("SELECT profile_id FROM mm_registrations WHERE chat_id = ? AND state = 'complete'")
        .bind(chat)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn phase_three_registration_scripted() {
    registration_flow(None, None).await;
}

#[tokio::test]
#[ignore = "requires a dedicated sandbox bot and two human-driven test chats"]
async fn phase_three_registration_live() {
    let token = std::env::var("MATCHWISE_TELEGRAM_TOKEN").expect("set MATCHWISE_TELEGRAM_TOKEN");
    assert!(!token.trim().is_empty(), "MATCHWISE_TELEGRAM_TOKEN is empty");
    registration_flow(Some(live_model()), Some(token)).await;
}

/// Read-only probe for a live sandbox or production database. Set `MW_SANDBOX_CONFIG` and `MW_CHAT_ID`.
#[tokio::test]
#[ignore = "opens an existing encrypted database for inspection only"]
async fn observe_registration() {
    let path = std::env::var("MW_SANDBOX_CONFIG").expect("set MW_SANDBOX_CONFIG");
    let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let loaded = crate::runtime::config::load(Some(std::path::Path::new(&path)), &env);
    let config = loaded.config;
    crate::runtime::config::export_db_key_from_file(&config.server.data_dir, &env).unwrap();
    let manager = crate::runtime::provision::open_and_seed(&config).await.unwrap();
    let pool = manager.pool().clone();
    let chat = std::env::var("MW_CHAT_ID").ok().and_then(|value| value.parse::<i64>().ok());

    let registrations: Vec<(i64, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT chat_id, profile_id, state, completed_at, archived_at FROM mm_registrations
         WHERE (? IS NULL OR chat_id = ?) ORDER BY started_at",
    )
    .bind(chat)
    .bind(chat)
    .fetch_all(&pool)
    .await
    .unwrap();
    let open: Option<String> = sqlx::query_scalar("SELECT value FROM mm_meta WHERE org_id = 'default' AND key = 'telegram_open_registration'")
        .fetch_optional(&pool)
        .await
        .unwrap();
    println!("telegram_open_registration: {open:?}");
    let ai_log: Vec<(String, String, i64, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT at, kind, ok, error, input_chars, output_chars FROM mm_ai_log ORDER BY id DESC LIMIT 8",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    println!("ai_log: {ai_log:?}");
    let last_call: Option<i64> = sqlx::query_scalar("SELECT MAX(started_at) FROM mm_agent_model_calls").fetch_one(&pool).await.unwrap();
    println!("last_model_call_started_at: {last_call:?}");
    println!("mm_registrations: {registrations:#?}");
    for (_, profile_id, _, _, _) in &registrations {
        let work: Vec<(i64, Option<String>, i64, Option<String>)> =
            sqlx::query_as("SELECT id, batch_id, generation, reason FROM mm_agent_work WHERE profile_id = ?")
                .bind(profile_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        let runs: Vec<(i64, String, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, status, finished_at, trigger, stop_reason FROM mm_agent_runs WHERE profile_id = ? ORDER BY id",
        )
        .bind(profile_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        println!("profile {profile_id}: work={work:?} runs={runs:?}");
        for (run_id, status, _, trigger, stop_reason) in &runs {
            let steps: Vec<(i64, String, String, String, String)> = sqlx::query_as(
                "SELECT turn, action, status, created_at, substr(observation, 1, 240) FROM mm_agent_steps WHERE run_id = ? ORDER BY turn",
            )
            .bind(run_id)
            .fetch_all(&pool)
            .await
            .unwrap();
            let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_model_calls WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            println!("  run {run_id} status={status} trigger={trigger:?} stop_reason={stop_reason:?} model_calls={calls} steps={steps:?}");
        }
        let outbox: Vec<(String, String, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT kind, status, created_at, sent_at, last_error FROM mm_outbox WHERE profile_id = ? ORDER BY id",
        )
        .bind(profile_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        println!("  outbox: {outbox:?}");
        let messages: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT direction, substr(text, 1, 120), created_at FROM mm_telegram_messages WHERE profile_id = ? ORDER BY id DESC LIMIT 6",
        )
        .bind(profile_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        println!("  messages: {messages:?}");
        let inbound: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_inbound WHERE profile_id = ?")
            .bind(profile_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        println!("  inbound={inbound}");
        let matches: Vec<(String, String, String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, status, a_response, b_response, outcome, outcome_by FROM mm_matches
             WHERE profile_a = ? OR profile_b = ? ORDER BY created_at",
        )
        .bind(profile_id)
        .bind(profile_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        for (match_id, status, a, b, outcome, outcome_by) in &matches {
            println!(
                "profile {profile_id}: match {match_id} status={status} a={a} b={b} outcome={outcome:?} outcome_by={outcome_by:?}"
            );
            let events: Vec<(Option<String>, String, String)> =
                sqlx::query_as("SELECT to_status, actor, at FROM mm_match_events WHERE match_id = ? ORDER BY id")
                    .bind(match_id)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            println!("  events: {events:?}");
        }
    }
    let _ = manager.cleanup().await;
}

async fn registration_flow(live: Option<(AiConfig, String)>, token: Option<String>) {
    let _serial = serial().await;
    let is_live = live.is_some();
    let (pool, rules) = registration_setup().await;
    let (bot, api) = match token {
        Some(token) => (None, HttpTelegramApi::new(&token)),
        None => {
            let bot = Bot::start().await;
            let api = HttpTelegramApi::with_base(&bot.base, TOKEN);
            (Some(bot), api)
        }
    };
    let photos = tempfile::tempdir().unwrap();
    let runtime = TelegramRuntime::default();
    let info = runtime
        .start(pool.clone(), Arc::new(api), photos.path().into())
        .await
        .unwrap();

    let chats: Vec<(i64, String)>;
    if let Some(bot) = &bot {
        let first = register_chat(bot, &pool, 100).await;
        let second = register_chat(bot, &pool, 200).await;
        chats = vec![(100, first), (200, second)];
        // A registration has no free-text intake note. Give the first profile one optional fact so the agent's
        // extraction and acceptance steps are exercised, just as the phase-zero intake run does.
        sqlx::query(
            "INSERT INTO mm_intake_notes (profile_id, org_id, batch_id, note_text, label, created_at)
             VALUES (?, 'default', 'registration', 'Smoking: never', 'entry', ?)",
        )
        .bind(&chats[0].1)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    } else {
        eprintln!(
            "@{}: from each of the two test accounts send /start, choose a language, tap the human check and \
             consent, then answer the registration questions.",
            info.username
        );
        wait_for("two completed registrations", || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_registrations WHERE state = 'complete'")
                .fetch_one(&pool)
                .await
                .unwrap()
                >= 2
        })
        .await;
        chats = sqlx::query_as("SELECT chat_id, profile_id FROM mm_registrations WHERE state = 'complete' ORDER BY started_at LIMIT 2")
            .fetch_all(&pool)
            .await
            .unwrap();
    }
    assert_eq!(chats.len(), 2);
    let target = chats[0].1.clone();
    let other = chats[1].1.clone();

    let scripted = ScriptedLlmBackend::new(vec![
        call("run_extraction", json!({})),
        json!("accept_extracted"),
        call("find_matches", json!({"rule_set_id":rules})),
        call("create_match", json!({"profile_id":other,"rule_set_id":rules})),
        json!("analyse_created"),
        call("transition_match", json!({"match_id":"created","to_status":"recommended"})),
        call("transition_match", json!({"match_id":"created","to_status":"reviewed"})),
        call("transition_match", json!({"match_id":"created","to_status":"approved"})),
        call("propose_introduction", json!({"match_id":"created"})),
        finish(),
    ]);
    let mut session = session(&scripted);
    let live_backend;
    if let Some((config, key)) = live {
        settings::validate_config(&config).unwrap();
        settings::save_config(&pool, &config).await.unwrap();
        let consent = settings::save_consent(&pool, false).await.unwrap();
        let mode = settings::check_gate(&config, Some(&consent), true).unwrap();
        live_backend = crate::ai::backend::HttpBackend::new(
            crate::ai::backend::Kind::OpenAiCompatible,
            &config.base_url,
            &config.model,
            Some(key),
        );
        session = Session {
            backend: &live_backend,
            provider: config.provider.clone(),
            model: config.model.clone(),
            mode,
            locale: Locale::En,
            agent_config: Some(config),
        };
    }

    for (_, profile) in &chats {
        let stored = MmRepository::get_profile(&pool, profile).await.unwrap().unwrap();
        assert_eq!(stored.status, "active");
        assert_eq!(stored.profile.fields.get("city").map(|field| field.source), Some(Provenance::User));
    }

    let run = if is_live {
        let runtime = super::super::scheduler::AgentRuntime::default();
        runtime.start(pool.clone()).await;
        wait_for("both registrations active and a registration run", || async {
            let active: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM mm_profiles WHERE status='active'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let triggered: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM mm_agent_runs WHERE trigger='registration'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            active >= 2 && triggered >= 1
        })
        .await;
        wait_for("one proposed introduction", || async {
            MatchRepo::list(&pool)
                .await
                .unwrap()
                .iter()
                .any(|(pair, _)| pair.status == MatchStatus::IntroductionProposed)
        })
        .await;
        let run: i64 = sqlx::query_scalar(
            "SELECT MAX(id) FROM mm_agent_runs WHERE trigger='registration'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        runtime.stop().await;
        run
    } else {
        super::super::scheduler::scan(&pool).await.unwrap();
        let _guard = super::super::runtime_lock().lock().await;
        super::super::scheduler::process_next(&pool, &session, &Default::default())
            .await
            .unwrap();
        drop(_guard);
        let runs = repo::runs(&pool).await.unwrap();
        assert_eq!(runs.len(), 1, "expected one registration run");
        assert_eq!(runs[0].profile_id, target);
        assert_eq!(runs[0].trigger.as_deref(), Some("registration"));
        assert_eq!(runs[0].status, "finished");
        assert_eq!(runs[0].stop_reason.as_deref(), Some("idle"));
        runs[0].id
    };
    if is_live {
        let trace = repo::traces(&pool, Some(run), false).await.unwrap();
        eprintln!("live registration trace: {trace:#?}");
    }
    let matches = MatchRepo::list(&pool).await.unwrap();
    assert_eq!(matches.len(), 1, "the agent creates exactly one match");
    let pair = &matches[0].0;
    assert_eq!(pair.status, MatchStatus::IntroductionProposed);
    let id = pair.id.clone();
    let stored = MmRepository::get_profile(&pool, &target).await.unwrap().unwrap();
    // Registration now collects every required field, so the intake note's smoking fact is already stored by the
    // candidate; the extraction step still runs but cannot overwrite a candidate-entered value.
    assert_eq!(stored.profile.fields.get("smoking").map(|field| field.source), Some(Provenance::User));
    let candidate_audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_audit_log WHERE action = 'register_profile' AND actor = 'candidate' AND entity_id IN (?, ?)",
    )
    .bind(&target)
    .bind(&other)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(candidate_audits, 2);

    let data = format!("intro:y:{id}");
    if let Some(bot) = &bot {
        for (chat, _) in &chats {
            let message = bot.button(*chat, &data).await;
            wait_update(&pool, bot.enqueue(*chat, "", Some((message, &data)))).await;
        }
    } else {
        eprintln!("Accept the introduction from both test accounts.");
        wait_for("both introduction callbacks", || async {
            MatchRepo::get(&pool, &id).await.unwrap().unwrap().status == MatchStatus::BothInterested
        })
        .await;
    }
    let pair = MatchRepo::get(&pool, &id).await.unwrap().unwrap();
    assert_eq!(pair.status, MatchStatus::BothInterested);
    assert_eq!((pair.a_response, pair.b_response), (Interest::Interested, Interest::Interested));
    confirm_test_payments(&pool, &id).await;

    let reply = "We met for coffee for the first time";
    if let Some(bot) = &bot {
        wait_update(&pool, bot.enqueue(chats[1].0, reply, None)).await;
    } else {
        eprintln!("From the second test account, send: {reply}");
        wait_for("the candidate reply", || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mm_agent_inbound")
                .fetch_one(&pool)
                .await
                .unwrap()
                > 0
        })
        .await;
    }
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_agent_inbound").fetch_one(&pool).await.unwrap();
    assert_eq!(queued, 1);

    // The real close path: an outcome is recorded at contact_exchanged and the
    // agent closes the match itself. No harness-driven stage transitions.
    let close = ScriptedLlmBackend::new(vec![
        call("record_outcome", json!({"match_id":id,"outcome":"first_meeting"})),
        call("transition_match", json!({"match_id":id,"to_status":"closed"})),
        finish(),
    ]);
    let scripted_close = self::session(&close);
    let close_session = if session.mode.is_cloud { &session } else { &scripted_close };
    sqlx::query("DELETE FROM mm_agent_work")
        .execute(&pool)
        .await
        .unwrap();
    super::super::scheduler::enqueue(
        &pool,
        &target,
        super::super::scheduler::Trigger::MatchStatus,
    )
    .await
    .unwrap();
    let _guard = super::super::runtime_lock().lock().await;
    super::super::scheduler::process_next(&pool, close_session, &Default::default())
        .await
        .unwrap();
    drop(_guard);
    let close_run: i64 =
        sqlx::query_scalar("SELECT MAX(id) FROM mm_agent_runs WHERE profile_id=?")
            .bind(&target)
            .fetch_one(&pool)
            .await
            .unwrap();
    if is_live {
        let trace = repo::traces(&pool, Some(close_run), false).await.unwrap();
        eprintln!("live registration close trace: {trace:#?}");
    }
    let pair = MatchRepo::get(&pool, &id).await.unwrap().unwrap();
    assert_eq!(pair.status, MatchStatus::Closed);
    assert_eq!(pair.outcome, Some(Outcome::FirstMeeting));
    assert_eq!(pair.outcome_by, Some(format!("agent:{close_run}")));
    runtime.stop().await;
}

async fn confirm_test_payments(pool: &sqlx::SqlitePool, id: &str) {
    sqlx::query("UPDATE mm_match_chats SET window_until=0 WHERE match_id=? AND status='open'").bind(id).execute(pool).await.unwrap();
    crate::telegram::match_chat::expire(pool).await.unwrap();
    for side in ["a", "b"] {
        crate::telegram::match_chat::staff_action(pool, 900, matchmaking_core::autonomy::Actor::Matchmaker, id, side).await.unwrap();
    }
    assert_eq!(MatchRepo::get(pool, id).await.unwrap().unwrap().status, MatchStatus::ContactExchanged);
}
