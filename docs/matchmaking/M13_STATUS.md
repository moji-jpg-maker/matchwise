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
