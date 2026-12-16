# Matchwise headless runbook (Phase 1)

1. Install the binary to `/usr/local/bin/matchwise`; create user `matchwise`; `mkdir /var/lib/matchwise /etc/matchwise`, chown the data dir.
2. Copy `matchwise.toml` to `/etc/matchwise/`, set `[ai]` and `[telegram].admin_chat_id`.
3. Copy `matchwise.env.sample` to `/etc/matchwise/matchwise.env` (mode 0600) and fill in the API key and bot token. Never put secrets in the TOML.
4. `sudo -u matchwise env $(cat /etc/matchwise/matchwise.env) matchwise provision --config /etc/matchwise/matchwise.toml --accept-cloud-processing`
   Creates the encrypted DB, `data_dir/db.key` (0600; back it up with the DB — without it the data is unrecoverable), the admin token, and the L4 policy. Safe to repeat.
5. `matchwise doctor --deep --config ...`, then `systemctl enable --now matchwise`.
6. `curl http://127.0.0.1:8787/healthz` → `ok` (200) or `unhealthy: <reasons>` (503).

Flags: `daemon --once` does one tick and exits 0; `daemon --dry-run` validates and opens the DB only. Exit 75: another instance holds the lock. Exit 78: configuration refused (systemd will not restart it). Stop with `systemctl stop` (SIGTERM; Telegram, then agent, then DB close).

## Admin API and `matchwise ctl`

`/healthz` and `/metrics` need no token (loopback only, no PII). `/v1/*` needs `Authorization: Bearer <token>`; the
token is read from `[server].admin_token_file` at boot. A missing or empty token file makes `/v1/*` answer 503
`admin_api_disabled`; a wrong or missing token is 401.

```
matchwise ctl [--config PATH] [--json] status
matchwise ctl [--config PATH] pause --reason maintenance   # reason: ^[a-z0-9_]{1,40}$
matchwise ctl resume
matchwise ctl reload          # re-read file + env; 422 lists validation errors
matchwise ctl spend
matchwise ctl runs --limit 50
matchwise ctl veto RUN_ID
```

Exit codes: 0 ok, 1 connection or HTTP error, 2 usage error, 3 unauthorized. `reload` reports the fields that need a
restart: `data_dir`, `admin_addr`, `admin_token_file`, `admin_chat_id`, `api_base`, `staff_token`, `staff_api_base`
and the token itself.

## Spend

Spend is estimated from `mm_model_usage`: `ceil(chars / 4)` tokens per call, priced by
`[ai].input_usd_per_million` and `[ai].output_usd_per_million` (USD per million tokens). `[autonomy].daily_spend_cap_usd`
is the rolling 24h cap; 0 turns the spend auto-pause off while `matchwise_spend_usd_estimate` is still reported. All
three values are written to `mm_meta` on boot and reload, so the chat, the API and the monitor agree.

## Alerts and automatic pauses

Alerts go to `admin_chat_id`, deduplicated per key to one an hour. Alert text carries counts and fixed words only.
When the staff bot is on (see below) they go to every owner through it instead, and `[staff].alerts` decides whether
any are sent at all.

- `invalid_token`, `blocked_bot`, `telegram_rate_limited`, `polling_conflict`: Telegram-side checks; they alert but
  never pause the agent.
- `gate_closed`, `paused`: the AI gate is closed, or the agent was paused.
- `circuit_open`: the last five model calls all failed and the newest is under five minutes old. Calls are refused
  until five minutes pass (one probe is allowed); a successful probe closes it.
- `auto_pause:<reason>`: the monitor paused the agent. Reasons: `usage_failures`, `run_failures`,
  `rate_limit_burst`, `duplicate_outbound`, `spend_cap`. It resumes automatically after 30 minutes if the same signal
  has cleared; otherwise it extends by another 30 minutes. `auto_resumed` confirms the resume.
- `auto_pause_sticky`: the same reason paused the agent three times in six hours. The pause is now operator-only;
  run `matchwise ctl resume` (or `/ops resume`) to clear it.
- `registration_surge`: self-registration is suspended for 30 minutes (invitations and existing chats keep working).
- `digest:<date>`: the 09:00 UTC daily digest.

An operator `pause`/`resume` clears any automatic pause, so an operator pause stays until an operator resumes it.

## Telegram control plane

The daemon supervises the bot: a crashed or failed worker restarts with backoff (1s to 60s). A 409 (another poller) pauses polling for 30s; an invalid token (401) is fatal and `/healthz` reports `telegram_fatal`. `/metrics` exposes `matchwise_telegram_up`, `matchwise_telegram_state{state=...}` and the counters. Only the chat in `admin_chat_id` may use `/status /pause /resume /spend /digest /veto <run_id>`; message the bot with `/start` from that account first so it can deliver alerts. Each alert fires at most once per hour.

## Staff bot

Set `[staff]` in `matchwise.toml` and put the token in `MATCHWISE_STAFF_TOKEN` (or `[staff].token_file`). The staff
bot is a second bot, separate from the candidate bot; the daemon runs both when a staff token resolves and keeps the
single-bot behaviour when it does not.

```toml
[staff]
token_env = "MATCHWISE_STAFF_TOKEN"
alerts = true

[[staff.members]]
chat_id = 123456789
role = "owner"        # owner or matchmaker
name = "Boss"
```

- Roles: `owner` may use `/ops`; `matchmaker` gets the shared areas only. A private chat that is not on the list gets
  one fixed refusal, at most once an hour; group chats and unknown callbacks are ignored.
- The home menu is Persian by default; `/language` switches to English and the choice is remembered per chat.
- `/ops` shows status, pause, resume, spend, digest, `veto <run_id>` (also `veto 12`), reload and a doctor summary.
  Ops actions are audited as `operator` with the owner's chat id.
- Each owner must `/start` the staff bot once: alerts and the 09:00 digest go to every owner through it.
- At least one owner is required while the staff bot is on. With no owner and `admin_chat_id` set, the admin chat
  stands in as an owner named `admin` (a deprecation warning is reported).
- `matchwise doctor --deep` checks the staff token (`getMe`, and that it differs from the candidate bot's) and sends
  a test message to each owner through the staff bot.
# Reset the live data

On a standard systemd install, this stops Matchwise, makes a private backup under
`/var/backups/matchwise`, and provisions an empty database and photo directory.
It preserves the encryption key and existing cloud consent. If provisioning or
the health check fails, it restores the previous data.

From the checkout, build the helper against the SQLCipher archive from a Matchwise
release build. Run these commands on the server or copy the helper and reset script
there first:

```sh
sqlcipher=$(find target/release/build/libsqlite3-sys -name libsqlcipher.a -print -quit)
cc -Wall -Wextra packaging/reset-consent.c "$sqlcipher" -lcrypto -ldl -lpthread -lm -o target/release/reset-consent
sudo bash packaging/reset-data.sh "$PWD/target/release/reset-consent"
```
