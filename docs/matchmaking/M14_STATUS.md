# M14 status — Staff bot, access and ops

The desktop is feature-frozen from this milestone on: its Tauri commands are thin wrappers over pool-taking service
functions, so the same behaviour can run headless.

## Phase 1 — Second bot, staff access and ops

**Built:**

- **Service extraction.** Every command in `mm/commands.rs`, `ai/intake_commands.rs`, `ai/commands.rs`,
  `mm/match_commands.rs`, `telegram/commands.rs` and `agent/commands.rs` now has a `pub(crate) async fn` body that
  takes `&SqlitePool` (named after the command without its `mm_`/`tg_`/`ai_` prefix, following `run_batch`); the
  `#[tauri::command]` is a one-line wrapper. No behaviour changed.
- **Second bot.** A staff bot runs next to the candidate bot in the headless daemon. `Ctx` carries which `Bot` a run
  belongs to; `process_update` dispatches candidate updates to the existing engine and staff updates to
  `staff::engine::handle_update`. Photo downloads, reminders and the tidy-up pass run only for the candidate bot; the
  outbox loop only takes its own bot's rows.
- **Schema.** `mm_telegram_updates` has a `bot` column and a `(bot, update_id)` key; `mm_outbox` has `bot`, a
  nullable `profile_id`, a `chat_id` and a per-bot due index with a CHECK that a candidate row has a profile and a
  staff row has a chat. `mm_audit_log` gained `staff_chat_id`. Four staff tables were added empty: `mm_staff_state`,
  `mm_staff_handles`, `mm_staff_ephemeral`, `mm_staff_jobs`. Ledger and outbox functions take a `Bot`; the last
  handled id is per bot (`telegram_last_update_id` / `staff_last_update_id`).
- **Telegram API.** `edit_message_text`, `delete_message`, `send_document` (multipart), `set_chat_commands`
  (`BotCommandScopeChat`) and `clear_default_commands`; a "message is not modified" 400 counts as success. `Reply`
  gained `Edit`, `Delete`, `Document` and `Menu`, all sent through `perform`.
- **Config `[staff]`.** `token_env` (default `MATCHWISE_STAFF_TOKEN`), `token_file`, `api_base`, `alerts` and
  `[[staff.members]]` (`chat_id`, `role`, `name`), with `deny_unknown_fields`. The staff bot is enabled only when a
  staff token resolves. Validation rejects an unknown role, a zero or duplicate chat id, a staff token identical to
  the candidate's, and (with the staff bot on) no owner unless `admin_chat_id` can stand in as one named `admin`.
- **Runtime.** `Alerter` holds a list of recipients: every owner through the staff bot when it is on, otherwise
  `admin_chat_id` through the candidate bot. Alerts and the 09:00 digest go to all of them, deduplicated per key. The
  daemon starts a second supervisor and exposes the staff runtime in `/healthz` and `/metrics` with a `bot` label.
- **Staff bot (`src/staff/`).** A private-chat allowlist with `owner`/`matchmaker` roles, a persistent home menu, a
  bilingual (Persian-first) locale stored in `mm_staff_state`, and owner-only `/ops` (`status`, `pause`, `resume`,
  `spend`, `digest`, `veto`, `reload`, `doctor`). Ops actions are audited with `audit_as_staff`, actor `Operator` and
  the owner's chat id. Callback data is `area:action[:id]`, checked against Telegram's 64-byte limit.

**Verified (unit/integration):** access refusal (once an hour per chat) and group silence; matchmaker `/ops` denial
with no audit; owner pause/resume audited as `operator` with `staff_chat_id` and source `staff_bot`; reload adds and
removes members without a restart and re-pushes scoped commands; config validation for roles, chat ids and tokens;
alerts reach every recipient once per key; per-bot ledger and outbox; `/language` survives a restart; the home menu
edits in place.

**Rollout:**

1. Each owner must `/start` the staff bot once before alerts can arrive.
2. Deploy to staging with `packaging/deploy.sh` (wipe the DB).
3. Done when both bots are polling, an owner can run `/ops status`, `/ops pause` and `/ops resume` from the staff
   bot, and a matchmaker is refused.

## Phase 2 — Autonomous intake, plus profile oversight

**Built:**

- **One durable queue.** `mm_intake_queue` holds one row per bundle (a person's text and photos) from three sources:
  a message staff forward to the staff bot, a live post in an allowlisted channel, and a one-off Telegram Desktop
  export. `source_key` is unique so the same post never enters twice whether it arrives live, forwarded or exported;
  `text_hash` is the normalized text so the same person pasted twice is marked `duplicate`. `mm_duplicate_flags`
  records a phone number that already belongs to another profile; both profiles stay active.
- **Grouping.** `intake/segment.rs` is a pure function used by the export, document and forward-fixture paths (the
  live collectors in `live.rs` still fold messages one at a time; see the limitation below). Every text-bearing unit
  is one person; a captioned album is one unit and keeps its own photos. Each run of photo-only units between two
  people is resolved by evidence, never by "whoever is open": a unit goes to the only person in reach (120 s of post
  date for channel/export, a 20 s quiet gap for forwards, measured on original post dates); a unit in reach of both
  is cut at the run's clearly largest gap (at least 3 s and twice the runner-up); where no gap stands out the
  channel's own layout (photos before or after the profile, inferred from the clear runs and trusted only when one
  layout explains 90% of at least 5 of them) decides; anything else stays unplaced and becomes an `orphan` photo
  bundle. An album is never split. Text is capped at 64 KB and photos at ten, and the extras are reported
  (`dropped_photos`). A bundle with no text becomes `orphan`. `import-channel --dry-run` prints how every photo was
  placed (by reach, by gap, by layout, unplaced) so the thresholds can be checked on the 200-post sample.
- **Known limitation (live path).** `live.rs` accumulates one message at a time and still joins a photo to the open
  row when it is inside the window, so a live channel or forward stream that posts photos *before* the profile text
  can attach those photos to the previous profile. The export path does not have this problem. Fixing it needs the
  collector to keep its units and re-segment when a row closes.
- **Source keys.** Channel content, its forwards and the export share `ch:<-100…id>:<first message id>`; the export's
  bare channel id is normalized to the `-100` form. Other forwards use `fw:<chat>:<message id>`.
- **Live sources.** While no editor flow is open, a non-command text/photo/image-document from an allowlisted staff
  chat goes into that chat's `collecting` row; a 5 s ticker closes quiet rows. The staff bot keeps one receipt per
  bundle and edits it in place: Collecting → Queued → Created (name, field count, photo count, ⚠ duplicate) or Failed.
  `channel_post` updates are read only from `[intake] channels`; every other channel is ignored.
- **Backfill.** `matchwise import-channel <export_dir> [--dry-run]` reads `result.json` (string or entity-array text,
  `photo` and image `file`s), segments the posts, and writes `queued` rows that reference the absolute photo paths.
  Re-running is idempotent through `source_key`; `--dry-run` writes nothing.
- **Worker.** A daemon task (`[intake] concurrency`, default 2) takes `queued` rows oldest first: create the profile
  and its intake note, run Rules+AI extraction over every eligible field with preferences on as `Actor::System`, run
  `mm::autonomy::settle_intake`, attach photos (`add_paths` for the export, `add_bytes` for Telegram downloads), set
  the profile active, flag a phone duplicate, and enqueue it for matching (`Trigger::IntakeBatch`).
- **Auto-fill.** `settle_intake` accepts every pending field and preference suggestion regardless of confidence or
  ambiguity, taking the highest-confidence suggestion per field (AI over rules on a tie). Each value still goes
  through `autonomy::decide(ApplyField{AcceptExtraction, …})`, so pause, the AI gate and the level apply; only the
  acceptance threshold is skipped. A value a person entered is never overwritten, and every applied field is an
  undoable agent action.
- **Gating and budget.** When ops is paused or the AI gate is closed the worker waits (one alert) rather than
  processing rules-only. A separate `[intake] model_calls_per_day` (default 5000) counts today's intake runs and
  sleeps until the next UTC day when exhausted. Failures retry with backoff up to `max_attempts` then go `failed`;
  `/intake` → Retry failed requeues them, and a restart resumes a row left `processing`.
- **Progress.** `matchwise ctl intake` (`GET /v1/intake`), the staff bot's `/intake` and the 09:00 digest show
  queued, done, failed, orphan and duplicate counts plus today's AI usage.
- **Oversight.** `/find` searches by name or field (8 per page, edited in place); the card is grouped by section with
  provenance badges and a source line, and masks sensitive/NEVER_SHARED values (other than the name) behind a
  Reveal button. A reveal, the intake note and photo views are separate short-lived messages (`mm_staff_ephemeral`,
  deleted after ten minutes by a sweeper that also runs at startup) audited by field name only. The staff editor
  reuses `telegram/fields.rs` for typed parsing and the option keyboards, and supports editing a field (stored as
  matchmaker provenance), activate/archive, delete (with confirm), photo add/delete, preferences, the Telegram link,
  undoing agent-applied values, and the leftover-suggestion queue (accept, verify, edit-and-accept, reject). Every
  mutation is audited with `audit_as_staff`; long ids travel in `mm_staff_handles` so callbacks stay under 64 bytes.

**Verified (unit/integration):** the segmenter fixtures (captioned album, text-then-photos, photos-then-text,
back-to-back profiles, orphan, >10 photos, the 64 KB cap, export albums by timestamp, photos-before not taken by the
previous profile, a run cut at its largest gap, albums never split, ambiguous runs left unplaced, an inferred layout
applied and a split layout not trusted, forward runs measured on original post dates) and a photos-before export
through the importer; the export parser (string and
entity-array text, photo/file, missing file, service message, channel-id normalization); import idempotency and a
dry run that writes nothing; dedup (a forward of an exported post, the same text, a phone match that flags the pair);
live accumulation (quiet-window close, receipt edits, non-allowlisted channel ignored, allowlisted post queued, and
nothing collected when `[intake] enabled` is off); `settle_intake` (low-confidence and ambiguous values applied and
undoable, a human value never overwritten, highest confidence and AI-on-tie, pause and a closed gate hold everything,
preferences applied); the worker end-to-end with a scripted model (a forward becomes an active profile with fields
filled, the photo attached, the matching scheduler enqueued and the applied values undoable), a failure that retries
then ends `failed`, an exhausted budget that holds the queue, and a restart that resumes a row without a second
profile; and oversight (masked values never in the card HTML, reveal and photo-view audited by field name, an expired
reveal deleted at startup, edits stored as matchmaker provenance, leftover verify and edit-and-accept, `/find`
pagination that keeps the search, and a duplicate that can archive either side). The candidate `/edit` suite passes
after the extraction to `telegram/fields.rs`.

**Rollout:**

1. Set `[intake] enabled = true`, add the live channel ids to `[intake] channels`, make the staff bot an admin of
   each, and keep the autonomy level at L2 or higher with AI configured and consented.
2. Stage with `packaging/deploy.sh`, then run `matchwise import-channel <export_dir> --dry-run` and a 200-post real
   import before the full backfill. The export directory must stay in place until the backlog is processed.

## Phase 3 — Document intake

**Built:**

- **Source.** `SourceKind::Document` (`"document"`) joins forward, channel and export in the queue. The column is
  free-form TEXT, so no migration was needed. `telegram::types::Document` gained `file_unique_id` (with a fallback to
  `file_id` when Telegram omits it).
- **Parsing (`intake/document.rs`).** A `.txt` or `.json` file sent to the staff bot is checked against a 2 MB limit
  and UTF-8, a leading BOM is stripped, and the existing core parsers split it (`split_corpus` for `.txt`,
  `parse_json_corpus` then `parse_entries` for `.json`). `classify` goes by extension first (case-insensitive), then
  MIME type; anything else is refused. Malformed JSON is an error and writes nothing.
- **Queueing.** Each entry becomes a `document` row with source key `doc:<file_unique_id>:<index>` (1-based, counted
  before empty entries are dropped, stable across re-uploads). A real `# heading` is prepended to the text so the name
  reaches extraction. Rows go through `insert_bundle`, so the same file again adds nothing and the same person in a
  different file is skipped by text hash. `repo::batch_counts` and `repo::set_receipt_for_prefix` match rows with
  `substr(source_key, 1, len(prefix))` rather than `LIKE`, because a file id may contain `_`.
- **Staff bot.** `/batch` (Area::Intake, added to both roles' menus as "Upload a file") asks for a file and opens the
  `batch_upload` flow. A non-image document sent with no flow open also goes to the batch handler; an image document
  still goes to the Phase 2 photo path. The handler checks kind and declared size before downloading, re-checks the
  real size, parses, enqueues, and audits `staff_batch_upload` (file id only, never contents).
- **One summary.** `Reply::BatchReceipt` is sent once by the worker, which then points every row in the batch at it.
  The summary shows queued, skipped (already seen), dropped (empty), truncated, done and failed, and notes that
  processing waits while ops is paused or the AI gate is closed. For `document` rows the worker ignores the per-row
  Created/Failed text and recomputes `batch_counts` in the chat's locale; a row that finishes before the message id is
  saved edits nothing, and a later row corrects the counts.

**Verified (unit/integration):** `.txt` with `---` separators and with blank-line blocks (one row per person, a
`# Name` heading kept in the text); a `.json` array of strings; malformed and non-array JSON refused with no rows;
over-2 MB and non-UTF-8 bytes refused with no rows and a BOM accepted; re-uploading the same file adds nothing and the
same text under another file is skipped; empty entries dropped with source-key indexes unchanged; `batch_counts`
matches only its own prefix when the uid contains `_`; a worker end-to-end run turns a document row into an active
profile with no photo download attempted and the shared summary edited. Staff: `/batch` then a file gives one summary
whose receipt id every row carries; a bare file is batched; a `.pdf` is refused; an over-2 MB declared size is refused
without downloading; `/batch` is refused when intake is off; a matchmaker can use it; the audit row holds no text; and
an image document with no flow open still goes to photo intake.

**Rollout:**

1. Deploy with `packaging/deploy.sh`.
2. On staging, send a 3-entry `.txt` and a `.json` file to the staff bot, then upload the same file again to confirm
   it adds nothing.

**Live verification (2026-12-10, clean database):** `[intake] enabled = true` was missing from the deployed config, so
`/batch` first answered "Intake is disabled." Adding the section and reloading fixed the bot, but the intake worker is
only started at boot; a service restart is required after switching intake on. With the worker running: a real
3-profile `.txt` queued 3 and finished 3 active profiles (names extracted from the template headings); a real
3-profile `.json` from the matchmaker account queued 3 and finished 3; re-sending the same `.txt` queued 0 and
reported 3 already seen, leaving the queue at 6 rows. Each batch shared one receipt message (ids 29 and 35), and every
`staff_batch_upload` audit row carried only the file id (`detail = NULL`).

## Phase 4 — Matching, lifecycle and inbox in the staff bot

**Built:**

- **Schema.** One additive migration (`20261213000000_add_staff_inbox.sql`): `mm_invite_needed` (an open row per
  `(profile_id, match_id)` through a unique partial index) and `mm_staff_inbox_events` (a durable fan-out queue with
  `kind`, `profile_id`, an opaque `ref_id`, `created_at` and `pushed_at`). The candidate side writes events and never
  needs the staff list; the headless daemon pushes them.
- **Shared scoring.** `score_candidates(pool, profile_id, rule_set_id)` is extracted from `find_matches_with_total` and
  batch-loads profiles, preferences, Big Five applicability and photo counts once. It skips every profile that shares
  a duplicate flag (open or resolved) with the target. `find_matches_with_total` keeps its sorting and exposure
  logging on top; the agent's `find_matches` tool moves onto it and drops the per-candidate `compute_scorecard` calls.
  `create_match_as` refuses a flagged duplicate pair with a localized error.
- **Held introductions.** For non-agent actors moving to `introduction_proposed`, `transition_match_as` refuses the
  move and holds the pair when either side is unreachable, inserting an open `mm_invite_needed` row and an inbox event
  for each unlinked side. The agent's next-action calls the same `hold_for_invite` helper when an `approved` pair fails
  `check_agent_introduction` only because a side has no link; the unique index keeps it idempotent. Consent in both the
  invite-consent path (`telegram/engine.rs`) and the registration path calls `invite::release`, which resolves the
  profile's open items and enqueues `Trigger::Registration` for the profile and the other side of each held match.
- **Inbox writers.** An inbound `add_message` that is the profile's first unread message, `add_request` when it
  creates a row, an invite-item insert, and a duplicate-flag insert each append one event. Paged listing uses
  `MatchRepo::page` / `page_for_profile`, which load names only for the page's profiles.
- **AI bodies.** `ai::commands::preview_match` and `analyse_match` take a pool; the Tauri commands are wrappers.
- **Staff bot.** New modules `staff/matches.rs`, `staff/find_matches.rs` and `staff/inbox.rs`; `Area::Matches` and
  `Area::Inbox` are built for both roles and `/matches` and `/inbox` join the scoped command menus. Callbacks use the
  `mt:`, `fm:` and `ib:` prefixes (each within 64 bytes); transition/response/outcome buttons carry
  `mm_staff_handles` tokens recording `{match_id, from_status, action}`, and a tap whose `from_status` no longer
  matches the live status gets a stale toast and a re-rendered card. The profile card gains "Find matches" and
  "Matches".
- **Find matches.** Uses the only active rule set (or a picker when there are several), calls
  `find_matches_with_total(limit 50)` once and caches ids and scores in a handle, so paging shows eight rows per page
  without rescoring. Each row shows the full name, score, eligibility and its top strengths and concerns, with Score,
  Create match and Open buttons; Score shows the dimension breakdown.
- **Matches.** A status filter with counts from `match_counts`, then eight per page. The card shows both names (all
  other values masked), status, score, eligibility, dimensions, both responses, outcome, hold/hidden flags, note count
  and the last five transitions without reason text. Buttons come only from `MatchStatus::allowed_next()`, responses
  only while `can_record_responses`, outcomes only while `can_record_outcome`, plus hold/release, hide/unhide, notes,
  rescore, undo of the latest agent transition, introduction preview, AI preview and AI analysis. Reject, override,
  hold and note text are entered through `mm_staff_state` flows, and `/cancel` clears them.
- **Sensitive output.** Introduction previews, AI prompt previews, analyses and message threads are sent as ten-minute
  ephemeral messages and audited as `staff_intro_preview`, `staff_ai_preview`, `staff_ai_analysis` and
  `staff_view_messages`, with no text.
- **Inbox.** Sections with counts: unread messages, data requests, invite needed and duplicates (the duplicate actions
  reuse Phase 2). A thread shows the last ten messages and marks them read; actions are Reply (into the candidate
  outbox via `send_message`), Request info from one side (`request_info`) and Resolve. Invite-needed items have
  "Create invite", which sends the `create_invite` link as an ephemeral message and audits `staff_invite_created`.
- **Push fan-out.** A five-second loop next to the ephemeral sweeper sends unpushed events to every current member via
  `enqueue_staff`; the text is the kind label plus the profile's short reference and an Open button, never message
  text. It then stamps `pushed_at`.
- **Audit.** Every staff mutation calls `audit_as_staff(Actor::Matchmaker, …, chat_id)` with fixed action and detail
  tokens (for example `staff_match_transition` with detail `from->to`). Free text stays in `mm_match_events` and
  `mm_match_notes`.

**Verified (unit/integration):** the buttons offered equal `allowed_next()` for every status, and response and outcome
buttons follow `can_record_*`; a stale transition callback is rejected and changes nothing; reject and override require
reason text (an override at least three characters) and the audit row holds no text; undo of an agent transition
restores the previous status; find matches pages from the cache with no rescoring and Create match works; a staff move
to `introduction_proposed` with an unlinked side is refused, raises an invite item and an event, and queues no outbox
rows; "Create invite" sends an ephemeral link the sweeper deletes; a Reply lands in the candidate outbox and in
`mm_telegram_messages` as outgoing; `request_info` reaches only the chosen side; every new callback token is at most 64
bytes. Inbox/push: a fan-out reaches every member once, the pushed text never contains the message text, and a second
unread message from the same profile does not push again. Agent/core: duplicates never appear in `find_matches`, the
agent's `find_matches` or `create_match_as`; an agent-approved pair with an unlinked side creates an invite item and
sends nothing; consent release resolves the item and enqueues the scheduler for both sides. Paging is checked across
30 matches and 30 candidates.

**Scale (release, `scale_twenty_thousand_profiles`):** with 20,000 active profiles, `find_matches_with_total` took
**1.47 s** (limit 10 s) and a staff matches page took **1.04 ms** (limit 1 s). Reproduce with
`cargo test -p matchwise --lib --release staff::tests::scale_twenty_thousand_profiles -- --ignored --nocapture`.

**Rollout:**

1. Deploy with `packaging/deploy.sh`.
2. On staging, approve a match between a forwarded (unlinked) profile and a linked one.
3. Confirm the invite-needed push, create the invite, claim it from a test account, and confirm the introduction
   reaches both sides.

## Phase 5 — Agent, settings, advanced config, export and questionnaires

**Built:**

- **Service extraction.** Rule sets (`list/get/save/archive`), scoring configs (`list/get/save/archive`), the
  questionnaire commands (`q_list_instruments`, `q_save_instrument`, `q_archive_instrument`, `q_profile_responses`,
  `q_assign`), `ai_save_settings`, `ai_set_cloud_consent`, `ai_test_connection`, `mm_exposure_summary` and
  `mm_ranking_readiness` gained pool-taking bodies; the Tauri commands are thin wrappers. `agent::repo` gained
  `runs_page` and `scheduled_page` for paged oversight.
- **Settings overrides.** One additive migration (`20261214000000_add_staff_settings.sql`): `mm_settings_overrides`
  (`key` primary key, JSON `value`, `updated_at`, `staff_chat_id`) and `mm_secrets` (`name`, `value`, `updated_at`).
  `runtime::overrides::effective(file, pool)` merges a fixed key set on top of `matchwise.toml`: `ai.provider`,
  `ai.model`, `ai.base_url`; `autonomy.level`, the nine `autonomy.*` budgets and `autonomy.daily_spend_cap_usd`;
  `telegram.open_registration` and `telegram.max_registrations_per_day`; and `intake.enabled`, `channels`,
  `concurrency`, `model_calls_per_day`, `max_attempts`, `bundle_window_secs` and `quiet_secs`. The merge runs at
  daemon boot (before `apply_config`), in `reload_config`, and on every bot save, so **a bot override wins over the
  file and survives a reload**. A save writes the row, rebuilds the effective config, validates it, applies it and
  updates the config cell; a failed validation rolls the row back and shows the errors.
- **New `[intake]` windows.** `bundle_window_secs` (default 120, 10–3600) drives the channel collector and the import;
  `quiet_secs` (default 20, 5–600) drives the forwarded-bundle `close_quiet`; `concurrency` is validated 1–8.
- **Intake reload.** `ReloadContext` carries the `IntakeRuntime` and an installed deps builder. After a reload or save
  that changes any `intake.*` value the worker is stopped and, when intake is enabled, started with the new config, so
  turning intake on starts it and turning it off stops it without a service restart.
- **AI key in the database.** `mm_secrets.ai_api_key` holds the key in the encrypted database. Async
  `ai::settings::resolve_key(pool)` checks the database first, then `MATCHWISE_AI_API_KEY`, then the OS keyring;
  clearing the database row falls back to the env var. `RuntimeConfig::validate` takes `stored_ai_key`, so a cloud
  provider with only a stored key is valid.
- **Key flow.** `set_api_key` deletes the incoming message with `delete_message` before any validation, checks the
  key shape, stores it, audits `ai_key_saved` as Operator with no detail and replies "Key saved." The key (or any
  part) is never echoed in a reply, audit row, staff state or log. A separate confirm button clears it (`ai_key_removed`),
  and test-connection errors pass through a redactor that replaces the key with `•••`.
- **Settings kept only in the database.** The blocklist (`telegram_blocked_chats`), the sharing fields
  (`set_intro_settings`), extraction presets and cloud consent are written directly, with no file value.
- **Doctor.** Lists the override key names (never values) and the AI key source (`database`/`environment`/`credential
  store`).
- **Staff screens.** New modules `staff/agent.rs`, `staff/settings.rs`, `staff/advanced.rs`, `staff/export.rs` and
  `staff/questionnaires.rs`; `Area::Agent` is built for both roles and `Area::Settings` for owners only. Callbacks use
  the `ag:`, `st:`, `cf:`, `ex:` and `qn:` prefixes (each within 64 bytes); long ids travel in `mm_staff_handles`.
  - **Agent (both roles).** Runs (8/page) with status, trigger and stop reason, and a detail of each trace's turn,
    tool, status and field key (never observation contents); pending proposals with full name, Approve and Reject
    through `agent::commands::decide_proposal` (a non-pending proposal gets a stale toast); scheduled steps with Veto
    through `ops::veto_from`; "Run agent" on the profile card through `run_now`; and an undo list that labels each value
    Intake (`system`) or Agent and adds "Undo all intake values", reporting how many were restored and how many were
    skipped because they changed later. **Owner extras:** pause/resume (`ops::pause_from`/`resume_from`), an L0–L4
    picker and a budgets editor (each budget is a numeric flow writing an `autonomy.*` override).
  - **Settings (owners only, refused at the area gate and the callback gate).** AI provider → model (list or typed) →
    optional base URL, then key/clear/test; cloud consent with the live "all N profiles and M queued posts will be
    sent to <provider>" counts, Confirm (`save_consent(include_sensitive=false)`) and Withdraw; extraction presets
    (list/create with a paged field checklist/delete); introduction sharing (accepted fields plus show-first-name);
    registration open/close and daily cap; the blocklist with Unblock and add-by-chat-id; and intake (enabled,
    channels, budget, concurrency, attempts, both windows, "Reset to file"), each value labelled file or bot.
  - **Advanced config (owners only).** Rule sets, scoring configs and instruments list (archived toggle), archive or
    restore, and download as `.json`; fields list and download as a plain `FieldDef` array. Downloads use
    `{kind, id?, name, description?, scoring_config_id?, definition}`. Upload picks a kind, takes a `.json` file (≤1 MB,
    UTF-8), parses and validates it with `validate_ruleset_for`/`validate_scoring_config`/`validate_instrument_for`/
    `validate_field_def` plus the same name-taken checks, then shows a summary ("new version N+1" or "new") and holds
    the payload for 30 minutes. Confirm calls the existing save service (an immutable new version; fields are upserted);
    built-in field keys are refused. An invalid or expired upload saves nothing and shows up to five issues.
  - **Export (both roles).** A warning that the file passes through Telegram's servers, with Confirm. Outcomes are sent
    as `.csv` and `.json`; exposure and ranking readiness as `.json`. Audited `staff_export` with detail
    `outcomes|exposure|readiness`, plus the existing `matchmaking_export` audit from `build_export`.
  - **Questionnaires (both roles, from the profile card).** Assign a non-archived instrument through the extracted
    assign service (the candidate notification still fires); the responses list shows status, progress and dates, and
    subscale scores are sent as a ten-minute ephemeral message audited `staff_view_responses` with no values.
- **Audit.** Every staff mutation calls `audit_as_staff`: settings, level, budget, key, consent and config changes as
  Operator; agent, export and questionnaire actions as Matchmaker. Detail is a fixed token or a key name, never a value.

**Verified (unit/integration):** the key message is deleted before any reply and no reply, audit row, staff state or
log holds the key; a test-connection error containing the key is redacted; a matchmaker is refused every `st:`, `cf:`
and owner `ag:` callback and nothing changes; a bot override survives `reload_config`, "Reset to file" restores the
file value, an invalid override is rolled back with its errors, and `effective` applies overrides at boot; changing
intake restarts the worker with the new config and toggling intake on/off starts/stops it; a rule-set download
round-trips through an upload as version N+1 with the earlier version unchanged, and bad JSON, a failed validation, a
built-in field key, an oversized file, non-UTF-8 and an expired handle all save nothing; a proposal is rejected through
`decide_proposal` and a stale one changes nothing; veto moves a scheduled step to `vetoed`; "Undo all intake values"
restores settled values and skips fields changed since; the outcomes CSV header equals `ExportDoc.columns` and the
files carry no names, phones or notes, with nothing sent before the warning is confirmed; assigning a questionnaire
notifies the candidate, a duplicate open instrument is refused, and the scores view is ephemeral with an audit that
holds only the response id; the consent text carries the live counts and withdrawing closes the AI gate; every new
callback token is at most 64 bytes; and an owner can open every settings, advanced and agent screen.

**Rollout:**

1. Deploy with `packaging/deploy.sh`.
2. On staging, set the key from the bot and confirm the message disappears, then run Test connection.
3. Change the intake concurrency and confirm `/intake` shows it without a restart.
4. Upload a modified rule set, export outcomes, and assign a questionnaire.

## Phase 6 — Candidate bot: registration fixes, menu, claiming and deletion

**Built:**

- **Registration gaps.** The unused `registration_photo_skipped_text` is gone; a `reg:*` tap after the draft is
  `complete` answers "Your registration is already complete." `registration::finish_stored` re-checks the full
  completion report itself and returns `false` for an incomplete draft, so neither the review button, the crash-repair
  sweep nor a direct call can activate one. While a registration row is active, a duplicate `/start` (text or command),
  a photo or contact from an unconsented chat, and the generic `lang:` callback all resume the wizard; the generic
  `consent:y/n` callback refuses with the stale toast, so link consent cannot drift from the registration state.
  `Admission::HourlyLimit` now shows `registration_busy_text` ("Many people are registering right now…") while
  `DailyLimit` keeps the daily pause text. When an `/edit` flow reaches the end of its queue for a draft whose
  registration is still `collecting`, it goes to the photo/review gate instead of the section menu, including when
  another command cleared the wizard state.
- **Claiming an imported profile.** Invites are built as `https://t.me/<bot>?start=<code>` from the
  `telegram_bot_username` meta; without a username the message shows the code and `/start <code>`. The profile card's
  link view adds "Create invite" only when the profile has no link, reusing the ten-minute ephemeral invite and the
  `staff_invite_created` audit. After `consent:y` (and the existing `invite::release`), a profile with any AI/rule
  provenance gets a review message that lists only those intake-filled fields (label: value through `render.rs`), with
  "All correct" (`claim:ok`) and "Edit" (`claim:edit`, the section menu); missing required fields are named. `claim:ok`
  writes only the `claim_reviewed` audit (actor Candidate, no values) and leaves provenance AI/rule and undoable.
- **Phone-match flag.** The intake worker's private duplicate check is now public
  `intake::repo::flag_phone_duplicate(pool, profile_id)`; `finish_stored` calls it after activation, raising one `phone`
  flag and an inbox event while the registration completes normally. A duplicate never blocks or merges anything, but
  the engine keeps refusing to pair two flagged profiles.
- **Candidate menu.** `/menu`, and `/start` for a linked, consented chat with no registration in progress, open one
  home message with an inline keyboard; submenus edit it in place using the callback's message id. `home:*` covers My
  profile (summary, Edit → `start_edit`, Photos), Questionnaires, My matches, "Message my matchmaker" (a prompt; the
  next free text already reaches the inbox), Language, Notifications (`set:n:*`) and Delete my data (`forget`, with
  copy saying staff will confirm). Photos are sent through `SendPhotos` with one Remove button per photo
  (`ph:del:<photo_id>`); removal checks ownership and deletes both the row and the file. `set_commands` adds `menu` and
  `questionnaires`. Questionnaire assignment now queues the notice with a `q:start:<response_id>` Start button.
- **Delete-my-data.** `mm::erase::erase_profile(pool, store, profile_id)` runs one transaction that deletes the profile
  and every row that refers to it — link, outbox, messages, photos, data requests, invite items, registrations,
  preferences, questionnaire responses, intake note and queue rows, duplicate flags on either side, staff inbox events,
  agent actions/work/messages/inbound/runs/steps, exposures, AI runs/suggestions/log, and matches with their events,
  notes, snapshots and undo rows — then removes the photo folder after commit. Because the app does not enable SQLite
  foreign keys, these are explicit deletes. A deletion request in the Inbox offers "Delete data" (`ib:drd:<id>`) then a
  confirm (`ib:drok:<id>`, `Area::Inbox`); resolving erases the profile and audits `staff_data_erased` (actor
  Matchmaker, request id only). `pr:delok` uses the same service. One additive migration adds
  `mm_candidate_farewells` (`id`, `chat_id`, `locale`, `attempts`, `created_at`); the linked chat's row is written
  before the link is deleted, the candidate outbox loop sends the fixed "your data has been deleted" text once and then
  removes the row, and a row is dropped after three failures. The farewell holds no profile data.

**Verified (unit/integration):** the completion reply has no `reg:*` buttons and a late tap gets the "already complete"
toast; `finish_stored` refuses an incomplete draft from both a direct call and the reminder sweep; `/start` during the
challenge and during consent resumes the right step, a photo and a generic `lang:` resume too, and a generic `consent:y`
during registration changes nothing; the hourly cap shows the busy text while the daily cap still shows the daily text;
an `/edit` with cleared wizard state still ends at the review gate and confirming activates the profile; the invite link
contains the bot username; consenting to an imported profile reviews only AI/rule fields and `claim:ok` writes the
audit with no values and leaves provenance unchanged; "Create invite" appears only without a link; a self-registration
with a duplicate phone raises one flag and still activates; every home button edits the menu in place, photo removal
checks ownership and deletes the file, and every callback token is at most 64 bytes; an assigned questionnaire push
carries `q:start:<id>` and tapping it asks the first question; resolving a deletion request removes the profile, photos,
folder, intake note, queue rows, flags and inbox events, queues one farewell that the worker sends once then deletes,
and `pr:delok` erases photos, queue rows and matches the same way.

**Rollout:**

1. Deploy with `packaging/deploy.sh`.
2. On staging, claim one forwarded profile through the invite link and confirm the review step.
3. Self-register with a duplicate phone and check the flag in `/intake`/Inbox.
4. Request deletion, resolve it from the staff bot, and confirm the farewell arrives.

## Phase 7: template intake and pair eligibility

Candidates can copy the Persian profile template from the welcome messages or use `/template`, answer the wizard directly, and send photos at any point. Template intake saves rule results first and reports the outcome of background extraction before the wizard asks for remaining required details. A stale or cancelled job keeps the answers already saved.

Matching requires one woman and one man with recognized gender values on their profiles. The app checks this at search, scoring, creation, forward transitions, interest replies, introduction and delivery. Terminal transitions remain available for existing records.
