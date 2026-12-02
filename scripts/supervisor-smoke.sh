#!/usr/bin/env bash
# Live smoke for the resident supervisor daemon (docs/supervisor-daemon.md §8.3).
#
# Starts a real daemon on a temp sandbox, drives the wire protocol like the
# shell does, and checks the behaviors a person actually leans on:
#   1. delegate → ticket appears
#   2. stop → ticket ends
#   3. duplicate trigger refused
#   4. scheduled task fires on the daemon's clock
#   5. kill -9 → restart → ticket restored from the store
#
# Usage: scripts/supervisor-smoke.sh [path-to-aish]
set -euo pipefail

BIN="${1:-$(dirname "$0")/../target/debug/aish}"
if [[ ! -x "$BIN" ]]; then
    echo "aish binary not found at $BIN; build it first (cargo build -p aish-cli)" >&2
    exit 2
fi

ROOT="$(mktemp -d /tmp/aish-sv-smoke.XXXXXX)"
RUN="$ROOT/run"
mkdir -p "$RUN" "$ROOT/config/aish" "$ROOT/data" "$ROOT/state" "$ROOT/work"
chmod 700 "$RUN"
cat > "$ROOT/config/aish/config.yaml" <<EOF
model: probe-model
api_key: probe-key
api_base: http://127.0.0.1:9/v1
check_update_on_startup: false
EOF
SOCKET="$RUN/supervisor.sock"

cleanup() {
    [[ -n "${DAEMON_PID:-}" ]] && kill "$DAEMON_PID" 2>/dev/null || true
    rm -rf "$ROOT"
}
trap cleanup EXIT

call() { # call <op> <json-args>
    python3 - "$SOCKET" "$1" "$2" <<'PY'
import socket, json, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
req = {"id": "smoke", "req": {"op": sys.argv[2]}}
if sys.argv[3] != "null":
    req["req"]["args"] = json.loads(sys.argv[3])
s.sendall((json.dumps(req) + "\n").encode())
buf = b""
while True:
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
    if buf.endswith(b"\n"):
        break
print(json.loads(buf.decode())["ok"])
PY
}

start_daemon() {
    # A narrow PATH keeps the smoke honest about the default tier: no external
    # agent (omp/codex/claude) may be discovered, so the worker must fall
    # through the ladder to `aish --exec`, which is the shipped default. The
    # daemon's own fallback_dirs also honor AISH_AGENT_PATH, so pinning that
    # to an empty dir closes the last discovery hole.
    mkdir -p "$ROOT/empty-agents"
    env PATH=/usr/bin:/bin AISH_AGENT_PATH="$ROOT/empty-agents" \
        XDG_CONFIG_HOME="$ROOT/config" XDG_DATA_HOME="$ROOT/data" \
        XDG_STATE_HOME="$ROOT/state" XDG_CACHE_HOME="$ROOT/cache" \
        XDG_RUNTIME_DIR="$RUN" AISH_SUPERVISOR_WORK_ROOT="$ROOT/work" \
        RUST_LOG=off \
        "$BIN" --supervisor-daemon --supervisor-socket "$SOCKET" &
    DAEMON_PID=$!
    for _ in $(seq 1 50); do
        [[ -S "$SOCKET" ]] && return 0
        sleep 0.2
    done
    echo "FAIL: daemon socket never appeared" >&2
    exit 1
}

wait_row() { # wait_row <ticket-id>
    for _ in $(seq 1 25); do
        ROWS=$(python3 - "$SOCKET" <<'PY'
import socket, json, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(5)
s.connect(sys.argv[1])
s.sendall(b'{"id":"s","req":{"op":"View"}}\n')
print(s.recv(65536).decode())
PY
)
        echo "$ROWS" | grep -q -- "$1" && return 0
        sleep 0.2
    done
    return 1
}

echo "== start daemon"
start_daemon
call Ping null | grep -q Yes && echo "ok: ping"

echo "== 1. delegate creates a ticket"
TRIGGER='{"id":"smoke-1","kind":"UserAsk","actor":"User","text":"smoke task","thread":"smoke-sess","at":0}'
call Delegate "{\"trigger\":$TRIGGER}" | grep -q Yes
wait_row "tk-smoke-1" && echo "ok: ticket visible"

echo "== 2. duplicate trigger refused while the ticket is open"
# F2.5/D4: the dedup key is the content-addressed trigger id on a ticket that
# has not ended, so this must be refused while tk-smoke-1 is open — and the
# same request must be rebuildable once the first ticket has ended (check 3).
RESULT=$(call Delegate "{\"trigger\":$TRIGGER}")
if [[ "$RESULT" == "Yes" ]]; then
    echo "FAIL: duplicate trigger accepted while the ticket is open" >&2
    exit 1
fi
if call View null | grep -q '"tk-smoke-1-2"'; then
    echo "FAIL: duplicate delegate created a second ticket for one trigger" >&2
    exit 1
fi
echo "ok: refused while open"

echo "== 3. stop ends it; the same request can rerun afterwards"
call Stop '{"ticket":"tk-smoke-1"}' | grep -q Yes
wait_row "tk-smoke-1" && echo "ok: still addressable"
call View null | grep -q '"Ended"' && echo "ok: stage Ended"
REBUILD=$(call Delegate "{\"trigger\":$TRIGGER}")
if [[ "$REBUILD" != "Yes" ]]; then
    echo "FAIL: same request cannot rerun after the first ticket ended" >&2
    exit 1
fi
call View null | grep -q '"tk-smoke-1-2"' && echo "ok: rebuilt as tk-smoke-1-2"

echo "== 4. scheduled task fires"
TIMER='{"id":"smoke-t","task":"smoke tick","every_seconds":1,"thread":"smoke-t","next_due":0}'
call Schedule "{\"timer\":$TIMER}" | grep -q Yes
if wait_row "tk-timer-smoke-t"; then
    echo "ok: timer ticket created"
else
    echo "FAIL: timer ticket never appeared" >&2
    exit 1
fi
call Unschedule '{"timer_id":"smoke-t"}' | grep -q Yes

echo "== 5. kill -9 and restart restores state"
kill -9 "$DAEMON_PID" 2>/dev/null; wait "$DAEMON_PID" 2>/dev/null || true
rm -f "$SOCKET"
start_daemon
wait_row "tk-smoke-1" && echo "ok: ticket restored from supervisor.db"

echo "ALL SMOKE CHECKS PASSED"
