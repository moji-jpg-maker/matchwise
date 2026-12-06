# M13 status — Phase 0

Phase 0 exercises the existing M12 loop. The live exit criterion is pending.

## Verification

- `cargo test -p matchwise --lib --offline phase_zero` runs the scripted flow over an ephemeral HTTP Telegram API. Synthetic candidates redeem invitations, consent and request their profiles. The agent extracts and accepts a field, finds and creates a match, analyses, recommends and approves it, and sends an introduction. Both candidates accept the delivered buttons, one sends feedback, and the agent records the outcome and closes the pair.
- `cargo test -p matchwise --lib --offline runtime::` covers doctor reporting, clock and disk helpers, and config validation. The Phase 0 test filter also exercises deep doctor against a migrated SQLCipher fixture and loopback model and Telegram endpoints.
- Restricted execution initially failed at `127.0.0.1:0` with `Operation not permitted (os error 1)`. Run these network tests in an environment that allows loopback listeners.
- The first deep doctor fixture was rejected as `telegram_token_malformed`; the fake now uses a token that matches production validation. Both loopback tests and all 14 runtime tests passed.
- On December 6, 2026, Telegram `getMe` authenticated the supplied sandbox bot. `getWebhookInfo` reported no webhook and zero pending updates. The first request hit a sandbox DNS restriction; the read-only checks passed with network access. After both authorized test accounts sent `/start`, `getUpdates` returned both private chats and `sendMessage` succeeded for each.
- On December 6, 2026, the configured live model returned HTTP 200 to a one-token probe. The live-model harness over loopback Telegram first failed because the agent re-listed work and finished after `accept_suggestion` without scoring. `list_work` now returns a machine-actionable `next` (extraction, acceptance or `find_matches`), `find_matches` returns `next: create_match`, and the prompt requires following a non-null `next`. With that change `phase_zero_live_model` passed end to end in 665 s: extraction, acceptance, match creation, analysis, recommendation, approval, introduction, buttons, reply, agent-recorded `first_meeting` outcome and closure. Later the same day `phase_zero_live_sandbox` passed in 1064 s against the real sandbox bot (@mmatchwise_bot) with two human test accounts and the live model: invitations redeemed, inline Consent tapped, `/profile` sent, live agent run through extraction, matching, recommendation, approval and introduction, both accounts tapped interested and received the contact-exchange message, the candidate replied, and the agent recorded `first_meeting` and closed the match. The harness itself advanced the pair from contact exchange to feedback with matchmaker transitions (Phase 5 gap). The admin-chat send in `doctor --deep` against the real bot is still unverified.

## Gaps filed for later phases

| Phase | Gap exposed by the harness |
| --- | --- |
| 1 — Headless daemon and provisioning | The test opens its own fixture database and explicitly starts the worker and agent. |
| 3 — Self-service candidate intake | A profile and intake note must already exist, and each candidate requires an invitation. Current Telegram consent is the existing link consent. |
| 4 — Trigger-driven scheduler | The test invokes batch and reply runs directly rather than waiting for a trigger. Intake must supply an actionable trigger, and `finish` must distinguish an idle subject from unfinished intake. |
| 5 — Complete the autonomous matchmaking loop | Live models stop early unless `list_work`/`find_matches` return an explicit `next` action (added in Phase 0); the harness wait window is 600 s. Receiving free text queues an inbound reply but does not advance the pair from contact exchange to feedback. The harness uses the existing matchmaker transitions to reach feedback, then verifies agent-attributed outcome and closure. |
| 7 — Validation, hardening, release | Repeat combined live coverage after the intake run can reach extraction and acceptance. |

## Running the live probes

Set `MATCHWISE_E2E_MODEL`, `MATCHWISE_E2E_MODEL_BASE` and `MATCHWISE_AI_API_KEY` for a sandbox OpenAI-compatible service. Use synthetic input only. Run `cargo test -p matchwise --lib --offline phase_zero_live_model -- --ignored --nocapture` for the real model and loopback Telegram server.

For a real Telegram run, also set `MATCHWISE_TELEGRAM_TOKEN` for a dedicated bot with no other poller and no webhook, and use two test Telegram accounts. Run `cargo test -p matchwise --lib --offline phase_zero_live_sandbox -- --ignored --nocapture` and follow the prompts in order from the two accounts. The harness uses an isolated in-memory database and sends real messages to the participating chats.

`matchwise doctor --config PATH --deep` checks an existing database and policy and sends one synthetic completion request and one test alert to the configured admin chat. Set `MATCHWISE_DB_KEY` for the database or use the existing desktop credential store. Read the named checks for skipped probes and failures.

## Phase 1 — Headless daemon and provisioning

**Built:** `matchwise provision` (DB + `data_dir/db.key` 0600 + admin token + AI config + L4 policy; consent only with `--accept-cloud-processing`), `matchwise daemon [--once] [--dry-run]` (flock single-instance, exit 75 if held; exit 78 on refused config; SIGTERM/SIGINT reverse-order shutdown), `runtime/recovery.rs` (orphaned `running` runs → `interrupted`, orphaned work cleared), config applied to `mm_agent_policy` as actor `operator` on every boot, `/healthz` (200 / 503 with named reasons), `Actor::Operator`, `[telegram].alerts` (admin_chat_id is an error while alerts are on), `db.key` honoured by doctor and daemon, packaging in `packaging/` (unit, sample config/env, runbook).

**Verified (real run, bot @mmatchwise_bot, model gapgpt-deepseek-v4.1-flash, headless):** provision; `doctor --deep` all ok; daemon `/healthz` 200; second instance exits 75; `kill -9` then restart recovers and serves 200; SIGTERM clean stop; `--once` exits 0; `--dry-run`; malformed token exits 78. Unit tests for recovery, provisioning, config pass.

**Found and fixed:** doctor's 1-token probe failed on reasoning models (empty `content`); probe now allows 64 tokens and accepts `reasoning_content`. `[ai].consent_version` default was 1 vs required 2.

**Verified installed (this host, systemd):** `packaging/matchwise.service` installed, provisioned as `matchwise`, `doctor --deep` 7/7 ok (admin chat delivery confirmed), `/healthz` 200; `systemctl kill -s KILL` → systemd restarted the unit (new PID) and `/healthz` returned 200 after restart.

**Not verified / claimed only:** `/healthz` has no bearer token yet (other endpoints are Phase 6); `model_calls_per_day`, cooldown and follow-up/close settings have no policy home yet (Phase 4/5).

## Phase 2 — Always-on Telegram control plane

**Built:** supervisor state machine (stopped, starting, running, backoff, fatal; backoff 1s to 60s; restart after any worker exit; 30s pause on 409; 401 is fatal), `mm_telegram_updates` ledger (claim, handle, done, then send; 3 attempts, then set aside) so replays after a restart never double-send, 403 handling (notifications off, `blocked_users`), 429 handling (`retry_after`, one retry), admin chat commands `/status /pause /resume /spend /digest /veto <run_id>` accepted only from `admin_chat_id` in a private chat (pause and resume audited as `operator`), alerts deduplicated to once per hour via `mm_meta` (`alert_at:<key>`) for invalid token, blocked users, 429, 409, pause, closed AI gate, 5 failed runs, plus a daily digest at 09:00 UTC. `/healthz` reports `telegram_*` reasons; `/metrics` exposes `matchwise_telegram_*`.

**Found and fixed:** the headless daemon never started the agent runtime, so `/healthz` stayed `agent_stopped`; `headless.rs` now starts it. The Phase 0 deep-doctor test expected `max_tokens == 1` after the probe moved to 64.

**Verified live (sandbox bot @mmmatchwise_bot, dummy model):** supervisor reaches `running`, `/metrics` serves the telegram series, `/healthz` ok after the fix.

**Unit/integration tested only:** replay idempotency, poison updates, admin-only pause, blocked user, supervisor restart, 409 alert, fatal 401 with a single alert.

**Not yet verified live (needs a human at the Telegram account):** `kill -9` mid-poll with no lost or duplicated update; `/pause` stopping model calls within one tick; a blocked bot producing exactly one alert. Sandbox alert delivery returned "chat not found" until the admin account sends `/start` to the bot.

**Open:** `cargo test --lib` had 2 failures not from Phase 2: `ai::tests::agent_prompt_limits_actions_and_labels_observations_untrusted` (stale assertion against the current system prompt, fixed in the Phase 2 branch by matching the rewritten prompt) and, before the fix here, the deep-doctor test. The production service still runs the pre-Phase-2 build; deploying needs sudo. Live `admin_chat_id` is not the test account. The model circuit breaker and the full metrics set are Phase 6.

**Live checks (sandbox bot, account 5253123094):** `/start`, `/pause`, `/resume` were processed (3 updates). After `kill -9` and a restart, `/healthz` was ok and 0 updates were replayed. Still not verified live: model calls stopping within one tick of `/pause` (dummy model), blocked-bot single alert, 409 conflict.

**Live check, blocked bot (sandbox bot, candidate 8885932634, admin 5253123094):** after the candidate blocked the bot, the first queued send returned 403 and `matchwise_telegram_blocked_users` went to 1. Over more than a minute of polling it stayed at 1 with no retry storm, and the admin account received exactly one alert ("1 candidate(s) blocked the bot; messaging them has stopped."), confirmed by the operator. Agent-level test `admin_pause_stops_the_agent_tick_before_any_model_call_and_resume_keeps_the_work` added; it does not prove the pause check alone is what stops the tick, because its pool has no AI gate.

**Still not verified live:** 409 conflict, pause with a real model, production deploy. Three `#[ignore]` sandbox helpers (`sandbox_*` in `telegram/tests.rs`) remain for repeat runs.

**Live check, 409 conflict (sandbox bot):** a rival `getUpdates` poll on the same token produced a 409, `matchwise_telegram_conflicts` rose to 1, the daemon stayed up and in `running`, and the admin account received the conflict alert (confirmed by the operator).

**Live check, pause with a real model (sandbox DB, cloud consent recorded by the operator via `provision --accept-cloud-processing`, synthetic profiles only, model gapgpt-deepseek-v4.1-flash):** with work queued at L4, model calls rose 9 to 14 over 2 runs. After `/pause` from the admin chat the policy was paused and the count stayed at 14. A second synthetic profile queued while paused produced no calls and no new runs (flat at 14 for about a minute). After `/resume` the agent picked it up: calls 14 to 20 and runs 2 to 4.

**Caveat:** `mm_agent_runs.stop_reason` does not exist yet (Phase 4), so run outcomes were not inspected. The first pause test alone was not conclusive because the agent might have finished by itself; the queued-while-paused and resume steps close that gap.

**Phase 2 live exit checks:** replay after `kill -9` (no replay), `/pause` stops model calls, blocked bot (one alert, no retry storm), 409 conflict (counter, alert, no crash) are all verified. Not done: production deploy.

**Production deploy (this host, systemd):** the Phase 2 build is installed at `/usr/local/bin/matchwise`; `/healthz` ok, `matchwise_telegram_up 1`, state `running`, bot `@mmatchwise_bot`. `admin_chat_id` changed to 5253123094 at the operator's request (previous file saved as `matchwise.toml.bak-20261206`). Deploy tooling: `packaging/deploy.sh` (stop, back up `/var/lib/matchwise`, swap the binary, wait for `/healthz`, roll back on failure) and the `matchwise-deploy` skill.

**What the first attempt taught us:** the live bot token had been replaced, so Telegram returned 401. The new build correctly went `telegram_fatal`, `/healthz` failed and the script rolled back automatically. The old build then crash-looped on the same token until the operator supplied a new one, which was written to `matchwise.env` (0600, not printed). Fixed in `deploy.sh`: the binary check used `--help`, which started the desktop app and hung; it now uses `ldd`.

**Not verified after deploy:** an alert reaching 5253123094 from the production bot, and a production `/pause` round trip (needs 5253123094 to message `@mmatchwise_bot`).

**Production round trip (live bot @mmatchwise_bot, admin 5253123094):** the operator sent `/status`, `/pause` and `/resume`; the daemon's processed-updates counter went to 3, `/healthz` stayed ok, the bot stayed `running` with no blocked users or conflicts. The reply content was confirmed by the operator only; I did not read the paused state from the database.

**Production round trip, replies confirmed by transcript from the operator:** `/status` returned L4Autonomous, not paused, AI gate open, Telegram running, 0 runs in progress, 0 outbox pending; `/pause` returned "Paused. No further model calls will start."; `/resume` returned "Resumed." Phase 2 is verified live on the production bot.

**Test suite after deploy:** `cargo test --lib` gave 572 passed, 1 failed, 10 ignored (the ignored ones include the `sandbox_*` live helpers). The one failure was `ai::tests::agent_prompt_limits_actions_and_labels_observations_untrusted`, a stale assertion against the system prompt in `agent/protocol.rs`; it was not caused by Phase 2. The assertion now matches the rewritten prompt (approve via transitions, reject with a reason), and the suite is 573 passed, 0 failed, 10 ignored.

**Phase 2 status:** built, deployed and verified live on the production bot (`@mmatchwise_bot`). Open items: the leftover `/var/lib/matchwise.failed-20261206T182243Z` copy (delete when the operator agrees; needs sudo) and revoking the tokens, model key and sudo password that were shared in chat. The stale prompt test is fixed.
