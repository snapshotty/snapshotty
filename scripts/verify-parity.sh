#!/usr/bin/env bash
# End-to-end live desktop & CLI/IPC/MCP/measure parity verification for Snapshotty.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

CLI_BIN="${SNAPSHOTTY_CLI_BIN:-$(command -v snapshotty || echo "$ROOT_DIR/target/release/snapshotty")}"
APP_BIN="${SNAPSHOTTY_APP_BIN:-$(command -v snapshotty-app || echo "$ROOT_DIR/target/release/snapshotty-app")}"

echo "==> [1/8] Brand cleanliness audit"
bash "$ROOT_DIR/scripts/check-brand-cleanliness.sh"

echo "==> [2/8] Checking CLI binary version ($CLI_BIN)"
"$CLI_BIN" --version

TMP_DIR="$(mktemp -d)"
APP_PID=""
cleanup() {
  if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
    kill -TERM "$APP_PID" 2>/dev/null || true
    for _ in $(seq 1 20); do
      kill -0 "$APP_PID" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$APP_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

ORIG_RUNTIME="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export XDG_CONFIG_HOME="$TMP_DIR/config"
export XDG_DATA_HOME="$TMP_DIR/data"
export XDG_CACHE_HOME="$TMP_DIR/cache"
export XDG_STATE_HOME="$TMP_DIR/state"
export XDG_RUNTIME_DIR="$TMP_DIR/runtime"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME/snapshotty" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

if [[ -n "${WAYLAND_DISPLAY:-}" && -S "$ORIG_RUNTIME/$WAYLAND_DISPLAY" ]]; then
  ln -sf "$ORIG_RUNTIME/$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
  [[ -e "$ORIG_RUNTIME/$WAYLAND_DISPLAY.lock" ]] && ln -sf "$ORIG_RUNTIME/$WAYLAND_DISPLAY.lock" "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.lock"
fi
[[ -S "$ORIG_RUNTIME/bus" ]] && ln -sf "$ORIG_RUNTIME/bus" "$XDG_RUNTIME_DIR/bus"
ln -sfn "$ROOT_DIR/assets/sounds" "$XDG_DATA_HOME/snapshotty/Sounds"
ln -sfn "$ROOT_DIR/assets/wallpapers" "$XDG_DATA_HOME/snapshotty/Wallpapers"
ln -sfn "$ROOT_DIR/assets/branding" "$XDG_DATA_HOME/snapshotty/branding"

python3 - <<'PY' "$XDG_DATA_HOME/snapshotty/preferences.json" "$$"
import json, os, re, sys

pref_path, start_pid = sys.argv[1], int(sys.argv[2])
callers = []
seen = set()
pid = start_pid
for _ in range(32):
    if pid <= 0:
        break
    stat_path = f"/proc/{pid}/stat"
    if not os.path.exists(stat_path):
        break
    stat = open(stat_path).read()
    m = re.match(r"^\d+ \((.+)\) \S+ (-?\d+)", stat)
    if not m:
        break
    comm, ppid = m.group(1), int(m.group(2))
    exe = ""
    try:
        exe = os.path.realpath(f"/proc/{pid}/exe")
    except OSError:
        pass
    if exe and exe not in seen:
        seen.add(exe)
        callers.append({
            "key": f"exe:{exe}",
            "displayName": comm,
            "appId": None,
            "path": exe,
            "decision": "allow",
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUsedAt": "2026-01-01T00:00:00Z",
        })
    if comm and f"comm:{comm}" not in seen:
        seen.add(f"comm:{comm}")
        callers.append({
            "key": f"comm:{comm}",
            "displayName": comm,
            "appId": None,
            "path": exe,
            "decision": "allow",
            "createdAt": "2026-01-01T00:00:00Z",
            "lastUsedAt": "2026-01-01T00:00:00Z",
        })
    if pid == 1 or ppid == pid:
        break
    pid = ppid

prefs = {
    "general": {
        "onboarding_completed": True,
        "cli_enabled": True,
    },
    "cli_approved_callers": callers,
}
with open(pref_path, "w") as f:
    json.dump(prefs, f, indent=2)
PY

LOG_FILE="$TMP_DIR/snapshotty-app.log"
echo "==> [3/8] Launching $APP_BIN --daemon (WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-unset})"
"$APP_BIN" --daemon >"$LOG_FILE" 2>&1 &
APP_PID=$!

READY=0
for _ in $(seq 1 50); do
  if "$CLI_BIN" --no-launch --json version >"$TMP_DIR/version.json" 2>/dev/null; then
    READY=1
    break
  fi
  sleep 0.2
done
if [[ "$READY" -ne 1 ]]; then
  echo "ERROR: snapshotty-app IPC socket did not become ready within 10s" >&2
  cat "$LOG_FILE" >&2 || true
  exit 1
fi
python3 - <<'PY' "$TMP_DIR/version.json"
import json, sys
data = json.load(open(sys.argv[1]))
assert data.get("cliVersion") and data.get("appVersion") and data.get("appBuild"), f"missing version fields: {data}"
print("version JSON OK:", data)
PY

echo "==> [4/8] Verifying daemon IPC queries (status, doctor, displays, windows, apps, automation)"
"$CLI_BIN" --no-launch --json status >"$TMP_DIR/status.json"
"$CLI_BIN" --no-launch --json doctor >"$TMP_DIR/doctor.json"
"$CLI_BIN" --no-launch --json list displays >"$TMP_DIR/displays.json"
"$CLI_BIN" --no-launch --json list windows --all >"$TMP_DIR/windows.json"
"$CLI_BIN" --no-launch --json list apps >"$TMP_DIR/apps.json"
"$CLI_BIN" --no-launch --json automation list >"$TMP_DIR/automations.json"

python3 - <<'PY' "$TMP_DIR"
import json, os, sys
tmp = sys.argv[1]
status = json.load(open(os.path.join(tmp, "status.json")))
doctor = json.load(open(os.path.join(tmp, "doctor.json")))
displays = json.load(open(os.path.join(tmp, "displays.json")))
windows = json.load(open(os.path.join(tmp, "windows.json")))
apps = json.load(open(os.path.join(tmp, "apps.json")))
autos = json.load(open(os.path.join(tmp, "automations.json")))
assert isinstance(displays.get("displays"), list) and len(displays["displays"]) >= 1, displays
assert isinstance(windows.get("windows"), list), windows
assert isinstance(apps.get("apps"), list), apps
assert isinstance(autos.get("automations"), list), autos
by_name = {c["name"]: c for c in doctor.get("checks", [])}
for required in ("cli", "connection", "command line access", "onboarding"):
    assert by_name.get(required, {}).get("ok") is True, f"doctor check failed for {required}: {doctor}"
print(f"IPC queries OK: {len(displays['displays'])} display(s), {len(windows['windows'])} window(s), {len(apps['apps'])} app(s)")
PY

echo "==> [5/8] Verifying PNG 144 DPI screen/image edge measurement"
TEST_PNG="$TMP_DIR/measure-2x.png"
python3 - <<'PY' "$TEST_PNG"
import struct, zlib, sys
w, h = 400, 200
raw = bytearray()
for y in range(h):
    raw.append(0)
    for x in range(w):
        if x < 200:
            raw.extend((30, 41, 59, 255))
        else:
            raw.extend((249, 115, 22, 255))
def chunk(tag, data):
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
phys = struct.pack(">IIB", 5669, 5669, 1)  # ~144 DPI = 2x scale
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"pHYs", phys) + chunk(b"IDAT", zlib.compress(bytes(raw))) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
PY
"$CLI_BIN" --no-launch --json measure image "$TEST_PNG" --at 60,60 >"$TMP_DIR/measure.json"
python3 - <<'PY' "$TMP_DIR/measure.json"
import json, sys
m = json.load(open(sys.argv[1]))
scale = m["source"]["scale"]
assert abs(scale - 2.0) < 0.05, f"expected 2.0 scale, got {m}"
assert len(m["measurements"]) == 1, m
print("Measure JSON OK:", scale, m["measurements"][0])
PY

echo "==> [6/8] Verifying MCP stdio JSON-RPC server & session token gate"
if "$CLI_BIN" mcp >/dev/null 2>"$TMP_DIR/mcp-nosess.err"; then
  echo "ERROR: expected snapshotty mcp without session token to fail" >&2
  exit 1
fi
grep -q "no session token" "$TMP_DIR/mcp-nosess.err"
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"verify-parity","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  | timeout 10s "$CLI_BIN" mcp --session verify-parity-probe >"$TMP_DIR/mcp.jsonl"
python3 - <<'PY' "$TMP_DIR/mcp.jsonl"
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
by_id = {obj.get("id"): obj for obj in lines if "id" in obj}
init_res = by_id[1]["result"]
assert init_res["serverInfo"]["name"] == "snapshotty", init_res
tools_resp = by_id[2]
assert "error" in tools_resp or "result" in tools_resp, tools_resp
print("MCP JSON-RPC handshake + session gate OK:", init_res["serverInfo"])
PY

echo "==> [7/8] Verifying live Wayland GUI deeplinks & daemon stability"
"$CLI_BIN" --no-launch --json open "snapshotty://settings" >/dev/null
sleep 0.4
"$CLI_BIN" --no-launch --json open "snapshotty://open/history" >/dev/null
sleep 0.4
"$CLI_BIN" --no-launch --json open "snapshotty://shortcuts" >/dev/null
sleep 0.4
"$CLI_BIN" --no-launch --json open "snapshotty://onboarding" >/dev/null
sleep 0.4

echo "==> [8/8] Verifying live Wayland area recording (GNOME Shell ScreencastArea / fallback)"
AREA_MP4="$TMP_DIR/area-live.mp4"
"$CLI_BIN" --no-launch --json record area --rect 100,100,320,240 --fps 30 --format mp4 --duration 1.5 --output "$AREA_MP4" >"$TMP_DIR/area-rec.json"
python3 - <<'PY' "$AREA_MP4" "$TMP_DIR/area-rec.json"
import json, os, subprocess, sys
mp4, rec_json = sys.argv[1], sys.argv[2]
assert os.path.isfile(mp4), f"missing output file: {mp4}"
size = os.path.getsize(mp4)
assert size >= 1024, f"area recording file too small: {size} bytes"
meta = json.load(open(rec_json))
assert meta.get("file", {}).get("path") == mp4, meta
probe = subprocess.check_output(
    ["ffprobe", "-v", "error", "-select_streams", "v:0",
     "-show_entries", "stream=width,height:format=duration",
     "-of", "json", mp4],
    text=True,
)
info = json.loads(probe)
stream = info["streams"][0]
dur = float(info["format"]["duration"])
assert stream["width"] == 320 and stream["height"] == 240, info
assert dur > 0.3, f"expected duration > 0.3s, got {dur}"
print(f"Live area recording OK: {stream['width']}x{stream['height']}, {dur:.2f}s, {size} bytes")
PY

if ! kill -0 "$APP_PID" 2>/dev/null; then
  echo "ERROR: snapshotty-app terminated unexpectedly during UI deeplinks" >&2
  cat "$LOG_FILE" >&2 || true
  exit 1
fi
if grep -qiE "panicked at|fatal error|SIGSEGV" "$LOG_FILE"; then
  echo "ERROR: panic detected in snapshotty-app log:" >&2
  cat "$LOG_FILE" >&2
  exit 1
fi

echo "ALL LIVE SNAPSHOTTY PARITY VERIFICATION CHECKS PASSED."
