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
        let from = json!({"id":chat,"is_bot":false,"language_code":"en"});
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
                                .any(|button| button["callback_data"] == data)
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

    let runs = super::super::run_batch(&pool, &session, "phase0")
        .await
        .expect("intake agent run");
    assert_eq!(runs.len(), 1, "expected one intake run");
    let trace = repo::traces(&pool, Some(runs[0]), false).await.unwrap();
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
                == MatchStatus::ContactExchanged
        })
        .await;
    }
    let pair = MatchRepo::get(&pool, id).await.unwrap().unwrap();
    assert_eq!(pair.status, MatchStatus::ContactExchanged);
    assert_eq!(
        (pair.a_response, pair.b_response),
        (Interest::Interested, Interest::Interested)
    );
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

    for status in [
        MatchStatus::Conversation,
        MatchStatus::Meeting,
        MatchStatus::Feedback,
    ] {
        crate::mm::match_commands::transition_match_as(
            &pool,
            matchmaking_core::autonomy::Actor::Matchmaker,
            id,
            status,
            None,
            None,
            None,
            Locale::En,
        )
        .await
        .unwrap();
    }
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
    let run = super::super::run(&pool, close_session, "candidate", None)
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
