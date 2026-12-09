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

## Phase 3 — self-service candidate intake (tested; deployed)

**Built:** `telegram/registration.rs` plus the schema in `migrations/20261207000000_add_telegram_registration.sql` (`mm_registrations`, `mm_registration_events`). A chat with no invitation can now register itself when the operator has opened registration: `/start` creates a `draft` profile and a link, then the wizard runs language → human challenge → consent → scripted field questions → `active` and a work item. The wizard state lives in the same `mm_telegram_state` row the editor uses, so a restart resumes it; `/start` mid-wizard resumes rather than resets, and `/stop` archives the draft and drops the link. Consent decline deletes the draft, the link and the registration row.

**Wiring:** `engine::handle_message` throttles unlinked chats and active registrations (20 messages per minute per chat, `mm_registration_events`) and ignores blocked chats; `unlinked()` starts registration only when `telegram_open_registration = 1`; `command()` routes `/start` and `/stop` through the registration module when a registration is active; `flow_text` dispatches `flow = "register"`; `handle_callback` handles `reg:*` before the consent gate; `edit_callback` now serves both `flow = "edit"` and `flow = "register"` and records `Actor::Candidate` for the latter; `advance_edit` keeps the flow string. `runtime/provision::apply_config` writes `telegram_open_registration` and `telegram_registrations_per_day` from the config file on provision, boot and reload, and the outbox loop calls `registration::queue_reminders` every ~10 minutes.

**Behaviour details:** reminders are deterministic (24h, then 48h later, archive at 7 days from `started_at`), never call the model, skip chats that blocked the bot, and respect message counts. Admission is bounded by a per-day cap (config, default 50), 20 new chats per hour org-wide, and an operator blocklist (`telegram_blocked_chats`, `registration::block_chat` / `unblock_chat`). `open_registration = false` (the default when the meta key is absent) keeps today's invite-only behaviour, so the existing unlinked-chat test is unaffected. Drafts never appear in `list_profiles(false)`, are never enqueued for the agent, and `recovery` drops any work item whose profile is not `active`. Photo collection is deliberately after completion (optional, `reg:photo:skip`), a documented deviation from the plan's ordering.

**Tests written (this pass):** `telegram/tests.rs` gained a `// ---- self-service registration` section with helpers
`start_registration`, `challenge_nonce` and `answer`, covering enablement (off by default, on via the meta key),
the full happy path (language → challenge → consent → eight required fields → `active`, `complete` +
`completed_at`, wizard state cleared, one work item, `register_profile` by `candidate`, consent audit `v3`,
completion reply with `reg:photo:skip`), resume/duplicate `/start`, `/stop` archive + fresh start, consent decline
deleting profile/link/registration, button guards (wrong nonce, out-of-state consent, post-completion), skipping a
required field, draft isolation (`list_profiles(false)`, `scheduler::scan`, `recovery`), admission (per-chat throttle,
linked chats exempt, per-day cap, 20 starts/hour, blocklist), reminders (two then archive at seven days, blocked and
notifications-off chats skipped, zero model calls) and config plumbing (`apply_config` writes both meta keys;
consent version 3).

`tests/e2e/mod.rs` gained `registration_flow`, `phase_three_registration_scripted`, `phase_three_registration_live`
(`#[ignore]`) and `observe_registration` (`#[ignore]`, prints `mm_registrations`, `mm_agent_work` and
`mm_agent_runs` for `MW_CHAT_ID` from `MW_SANDBOX_CONFIG`). The scripted flow self-registers two chats through the
fake Bot, runs extraction/acceptance/match/introduction with `ScriptedLlmBackend`, asserts both profiles `active`,
one `IntroductionProposed` match, candidate-attributed provenance, both introductions accepted, and an
agent-recorded `first_meeting` outcome and closure. Like the phase-zero harness it drives `agent::run` with the
scripted backend directly rather than `scheduler::run_once`, because the scheduler constructs its own HTTP backend;
it also seeds one synthetic intake note for the first registered profile so extraction and acceptance are exercised
(a registration itself has no free-text note).

**Verified (this pass):**
- `cargo test --offline -p matchwise --lib` → 585 passed, 0 failed, 12 ignored.
- Re-run after the probe additions (`observe_registration` and the `button_prefix` E2E helper):
  `cargo test --offline -p matchwise --lib` → 585 passed, 0 failed, 13 ignored (the extra ignored test is
  `observe_registration`; the registration and phase-three scripted tests are green).
- `cargo test --offline -p matchwise --lib telegram::tests::` → all registration tests green; the rest of the
  module unchanged.
- `cargo test --offline -p matchwise --lib agent::tests::e2e::phase_three_registration_scripted` → green.
- `cd frontend/src-tauri && cargo build --release --bin matchwise` → succeeded; binary at
  `/home/mojtaba/projects/matchwise/target/release/matchwise`.

### Production deploy (this host, 2026-12-07)

The new build is installed and running with `open_registration = true`. The deploy followed the skill's
stop → backup → swap → start path:

- Config backup: `/etc/matchwise/matchwise.toml.bak-20261207T061541Z` (the deploy script does not back up the
  config, so it was copied first).
- Data backup: `/var/backups/matchwise/data-20261207T061556Z.tar`; previous binary:
  `/var/backups/matchwise/matchwise-20261207T061556Z.bin`.
- Deployed with `open_registration = false`; `/healthz` returned `ok`, the journal showed a clean boot
  (recovery 0 interrupted runs / 0 orphaned work, bot `@mmatchwise_bot` running), and
  `matchwise doctor --deep` returned 7 ok, 0 warnings, 0 failed (config, database 37 migrations, disk, model
  HTTP 200, Telegram `getMe`, admin-chat delivery, clock).
- Flipped `open_registration = true`, restarted the unit, and `/healthz` returned `ok` again with a clean boot.
  Boot calls `provision::apply_config` before serving health and exits non-zero if it fails, so a healthy boot
  means the `telegram_open_registration` meta key was written.
- Installed `/usr/local/bin/matchwise` SHA-256 matches `target/release/matchwise`
  (`702aba7cea7ed74d630d410966129a2f1fa7246752296ade9bb612a87d56414e`).

### Production round trip (observed + verified from DB, 2026-12-07)

The two-account self-service round trip was run against the production bot `@mmatchwise_bot` with
`open_registration = true`: two test Telegram accounts sent `/start`, completed the wizard
(language → challenge → consent → the eight fields) to `active`, and accepted the introduction.

Re-checked directly on this host after the run:
- `systemctl is-active matchwise` → `active`; `curl 127.0.0.1:8787/healthz` → `200 ok`.
- `/etc/matchwise/matchwise.toml` has `[telegram] open_registration = true`.
- Installed `/usr/local/bin/matchwise` SHA-256 still matches `target/release/matchwise`
  (`702aba7cea7ed74d630d410966129a2f1fa7246752296ade9bb612a87d56414e`).
- Journal shows a clean boot (recovery 0 interrupted runs / 0 orphaned work, bot `@mmatchwise_bot` running).

Verified from the database via `observe_registration` against a consistent snapshot (brief stop → copy →
start; `/healthz` back to `200 ok` immediately). Both registrations are `complete` and one match ran the full
loop:

- chat `8885932634` → profile `e30d48d1…`, `complete` at 06:22:54Z; chat `5253123094` → profile `29cdbe60…`,
  `complete` at 06:24:20Z. `telegram_open_registration` meta = `"1"`.
- One match `eca17832…` between the two: `identified` → `recommended` → `reviewed` → `approved` →
  `introduction_proposed` by `agent:3`; the `introduction` and `both_interested` outbox messages were sent
  (06:56:40Z, 07:01:23Z); both candidates answered interested, contact was exchanged, and the match reached
  `closed` with outcome `first_meeting` (outcome_by `matchmaker`) at 07:17:11Z after conversation → meeting →
  feedback.
- `mm_agent_work` is empty for both profiles (queue drained); `mm_ai_log` shows the agent model calls succeeded.
- Governance held: the agent tried `transition_match → closed` three times (runs 8/9/10) and each was `denied`
  with `policy_or_invariant_denied`; the matchmaker closed it. One early run (run 2) failed with
  `invalid_action_or_model_failure` at 06:56:00Z and the next run recovered and proposed the introduction.

**Still not verified:** the sandbox live E2E (no `MW_SANDBOX_CONFIG`, sandbox bot token or live model key were
available in this window); it remains the pre-production check for future changes.

**Gaps found by the tests (filed, not fixed):**
- After completion, `reg:photo:skip` returns the stale toast: `registration::callback` rejects every `reg:*` button
  once the state is `complete`, before it reaches the `photo:skip` arm. The completion reply still offers the button.
- Skipping a required field advances the queue without storing a value and completion does not re-check required
  fields, so an incomplete profile becomes `active`. The test asserts this current behaviour.
- A duplicate `/start` before consent (`awaiting_language`/`awaiting_challenge`/`awaiting_consent`) is routed through
  the ordinary unconsented-link handler, which shows the `consent:y`/`consent:n` notice instead of resuming the
  language or challenge step. Pressing that notice can set link consent while the registration row stays in its old
  state. Mid-wizard resume after consent is correct and tested.
- The hourly new-chat cap reuses the daily-limit pause text, which is misleading.
- `registration::unblock_chat` is still an operator-only helper with no caller; a 403 stops messages but does not
  ban a chat that later unblocks the bot.

**Operator next steps:** the production two-account round trip is verified end to end. Run
`phase_three_registration_live` against a dedicated sandbox bot before the next change to this path; the
production DB trace above was captured with `observe_registration` against a snapshot
(`MW_SANDBOX_CONFIG=<snapshot>/matchwise.toml`).

**Other notes:**
- Enable the feature in tests with `repo::set_meta(&pool, "telegram_open_registration", "1").await.unwrap()`.
- `mm_registrations` has no `org_id`; it is single-org like `mm_telegram_links`.
- Consent text is version 3 (`repo::CONSENT_VERSION`); any stored link at version 2 will re-prompt.
- `docs/matchmaking/M13_PLAN.md` still lists Phase 3 as planned; this section supersedes it for what is built.

## Phase 4 — trigger-driven scheduler (built, tested and deployed)

**Built:** one additive migration (`migrations/20261207010000_add_agent_triggers.sql`) adds
`mm_agent_work.reason`, `mm_agent_runs.trigger`, `mm_agent_runs.stop_reason`, the
`(org_id, profile_id, created_at)` run index, backfills historical stop reasons (`finished` → `idle`,
otherwise the status) and recreates the match-status trigger with reason `match_status`.
`scheduler::enqueue(pool, profile_id, Trigger)` is now the only work writer: events bump `generation`
and replace the reason, while `scan` uses `DO NOTHING`. `note_inbound`, registration completion,
`enqueue_batch` and the scan all route through it; the dequeue snapshots the current reason into
`mm_agent_runs.trigger`.

The scan now queues only actionable profiles (unprocessed intake note, pending suggestion, unmatched and
never-searched, awaiting-outcome match, or a due follow-up). `process_next` applies the per-profile
rolling-24h run cap and, for `scan`/`retry` only, the cooldown; registration, inbound, batch and
match-status events bypass cooldown. Non-idle runs keep the item and rewrite its reason to `retry`; an idle
`finished` run deletes it. `tick_once` runs the same selection query before constructing an HTTP backend.

`list_work.next` and `finish` share one next-action helper. `find_matches` is no longer offered after an
executed search, so unmatched profiles can become idle. `finish` returns
`{"finished":false,"reason":"intake_pending"|"work_pending","next":...}` while the current policy would
execute the next action; a proposed action still allows finishing. Run stop reasons are `idle`,
`intake_pending`/`work_pending` (step-limit or failure with an executable next action), or the exit cause
(`stopped`, `step_limit`, `failed`, `model_call_limit`, `introduction_limit`, `message_limit`);
recovery writes `interrupted`. `Budgets` now carries `model_calls_per_day`,
`profile_cooldown_minutes`, `profile_runs_per_day`, `follow_up_after_days` and `close_after_days`
(1200/15/12/3/21), validates day ≥ hour, runs/day ≥ 1 and follow-up < close, and `apply_config` copies all
five. `reserve_model_call` enforces both hourly and rolling-24h caps and names the exhausted budget.
`Run`/`AgentRun` expose `trigger` and `stop_reason`, and the runs list shows the stop reason.

**Verified:**
- `cargo test --offline -p matchwise --lib agent::` → 85 passed, 0 failed, 4 ignored.
- `cargo test --offline -p matchwise --lib` → 598 passed, 0 failed, 13 ignored.
- Scripted `phase_zero_scripted` and `phase_three_registration_scripted` are green; both now drive
  `scan` + `process_next` and assert the first run's trigger and idle stop reason.
- New scheduler tests cover actionable-only scan, reason coalescing/trigger snapshot, retry retention,
  cooldown bypass, the run cap, the daily model-cap budget name, stop reasons (idle, step-limit,
  failure, recovery), finish refusal/allowance and `find_matches` suppression.
- `cd frontend/src-tauri && cargo build --release --bin matchwise` succeeded; binary
  `target/release/matchwise`, SHA-256 `c6b31799239c6327c6377a38ed1681099d9621960f57e19277552d8eb4b893cf`.
- Production deploy via `packaging/deploy.sh` succeeded: unit stopped, data backed up to
  `/var/backups/matchwise/data-20261207T172145Z.tar`, previous binary kept at
  `/var/backups/matchwise/matchwise-20261207T172145Z.bin`, new binary installed, unit restarted,
  `/healthz` returned `ok`. `open_registration` remained `true`.
- Journal after restart is clean: migration applied, `recovery: 0 interrupted runs, 0 orphaned work items`,
  daemon ready and Telegram bot `@mmatchwise_bot` running.
- `matchwise doctor --deep` (with the service env): 7 ok, 0 warnings, 0 failed (config, database with 38
  migrations, disk, model HTTP 200, telegram `getMe`, admin chat delivery, clock).

**Live production observation (two human-driven test chats, 2026-12-07 18:42–19:06 UTC):** the two prior
test accounts were wiped first (fresh backup `/var/backups/matchwise/data-20261207T180857Z.tar`), then both
chats registered fresh through `@mmatchwise_bot`. Registration completion enqueued `registration` and the
scheduler started the runs with no manual invocation:
- run 86 (`registration`) searched with no candidate yet and ended `idle`;
- run 87 (`registration`) found the other profile (score 80), created match `fb7d1d36`, analysed it, moved
  `recommended → reviewed → approved → introduction_proposed`, and ended `idle` (12 model calls);
- the introduction and `both_interested` messages were delivered; both candidates accepted, moving the match
  to `contact_exchanged`;
- status changes produced runs 88–91 with `trigger=match_status`, all `idle`;
- an inbound report ("We met for the first time yesterday") produced run 92 with `trigger=inbound`, which
  recorded `outcome=first_meeting` (`outcome_by=agent:92`) and ended `idle`.
Both profiles' work queues drained to empty. The agent's attempt to transition the match to `closed` was
denied by policy/invariant (`policy_or_invariant_denied`); closing remains the matchmaker's/Phase 5 action.
One registration UX gap surfaced: finishing a near-complete profile through `/edit` fills the field but does
not finalize the registration; a subsequent `/start` runs `begin_wizard → complete()` and finalizes it.
Follow-up and close day values are stored in policy but consumed only in Phase 5. Manual `run`/`run_batch`
still bypass cooldown and the per-profile run cap, as intended, but not model-call budgets. A binary rollback
after this policy shape requires restoring the pre-deploy data backup
(`/var/backups/matchwise/data-20261207T172145Z.tar`).

## Phase 5 — complete the autonomous matchmaking loop (built, tested)

**Built:** `Closed` is now reachable from `contact_exchanged`, `conversation`, `meeting` and `feedback`
whenever an outcome exists (`outcome.is_some()` is still required by `validate_transition_by_for`); `Closed`
stays terminal. One additive migration `20261208000000_add_agent_checkpoints.sql` adds
`mm_agent_steps.kind` (`review` default, `checkpoint` for new rows) and `subject_key` (unique where
non-null, e.g. `intro_follow_up:<match_id>:<recipient>` / `intro_close:<match_id>`), a due index
`(kind,status,due_at,id)`, and `mm_agent_messages.day`/`kind` with a partial unique index
`(profile_id,match_id,kind,day)` for `match_id`/`kind` non-null. `queue_agent_introduction` schedules the
follow-up checkpoints (per still-`Unknown` participant, `follow_up_after_days`) and the single close
checkpoint (`close_after_days`) inside its transaction; `subject_key` makes restart/resend idempotent. A new
`schedule_checkpoint {match_id,checkpoint}` tool resolves the same due times and respects
`Step::SendFollowUp`/`Step::Close`. `process_due` claims a due checkpoint (`scheduled → executing`) in the
same conditional update that guards vetoes, enqueues the target with `Trigger::DueStep`, and starts a normal
model run; the model then uses `send_follow_up`/`resend_interest_buttons`, or `record_outcome` (honest
`unknown` when there is no signal) then `transition_match → closed`. Checkpoints are persisted business
state: a closed gate leaves them `scheduled`, and they run after it reopens. `agent::next_action` now
advances pending intake → acceptance → `find_matches` → `create_match` → `analyse_pair` → recommend →
review → approve → `propose_introduction` → `record_outcome` → close → due checkpoint work, all through
`policy_decision`/`decide`; `finish` refuses while executable work remains and its text/prompt now mean "no
further work on this subject now" (no "human approval"). Outbound admission is deduped per UTC day: one
`introduction` per recipient per match, one `agent_message`/`request_info` per `(profile,match,kind,day)`,
one `intro_reminder` per recipient/match/day (2-lifetime cap kept), and same-day resends are refused while a
later-day resend remains allowed within caps and only while the answer is `Unknown`. Audit rows record only
status/enums (`checkpoint_scheduled`, `checkpoint_run`, `match_outcome`, `match_transition`) with
`match_id`/`kind` only for checkpoints; no free text, scores or identifiers.

**Verified:**
- `cargo test --offline -p matchmaking-core` → all suites green (incl. `closed_is_reachable_from_every_post_contact_stage_once_an_outcome_exists`).
- `cargo test --offline -p matchwise --lib agent::` → 88 passed, 0 failed, 4 ignored.
- `cargo test --offline -p matchwise --lib` → 609 passed, 0 failed, 13 ignored (loopback e2e run outside the sandbox).
- Scripted `phase_zero_scripted` and `phase_three_registration_scripted` drive the real close path (outcome at
  `contact_exchanged`, agent `transition_match → closed`) with no harness-driven stage transitions.
- New Phase 5 tests: checkpoints scheduled exactly once (3 rows) and re-scheduling ignored; due follow-up runs
  with `trigger=due_step`, sends one template and marks the checkpoint `executed`; due close records `unknown`
  then closes with `outcome_by=agent:<run>`; vetoed/gate-closed checkpoints never run until ready; per-day
  message dedupe blocks a second same-kind send and allows the next day; `finish` wording.

**Verified (release deploy, 2026-12-08):** release binary
`target/release/matchwise` (SHA-256 `d44d413d962d8a631612b2c71de5a5cdee9cba92a5a53bd7b4a35ebc1230d0c7`)
built and shipped with `packaging/deploy.sh`: unit stopped, data backed up to
`/var/backups/matchwise/data-20261208T141719Z.tar`, previous binary kept at
`/var/backups/matchwise/matchwise-20261208T141719Z.bin`, new binary installed, unit started,
`/healthz` returned `ok`. The Telegram token in `/etc/matchwise/matchwise.env` was replaced (env backed up
first). Candidate/business tables and `mm_photos` were then cleared for a fresh release run while keeping
`mm_meta` (AI config + cloud consent), `mm_agent_policy`, the registry, rule sets and scoring configs; the
DB now has 0 profiles and 0 matches. `matchwise doctor --deep` after the reset: 7 ok, 0 warnings, 0 failed
(config l4; database 39 migrations, policy v3 L4Autonomous; disk; model HTTP 200
`gapgpt-deepseek-v4.1-flash`; telegram `getMe` as the new bot; admin chat delivery; clock 0s).

**Verified live (release run, 2026-12-08, two real accounts, real model, zero manual transitions):** both
accounts ran `/start` → consent → profile; the agent then drove the whole loop on its own. Match
`e03817b8` event trail: `identified → recommended → reviewed → approved → introduction_proposed` (run 95,
`trigger=registration`); introductions delivered to both; both tapped interested → `both_interested` →
`contact_exchanged` (system); 3 checkpoints scheduled (`intro_follow_up:<match>:<recipient>` ×2 at
`follow_up_after_days`, `intro_close:<match>` at `close_after_days`); the candidate's inbound message
(run 100, `trigger=inbound`) recorded `outcome=first_meeting` with `outcome_by=agent:100` and closed the
match. Audit for the run contains only enums/field names (`match_outcome=first_meeting`,
`match_transition=contact_exchanged -> closed`, `checkpoint_scheduled=follow_up|close`) — no free text,
scores or identifiers. A same-day `resend_interest_buttons` was refused (`tool_failed`) before the answers
changed, as the per-day dedupe intends.

**Not yet verified live:** the follow-up/close checkpoints at the 3-day/21-day marks (scheduled and left
`scheduled`; they will run as due steps and no-op once the match is terminal).

## Phase 6 — operability, safety and alerting (built, unit/DB tested)

**Built:**
- `migrations/20261210000000_add_model_usage.sql`: `mm_model_usage(id, org_id, at, kind, outcome, input_chars,
  output_chars)` indexed on `(org_id, at)`. No profile ids and no text. `ai::repo::record_usage` is written from
  `agent/mod.rs` (after parsing, so an unparseable action is `invalid_action`) and `ai/service.rs`.
- Config: `[ai].input_usd_per_million`, `[ai].output_usd_per_million`, `[autonomy].daily_spend_cap_usd` (0 turns the
  trigger off; the metric is still reported). `apply_config` writes `spend_price_input`, `spend_price_output` and
  `spend_cap_usd` to `mm_meta`. Spend is `ceil(chars/4)/1e6 × price` per row over the rolling 24h.
- `runtime/circuit.rs`: DB-derived breaker. Open when the last five usage rows are non-`ok` and the newest is under
  five minutes old; half-open after five minutes (one probe). Checked in `scheduler::tick_once` before `prepare_for`
  and in `run_loop` before `reserve_model_call`; the latter returns stop reason `circuit_open`.
- `runtime/metrics.rs`: process counters (`agent_runs_total{status,reason}`, `model_calls_total{outcome}`,
  `registrations_total{event}`, `invariant_violations_total{kind}`, `auto_pauses_total{reason}`,
  `alerts_total{key}` with date suffixes dropped) plus DB-backed gauges (`queue_depth`, `spend_usd_estimate`,
  `agent_paused`, `circuit_open`, `registration_suspended`). The Telegram series are kept.
- `runtime/ops.rs`: one set of operator actions for the admin chat and the HTTP API (status, pause, resume, spend,
  veto, digest). Pause reasons must match `^[a-z0-9_]{1,40}$`. Audit rows use `Operator`/`System` and fixed action
  names; an operator pause or resume deletes the `auto_pause` meta.
- Admin HTTP API on the existing loopback listener: `/healthz` and `/metrics` are token-free; `/v1/*` needs
  `Authorization: Bearer` compared in constant time (missing/empty token file → 503 `admin_api_disabled`; wrong token
  → 401). Endpoints: `status`, `pause`, `resume`, `reload` (422 issue list; reports restart-required fields),
  `spend`, `runs?limit=` (default 50, max 200, no profile ids), `veto/{run_id}`.
- `matchwise ctl` (blocking reqwest): `status | pause --reason | resume | reload | spend | runs --limit | veto`,
  `--json`, exit codes 0/1/2/3.
- `runtime/monitor.rs` (daemon task every 30s) plus `telegram/alerts.rs` (the shared `Alerter`). Triggers:
  >50% non-`ok` in the last 20 rows (needs 20 rows in the last hour), five failed runs, >10 `rate_limited` in 60s,
  duplicate sent outbound rows for the Phase 5 deduped kinds (also increments `invariant_violations_total`), and 24h
  spend above 80% of a positive cap. Auto-pause sets `policy.paused`, writes `auto_pause = {reason, at, until}`,
  audits `agent_auto_paused` and alerts `auto_pause:<reason>`. At expiry it re-checks only data after `at` (spend
  uses the absolute 24h); clear → resume + `auto_resumed`, otherwise extend 30 minutes. Three same-reason pauses in
  six hours remove the meta and alert `auto_pause_sticky`. A resume from elsewhere deletes leftover meta.
- Registration surge: started in the last hour > `max(5, 3 × p95)` over the 168 previous hourly buckets; suspends
  self-registration for 30 minutes and re-checks at expiry. Invitations and existing chats are unaffected; a
  suspended `/start` gets the existing "registration is closed" text.
- Richer 09:00 UTC digest in `ops.rs`: runs by status/stop reason, messages sent/failed, introductions, outcomes,
  spend and model calls, operator/automatic pauses, open failures and circuit state. Counts and enum values only.
- Docs: runbook updated with `ctl`, alert meanings, auto-resume/sticky behaviour and the spend keys.

**Verified (this pass):** the full `matchwise` library suite passes (665 tests, 13 ignored) and `matchmaking-core`
passes, including `phase_zero_scripted` and `phase_three_registration_scripted` run outside the sandbox.
`runtime::` tests pass including circuit states, spend maths, pause-reason validation, metrics exposition, config
parse/validation and `apply_config` spend meta; monitor DB tests pass for auto-pause → cooldown → auto-resume, spend
extension, the third-pause sticky rule, an operator pause surviving expiry, duplicate-outbound pause + one alert,
registration surge suspend/lift, a `rate_limited` burst pausing once then resuming, and five `server` errors opening
the circuit with exactly one alert; the usage schema test confirms no text/ids; token comparison test passes. The
agent harness confirms an unparseable action is recorded as `invalid_action` and an open circuit stops the run with
stop reason `circuit_open` without calling the model. The HTTP endpoint tests run in-process (no socket) and cover
token/503/401, pause→status→resume audit, reload 422/version/restart fields, runs without `profile_id`, and veto.

**Verified live:** deployed with `packaging/deploy.sh` to the local systemd unit (`/healthz` healthy, data backed up
to `/var/backups/matchwise`). `matchwise ctl status / pause --reason test / resume` round-trips over the admin API,
with the policy version bumping 1→2→3, and `/metrics` exposes every Phase 6 series (`matchwise_spend_usd_estimate`
reads a clean `0` with no usage rows).

**Claimed only / not verified here:** the broader chaos sweep asserting each failure mode produces exactly one alert
key and a bounded end state. Prometheus counters reset on restart by design; gauges and anomaly decisions read the DB.
