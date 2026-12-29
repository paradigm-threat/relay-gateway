#!/usr/bin/env bash
# Restore relay:relay on bare repos under the data root.
# Root git fetches leave objects the gateway cannot write. Run as root.
set -euo pipefail

DATA="${RELAY_REPO_PATH:-/opt/relay/data}"
[[ -d "$DATA" ]] || exit 0
shopt -s nullglob

fixed=0
ok=0
for bare in "$DATA"/*.git; do
  [[ -d "$bare" ]] || continue
  name=$(basename "$bare" .git)
  owner=$(stat -c %U "$bare" 2>/dev/null || echo unknown)
  stray=$(find "$bare" -not -user relay -print -quit 2>/dev/null || true)
  if [[ "$owner" != "relay" || -n "$stray" ]]; then
    chown -R relay:relay "$bare"
    chmod -R u+rwX,g+rX,o+rX "$bare"
    echo "fixed $name (was owner=$owner)"
    fixed=$((fixed + 1))
  else
    ok=$((ok + 1))
  fi
done
echo "summary fixed=$fixed ok=$ok"
