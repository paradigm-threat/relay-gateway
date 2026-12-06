#!/usr/bin/env bash
# CI-safe dual-root curation smoke (temp overlay + temp Desktop; scheduler off).
# Does not require a relay-os checkout. Expects gateway binary at RELAY_GW
# or ./target/release|debug/relay-gateway.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GW_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$GW_ROOT"

BASE_URL="${1:-http://127.0.0.1:18080}"
HOSTPORT="${BASE_URL#http://}"
HOSTPORT="${HOSTPORT#https://}"
HOSTPORT="${HOSTPORT%%/*}"
PORT="${HOSTPORT##*:}"
[[ "$PORT" =~ ^[0-9]+$ ]] || PORT=18080

RELAY_GW="${RELAY_GW:-$GW_ROOT/target/release/relay-gateway}"
if [[ ! -x "$RELAY_GW" ]]; then
  RELAY_GW="$GW_ROOT/target/debug/relay-gateway"
fi
if [[ ! -x "$RELAY_GW" ]]; then
  echo "FAIL: relay-gateway binary not found (build release/debug first)" >&2
  exit 1
fi

WORKDIR="${RELAY_SI_CI_WORKDIR:-$GW_ROOT/ci-data/si-curation-smoke}"
rm -rf "$WORKDIR"
mkdir -p "$WORKDIR/repo" "$WORKDIR/overlay" "$WORKDIR/desktop"

export RELAY_SI_CACHE=1
export RELAY_INFERENCE_CACHE=1
export RELAY_SI_CACHE_PATH="$WORKDIR/si-cache.json"
export RELAY_SI_CONSOLE_STATE_PATH="$WORKDIR/si-console.json"
export RELAY_SI_CURATION_SCHEDULER=0
export RELAY_SI_CURATION_REPO="$WORKDIR/overlay"
export CLEVOS_SHELL_OVERLAY="$WORKDIR/overlay"
export CLEVOS_DESKTOP="$WORKDIR/desktop"
export RELAY_SI_CURATION_REAL_GIT=1
export RELAY_REPO_PATH="$WORKDIR/repo"
export RELAY_BIND="127.0.0.1:${PORT}"

init_ci_git() {
  local dir="$1"
  local msg="$2"
  git -C "$dir" init -q -b main
  git -C "$dir" config user.email "ci@clevos.local"
  git -C "$dir" config user.name "clevos-ci"
  printf 'ci-seed\n' >"$dir/README.md"
  git -C "$dir" add README.md
  git -C "$dir" commit -q -m "$msg"
}

# Isolated overlay + Desktop git (never ~/.clevos/shell or ~/Desktop)
init_ci_git "$RELAY_SI_CURATION_REPO" "ci: seed overlay"
init_ci_git "$CLEVOS_DESKTOP" "ci: seed desktop"
# Free any stale listener on the smoke port
if command -v fuser >/dev/null 2>&1; then
  fuser -k "${PORT}/tcp" >/dev/null 2>&1 || true
  sleep 0.3
fi

LOG="$WORKDIR/gateway.log"
"$RELAY_GW" serve --repo "$RELAY_REPO_PATH" --bind "$RELAY_BIND" >"$LOG" 2>&1 &
GW_PID=$!
cleanup() {
  kill "$GW_PID" 2>/dev/null || true
  wait "$GW_PID" 2>/dev/null || true
}
trap cleanup EXIT

for _ in $(seq 1 60); do
  if curl -sfS "$BASE_URL/api/mcp/clevos-os?health=1" >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done
curl -sfS "$BASE_URL/api/mcp/clevos-os?health=1" | jq -e '.seedCount == 24' >/dev/null \
  || { echo "FAIL: health seedCount!=24"; cat "$LOG" >&2; exit 1; }

MARKER="$RELAY_SI_CURATION_REPO/ci-marker.txt"
printf 'dirty-for-ci %s\n' "$(date -Is)" >"$MARKER"
DESK_MARKER="$CLEVOS_DESKTOP/ci-desk-marker.txt"
printf 'dirty-desktop-for-ci %s\n' "$(date -Is)" >"$DESK_MARKER"

python3 - "$BASE_URL" <<'PY'
import json, sys, urllib.request

base = sys.argv[1].rstrip("/") + "/api/mcp/clevos-os"

def rpc(method, params, id=1):
    req = urllib.request.Request(
        base,
        data=json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).encode(),
        headers={"content-type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.load(r)

def tool(name, arguments, id=1):
    body = rpc("tools/call", {"name": name, "arguments": arguments}, id)
    text = body["result"]["content"][0]["text"]
    return json.loads(text)

rules = tool("si_curation_get_rules", {}, 1)
assert rules["rules"]["cadence"] == "daily", rules
assert rules["rules"]["path_allow"] == ["~/.clevos/shell/**", "~/Desktop/**"], rules
print("rules ok", rules["rules"]["cadence"], rules["rules"]["path_allow"])

status = tool("os_git_status", {}, 2)
print("git status", status.get("mode"), "clean=", status.get("clean"), "dirty=", status.get("dirty"))
assert status.get("mode") == "host" or status.get("stub") is False, status
assert status.get("clean") is False, status

run = tool(
    "si_curation_run_once",
    {"message": "curation: ci smoke batch", "confirm": True},
    3,
)
print(
    "run_once",
    {k: run.get(k) for k in ("ok", "executed", "mode", "committed", "skipped", "sha", "repos", "error")},
)
assert run.get("ok") is True and run.get("executed") is True, run
assert run.get("mode") == "host", run
assert run.get("committed") is True, run
committed = [r for r in (run.get("repos") or []) if r.get("committed") is True]
assert len(committed) >= 2, run

status2 = tool("os_git_status", {}, 4)
print("git status after", "clean=", status2.get("clean"), "dirty=", status2.get("dirty"))
assert status2.get("clean") is True, status2
print("PASS: si-curation-ci-smoke (temp overlay + Desktop, scheduler off, host commit)")
PY

for d in "$RELAY_SI_CURATION_REPO" "$CLEVOS_DESKTOP"; do
  PORCELAIN="$(git -C "$d" status --porcelain)"
  if [[ -n "$PORCELAIN" ]]; then
    echo "FAIL: $d still dirty after curation:" >&2
    echo "$PORCELAIN" >&2
    exit 1
  fi
done
