#!/usr/bin/env bash
# End-to-end smoke test on one machine: signaling server + host + viewer over loopback/LAN.
#
#   scripts/e2e.sh [debug|release] [extra viewer args...]
#
# Uses a throwaway config in $TEMP, so the real host identity is never touched. The viewer runs
# view-only unless LAMPODESK_E2E_INPUT=1, shows the shared screen for a few hundred frames, saves a
# snapshot of what it displayed, and exits. Logs and the snapshot land in $TEMP/lampodesk-e2e.
# LAMPODESK_LOG, if set, is passed through to all three programs.
set -u
cd "$(dirname "$0")/.."

PROFILE="${1:-debug}"
shift || true
BIN="target/$PROFILE"
E="${TEMP:-/tmp}/lampodesk-e2e"
PORT="${LAMPODESK_E2E_PORT:-18443}"
FRAMES="${LAMPODESK_E2E_FRAMES:-400}"

rm -rf "$E"; mkdir -p "$E"
cat > "$E/config.toml" <<EOF
signal_url = "ws://127.0.0.1:$PORT"

[host]
download_dir = "$(cygpath -m "$E")/downloads"
EOF

"$BIN/lampodesk-signal" --listen "127.0.0.1:$PORT" --local-test > "$E/signal.log" 2>&1 &
SIGNAL=$!
"$BIN/lampodesk-host" --config "$E/config.toml" run > "$E/host.log" 2>&1 &
HOST=$!
stop() {
    # MSYS `kill` does not always reach native Windows processes; go by Windows PID.
    for pid in $HOST $SIGNAL; do
        if [ -r "/proc/$pid/winpid" ]; then
            taskkill //F //PID "$(cat "/proc/$pid/winpid")" > /dev/null 2>&1
        fi
        kill "$pid" 2>/dev/null
    done
}
trap stop EXIT

for _ in $(seq 1 30); do
    grep -q "online as" "$E/host.log" && break
    ping -n 2 127.0.0.1 > /dev/null 2>&1 || sleep 1
done
if ! grep -q "online as" "$E/host.log"; then
    echo "host did not come online"; cat "$E/host.log"; exit 1
fi
ID=$(grep "^ID:" "$E/host.log" | awk '{print $2}')
# Sharing does not print the password; ask for it explicitly.
PW=$("$BIN/lampodesk-host" --config "$E/config.toml" info 2>/dev/null | grep "^Password:" | awk '{print $2}')

MODE="--view-only"
[ "${LAMPODESK_E2E_INPUT:-0}" = "1" ] && MODE=""
LAMPODESK_PASSWORD="${LAMPODESK_E2E_PASSWORD:-$PW}" timeout 90 \
    "$BIN/lampodesk-viewer" --config "$E/config.toml" --snapshot "$E/shot.png:60" --exit-after "$FRAMES" \
    connect "$ID" $MODE "$@" > "$E/viewer.log" 2>&1
STATUS=$?

echo "viewer exit status: $STATUS"
echo "=== viewer"; tail -30 "$E/viewer.log"
echo "=== host";   tail -30 "$E/host.log"
exit $STATUS
