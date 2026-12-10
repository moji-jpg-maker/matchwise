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
