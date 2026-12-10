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
- **Grouping.** `intake/segment.rs` is a pure function shared by all three sources. A captioned album is one unit; a
  text-bearing unit starts a bundle unless the open bundle has photos but no text yet (photos-before-text); a
  photo-only unit joins inside the window while there are fewer than ten photos. Text is capped at 64 KB and photos
  at ten, and the extras are reported. Channel/export bundles close on a 120 s post-date window, live forwards on
  20 s of quiet. A bundle with no text becomes `orphan`.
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
back-to-back profiles, orphan, >10 photos, the 64 KB cap, export albums by timestamp); the export parser (string and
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
