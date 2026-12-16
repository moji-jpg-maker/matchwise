#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

data=/var/lib/matchwise
config=/etc/matchwise/matchwise.toml
env_file=/etc/matchwise/matchwise.env
binary=/usr/local/bin/matchwise
health=http://127.0.0.1:8787/healthz
helper=${1:?usage: sudo bash packaging/reset-data.sh /absolute/path/to/reset-consent}
[[ $EUID == 0 && $helper == /* && -x $helper ]] || { echo "Run as root with an absolute path to the compiled helper." >&2; exit 1; }
install -d -m 0700 /var/backups/matchwise
stage=$(mktemp -d /var/backups/matchwise/reset-XXXXXXXX)

rollback() {
    status=$?
    if ((status != 0)); then
        systemctl stop matchwise || true
        if [[ -d $stage/old ]]; then
            if [[ -d $data ]]; then mv -- "$data" "$stage/failed"; fi
            mv -- "$stage/old" "$data"
        fi
        systemctl start matchwise || true
        echo "Reset failed; restored the previous service data." >&2
    fi
}
trap rollback EXIT

systemctl stop matchwise
backup="$stage.tar"
tar -C "$(dirname "$data")" -cf "$backup" "$(basename "$data")"
echo "Backup: $backup"
systemd-run --quiet --wait --pipe --collect -p "EnvironmentFile=$env_file" \
    "$helper" "$data/matchwise.sqlite" "$data/db.key" read >"$stage/consent"
mv -- "$data" "$stage/old"
install -d -m 0750 -o matchwise -g matchwise "$data"
if [[ -f $stage/old/db.key ]]; then
    install -m 0600 -o matchwise -g matchwise "$stage/old/db.key" "$data/db.key"
fi
systemd-run --quiet --wait --pipe --collect -p "EnvironmentFile=$env_file" \
    --uid=matchwise --gid=matchwise "$binary" provision --config "$config"
if [[ -s $stage/consent ]]; then
    systemd-run --quiet --wait --pipe --collect -p "EnvironmentFile=$env_file" \
        --uid=matchwise --gid=matchwise "$helper" "$data/matchwise.sqlite" "$data/db.key" write <"$stage/consent"
fi
systemd-run --quiet --wait --pipe --collect -p "EnvironmentFile=$env_file" \
    --uid=matchwise --gid=matchwise "$helper" "$data/matchwise.sqlite" "$data/db.key" verify
echo "Verified 0 profiles in the fresh database."

systemctl start matchwise
for attempt in {1..60}; do
    if result=$(curl -fsS -m 2 "$health" 2>/dev/null); then
        echo "Fresh service healthy: $result"
        rm -rf -- "$stage"
        exit 0
    fi
    sleep 1
done
exit 1
