#!/usr/bin/env bash
set -euo pipefail

BIN="${1:?usage: deploy.sh PATH_TO_MATCHWISE_BINARY}"
UNIT="${MATCHWISE_UNIT:-matchwise}"
DEST="${MATCHWISE_DEST:-/usr/local/bin/matchwise}"
DATA="${MATCHWISE_DATA:-/var/lib/matchwise}"
CONF="${MATCHWISE_CONF:-/etc/matchwise/matchwise.toml}"
BACKUPS="${MATCHWISE_BACKUPS:-/var/backups/matchwise}"
HEALTH_URL="${MATCHWISE_HEALTH_URL:-http://127.0.0.1:8787/healthz}"
WAIT="${MATCHWISE_HEALTH_WAIT:-60}"

[ "$(id -u)" -eq 0 ] || { echo "run as root (sudo)"; exit 1; }
[ -x "$BIN" ] || { echo "not an executable: $BIN"; exit 1; }
if ldd "$BIN" 2>&1 | grep -q "not found"; then echo "binary has unresolved libraries on this host"; exit 1; fi

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$BACKUPS"
chmod 700 "$BACKUPS"

echo "stopping $UNIT"
systemctl stop "$UNIT"

echo "backing up $DATA to $BACKUPS/data-$stamp.tar"
tar -C "$(dirname "$DATA")" -cf "$BACKUPS/data-$stamp.tar" "$(basename "$DATA")"
chmod 600 "$BACKUPS/data-$stamp.tar"

if [ -f "$DEST" ]; then
  cp -p "$DEST" "$BACKUPS/matchwise-$stamp.bin"
fi
install -m 0755 -o root -g root "$BIN" "$DEST.new"
mv -f "$DEST.new" "$DEST"

echo "starting $UNIT"
systemctl start "$UNIT"

ok=0
for _ in $(seq 1 "$WAIT"); do
  if curl -fsS -m 2 "$HEALTH_URL" >/dev/null 2>&1; then ok=1; break; fi
  sleep 1
done

if [ "$ok" -eq 1 ]; then
  echo "healthy: $(curl -fsS -m 2 "$HEALTH_URL")"
  echo "backup: $BACKUPS/data-$stamp.tar  previous binary: $BACKUPS/matchwise-$stamp.bin"
  exit 0
fi

echo "unhealthy after ${WAIT}s; rolling back"
journalctl -u "$UNIT" -n 20 --no-pager || true
systemctl stop "$UNIT" || true
if [ -f "$BACKUPS/matchwise-$stamp.bin" ]; then
  install -m 0755 -o root -g root "$BACKUPS/matchwise-$stamp.bin" "$DEST"
fi
rm -rf "$DATA.failed-$stamp"
mv "$DATA" "$DATA.failed-$stamp"
tar -C "$(dirname "$DATA")" -xf "$BACKUPS/data-$stamp.tar"
chown -R matchwise:matchwise "$DATA"
systemctl start "$UNIT"
echo "rolled back to the previous binary and data; failed data kept at $DATA.failed-$stamp"
exit 1
