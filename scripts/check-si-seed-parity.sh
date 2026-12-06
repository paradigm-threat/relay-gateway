#!/usr/bin/env bash
# Compare gateway embed seed to optional relay-os canonical copy.
# Skip (exit 0) when the sibling/os seed is absent; fail only on hash mismatch.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GW_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
EMBED="${RELAY_GW_SI_SEED:-$GW_ROOT/src/si_routine_seed.json}"

resolve_os_seed() {
  if [[ -n "${RELAY_OS_SI_SEED:-}" ]]; then
    printf '%s\n' "$RELAY_OS_SI_SEED"
    return
  fi
  local candidates=(
    "$GW_ROOT/../relay-os/si-cache/si_routine_seed.json"
    "$GW_ROOT/../../relay/relay-os/si-cache/si_routine_seed.json"
  )
  local c
  for c in "${candidates[@]}"; do
    if [[ -f "$c" ]]; then
      printf '%s\n' "$c"
      return
    fi
  done
  return 1
}

if [[ ! -f "$EMBED" ]]; then
  echo "FAIL: missing gateway embed seed: $EMBED" >&2
  exit 1
fi

if ! OS_SEED="$(resolve_os_seed)"; then
  echo "SKIP: relay-os si_routine_seed.json not found (set RELAY_OS_SI_SEED to enforce)"
  exit 0
fi

hash_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

H_EMBED="$(hash_file "$EMBED")"
H_OS="$(hash_file "$OS_SEED")"
echo "embed: $EMBED"
echo "  sha256=$H_EMBED"
echo "os:    $OS_SEED"
echo "  sha256=$H_OS"

if [[ "$H_EMBED" != "$H_OS" ]]; then
  echo "FAIL: SI seed hash drift between gateway embed and relay-os canonical" >&2
  echo "Copy relay-os/si-cache/si_routine_seed.json → relay-gateway/src/si_routine_seed.json before release." >&2
  exit 1
fi

# Prefer deriving expected count from the seed file (not a hardcoded constant alone).
COUNT="$(python3 - "$EMBED" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
routines = doc.get("routines")
if not isinstance(routines, list):
    raise SystemExit("routines must be a list")
print(len(routines))
PY
)"
echo "seedCount=$COUNT"
if [[ "$COUNT" != "24" ]]; then
  echo "FAIL: expected 24 routines in seed, got $COUNT" >&2
  exit 1
fi
echo "PASS: SI seed parity (count=$COUNT)"
