#!/usr/bin/env bash
# End-to-end smoke test: real daemon, real socket, real HTTP server, real CLI and
# the browser native host. Everything lives under ./.smoke and is removed at the
# start of every run.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

PORT="${PORT:-8731}"
SIZE_MIB="${SIZE_MIB:-24}"
RATE="${RATE:-0}"
WORK="$root/.smoke"
BIN="$root/target/debug"

export TIDE_SOCKET="$WORK/tide.sock"
export TIDE_DATA_DIR="$WORK/data"
export TIDE_CONFIG_DIR="$WORK/config"

rm -rf "$WORK"
mkdir -p "$WORK/data" "$WORK/config" "$WORK/out" "$WORK/home"

server_pid=""
cleanup() {
  set +e
  [ -n "$server_pid" ] && kill "$server_pid" 2>/dev/null
  "$BIN/tide" daemon stop >/dev/null 2>&1
  pkill -f "$BIN/tided" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

echo "== build =="
cargo build -q -p tided -p tide-cli -p tide-host

echo "== http server (port $PORT, ${SIZE_MIB} MiB, rate ${RATE} MiB/s per connection) =="
python3 scripts/range_server.py --port "$PORT" --size "$SIZE_MIB" --rate-mbps "$RATE" \
  >"$WORK/server.log" 2>&1 &
server_pid=$!
sleep 0.7

echo "== daemon =="
"$BIN/tided" --log info >"$WORK/daemon.log" 2>&1 &
for _ in $(seq 1 50); do
  if "$BIN/tide" ping >/dev/null 2>&1; then break; fi
  sleep 0.1
done
"$BIN/tide" ping

echo "== add 8-connection job =="
job=$("$BIN/tide" add "http://127.0.0.1:$PORT/file.bin" -d "$WORK/out" -c 8 --json)
id=$(printf '%s' "$job" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')

for _ in $(seq 1 300); do
  status=$("$BIN/tide" ls --json | python3 -c "
import json,sys
jobs=[j for j in json.load(sys.stdin) if j['id']=='$id']
print(jobs[0]['status'] if jobs else 'missing')
")
  case "$status" in
    completed) break ;;
    failed) echo "job failed"; "$BIN/tide" ls; exit 1 ;;
    missing) echo "job disappeared"; exit 1 ;;
  esac
  sleep 0.2
done
[ "$status" = "completed" ] || { echo "timed out, last status: $status"; "$BIN/tide" ls; exit 1; }
"$BIN/tide" ls

echo "== verify content =="
python3 - "$WORK/out/*" "$SIZE_MIB" <<'PY'
import sys, glob
path = glob.glob(sys.argv[1])[0]
size = int(sys.argv[2]) * 1024 * 1024
expected = (bytes(range(256)) * 16) * (size // 4096)
with open(path, "rb") as fh:
    got = fh.read()
assert got == expected, f"content mismatch ({len(got)} bytes vs {len(expected)})"
print(f"content OK: {path} ({len(got)} bytes)")
PY

echo "== settings round-trip =="
"$BIN/tide" settings --set max_connections=16 --set speed_limit_bps=1048576 >/dev/null
"$BIN/tide" settings | grep -E 'max_connections|speed_limit_bps'
"$BIN/tide" settings --set speed_limit_bps=0 >/dev/null

echo "== native messaging host =="
python3 - "$BIN/tide-host" <<'PY'
import json, struct, subprocess, sys
host = sys.argv[1]
proc = subprocess.Popen([host], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE)
def send(obj):
    body = json.dumps(obj).encode()
    proc.stdin.write(struct.pack("<I", len(body)) + body)
    proc.stdin.flush()
def recv():
    header = proc.stdout.read(4)
    assert len(header) == 4, "host closed the port"
    (length,) = struct.unpack("<I", header)
    return json.loads(proc.stdout.read(length))

send({"type": "ping"})
pong = recv()
assert pong["type"] == "pong" and pong["daemon"], pong
print("ping ->", pong["version"], "protocol", pong["protocol"])

send({"type": "add", "url": "http://127.0.0.1:1/nothing", "start": False})
added = recv()
assert added["type"] == "added", added
print("add  ->", added["job"]["id"], added["job"]["status"])

send({"type": "list"})
jobs = recv()
ids = {j["id"] for j in jobs["jobs"]}
assert jobs["type"] == "jobs" and added["job"]["id"] in ids, jobs
print("list ->", len(jobs["jobs"]), "job(s), including", added["job"]["id"])

proc.stdin.close()
proc.wait(timeout=5)
PY

echo "== native host manifest install (isolated HOME) =="
HOME="$WORK/home" "$BIN/tide-host" install --browser firefox --extension-id tide@example.invalid
test -f "$WORK/home/.mozilla/native-messaging-hosts/com.tide.dm.json"
python3 -m json.tool "$WORK/home/.mozilla/native-messaging-hosts/com.tide.dm.json" >/dev/null
echo "manifest OK"

echo "== native host uninstall (idempotent) =="
HOME="$WORK/home" "$BIN/tide-host" uninstall --browser firefox | head -1
HOME="$WORK/home" "$BIN/tide-host" uninstall --browser firefox | head -1
test ! -f "$WORK/home/.mozilla/native-messaging-hosts/com.tide.dm.json"
echo "uninstall OK"

echo "== daemon stop =="
"$BIN/tide" daemon stop
sleep 0.3
if "$BIN/tide" daemon status >/dev/null 2>&1; then
  echo "daemon still running"; exit 1
fi
echo "SMOKE TEST PASSED"
