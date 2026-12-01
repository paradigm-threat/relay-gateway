#!/usr/bin/env bash
# Build PWA download pack from a relay-ssr-cache worktree or bare tip.
#
# Usage:
#   pack-ssr-offline-corpus.sh \
#     --cache <worktree|bare.git> \
#     --prefix sites/paradigmthreat.net/ \
#     --out /opt/relay/state/offline-packs/paradigmthreat.net \
#     [--branch main]
#
# Writes:
#   $OUT/ssr-corpus.tar.gz
#   $OUT/ssr-pack-manifest.json
set -euo pipefail

CACHE=""
PREFIX=""
OUT=""
BRANCH="${RELAY_SSR_CACHE_BRANCH:-main}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --cache) CACHE="${2:-}"; shift 2 ;;
    --prefix) PREFIX="${2:-}"; shift 2 ;;
    --out) OUT="${2:-}"; shift 2 ;;
    --branch) BRANCH="${2:-}"; shift 2 ;;
    -h|--help)
      sed -n '2,20p' "$0"
      exit 0
      ;;
    *)
      echo "unknown arg: $1" >&2
      exit 2
      ;;
  esac
done

[[ -n "$CACHE" && -n "$PREFIX" && -n "$OUT" ]] || {
  echo "usage: $0 --cache <path> --prefix sites/host/ --out <dir>" >&2
  exit 2
}

PREFIX="${PREFIX#/}"
[[ "$PREFIX" == */ ]] || PREFIX="${PREFIX}/"

if [[ -d "$CACHE/.git" || -f "$CACHE/HEAD" ]]; then
  :
elif [[ -d "$CACHE" && -f "$CACHE/HEAD" ]]; then
  :
else
  echo "cache path missing: $CACHE" >&2
  exit 1
fi

mkdir -p "$OUT"
TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

# Resolve git-dir + treeish
if [[ -d "$CACHE/.git" ]]; then
  GIT_DIR="$(git -C "$CACHE" rev-parse --git-dir)"
  [[ "$GIT_DIR" = /* ]] || GIT_DIR="$CACHE/$GIT_DIR"
  TREEISH="$(git -C "$CACHE" rev-parse HEAD)"
  WORK="$CACHE"
elif [[ -f "$CACHE/HEAD" ]]; then
  GIT_DIR="$CACHE"
  TREEISH="$(git --git-dir="$GIT_DIR" rev-parse "refs/heads/${BRANCH}" 2>/dev/null || git --git-dir="$GIT_DIR" rev-parse HEAD)"
  WORK="$TMP/wt"
  git --git-dir="$GIT_DIR" worktree add --detach "$WORK" "$TREEISH" >/dev/null
else
  echo "not a git worktree or bare: $CACHE" >&2
  exit 1
fi

PREFIX_DIR="$WORK/${PREFIX%/}"
[[ -d "$PREFIX_DIR" ]] || {
  echo "prefix missing in tip: $PREFIX" >&2
  exit 1
}

ARCHIVE="$OUT/ssr-corpus.tar.gz"
# Archive paths relative to prefix parent so extract yields sites/<host>/...
PARENT="$(dirname "${PREFIX%/}")"
BASE="$(basename "${PREFIX%/}")"
if [[ "$PARENT" == "." ]]; then
  tar -C "$WORK" -czf "$ARCHIVE" "$BASE"
else
  tar -C "$WORK/$PARENT" -czf "$ARCHIVE" "$BASE"
fi

META="$PREFIX_DIR/_meta.json"
CONTENT_TIP=""
HOOK_ASSETS_TIP=""
if [[ -f "$META" ]]; then
  CONTENT_TIP="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("contentTip",""))' "$META" 2>/dev/null || true)"
  HOOK_ASSETS_TIP="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("hookAssetsTip",""))' "$META" 2>/dev/null || true)"
fi

BYTES="$(wc -c <"$ARCHIVE" | tr -d ' ')"
FILE_COUNT="$(find "$PREFIX_DIR" -type f | wc -l | tr -d ' ')"
NOW="$(TZ=America/New_York date +%Y-%m-%d)"

python3 <<PY
import json
out = r"""$OUT/ssr-pack-manifest.json"""
manifest = {
  "schema": "pt.offline-ssr-pack.v1",
  "cacheRepo": "relay-ssr-cache",
  "prefix": r"""$PREFIX""",
  "cacheTip": r"""$TREEISH""",
  "contentTip": r"""$CONTENT_TIP""",
  "hookAssetsTip": r"""$HOOK_ASSETS_TIP""",
  "packUrl": "/offline/ssr-corpus.tar.gz",
  "approxBytes": int("""$BYTES"""),
  "fileCount": int("""$FILE_COUNT"""),
  "generated": r"""$NOW""",
  "notes": "Shell + body fragments from relay-ssr-cache. Photos are a separate pack.",
}
with open(out, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
print("wrote", out, "bytes=$BYTES", "files=$FILE_COUNT", "tip=$TREEISH")
PY

echo "[pack-ssr-offline] $ARCHIVE ($BYTES bytes)"
