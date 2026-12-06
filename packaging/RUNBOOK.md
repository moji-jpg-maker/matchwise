# Matchwise headless runbook (Phase 1)

1. Install the binary to `/usr/local/bin/matchwise`; create user `matchwise`; `mkdir /var/lib/matchwise /etc/matchwise`, chown the data dir.
2. Copy `matchwise.toml` to `/etc/matchwise/`, set `[ai]` and `[telegram].admin_chat_id`.
3. Copy `matchwise.env.sample` to `/etc/matchwise/matchwise.env` (mode 0600) and fill in the API key and bot token. Never put secrets in the TOML.
4. `sudo -u matchwise env $(cat /etc/matchwise/matchwise.env) matchwise provision --config /etc/matchwise/matchwise.toml --accept-cloud-processing`
   Creates the encrypted DB, `data_dir/db.key` (0600; back it up with the DB — without it the data is unrecoverable), the admin token, and the L4 policy. Safe to repeat.
5. `matchwise doctor --deep --config ...`, then `systemctl enable --now matchwise`.
6. `curl http://127.0.0.1:8787/healthz` → `ok` (200) or `unhealthy: <reasons>` (503).

Flags: `daemon --once` does one tick and exits 0; `daemon --dry-run` validates and opens the DB only. Exit 75: another instance holds the lock. Exit 78: configuration refused (systemd will not restart it). Stop with `systemctl stop` (SIGTERM; Telegram, then agent, then DB close).

## Telegram control plane

The daemon supervises the bot: a crashed or failed worker restarts with backoff (1s to 60s). A 409 (another poller) pauses polling for 30s; an invalid token (401) is fatal and `/healthz` reports `telegram_fatal`. `/metrics` exposes `matchwise_telegram_up`, `matchwise_telegram_state{state=...}` and the counters. Only the chat in `admin_chat_id` may use `/status /pause /resume /spend /digest /veto <run_id>`; message the bot with `/start` from that account first so it can deliver alerts. Each alert fires at most once per hour.
