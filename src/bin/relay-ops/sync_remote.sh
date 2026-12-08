set -euo pipefail
# Remote half of `relay-ops sync` (fed to `bash -s -- PEER PORT DATA` over SSH; also run by
# scripts/test-sync-remote.sh with the SYNC_* overrides below).
#
# Output: SYNC_RESULT only for non-noop branches; SYNC_REPO repo=<r> branches=<n> once per repo that
# was compared against the peer; SYNC_SUMMARY at the end.
# Contract: exit 0 only when every bare repo ended `updated` / `noop` against the peer.
# A rejected or failed peer fetch is a FAILURE, never a WARN:
#   SYNC_RESULT repo=<r> branch=<b> status=<s> local=<sha12> peer=<sha12>
#   status = updated | noop | replica_ahead | diverged | fetch_failed | local_only
# `replica_ahead` = this node holds commits the peer lacks (retrying cannot help).
# Every command that could read stdin gets </dev/null: stdin IS this script.
INSTALL="${SYNC_INSTALL:-/opt/relay}"
SCRIPT="$INSTALL/bin/relay-startup-catalog-sync.sh"
# Sentinel '-' means no peer (empty args cannot cross ssh argv reliably).
PEER="${1:--}"
[[ "$PEER" == "-" ]] && PEER=""
PORT="${2:-9418}"
DATA="${3:-/opt/relay/data}"
# Test/override hooks (unset on real nodes).
GIT_PREFIX="${SYNC_GIT_PREFIX-sudo -u relay}"
PEER_BASE="${SYNC_PEER_BASE:-git://${PEER}:${PORT}}"
SKIP_CATALOG="${SYNC_SKIP_CATALOG:-0}"

GITCMD=()
if [[ -n "$GIT_PREFIX" ]]; then
  read -ra GITCMD <<<"$GIT_PREFIX"
fi
GITCMD+=(git)
gitr() { "${GITCMD[@]}" "$@" </dev/null; }

if [[ "$SKIP_CATALOG" != "1" ]]; then
  if [[ ! -x "$SCRIPT" ]]; then
    echo "NO_INSTALL: missing $SCRIPT — use Repair/update (Linode seed) on an empty VM, not Synchronize"
    exit 1
  fi
  echo "catalog-sync begin $(hostname -f 2>/dev/null || hostname)"
  if command -v systemd-run >/dev/null 2>&1; then
    sudo systemd-run --quiet --wait --collect --pipe \
      --property=User=relay \
      --property=EnvironmentFile=-$INSTALL/relay.env \
      "$SCRIPT" </dev/null
  else
    sudo -u relay "$SCRIPT" </dev/null
  fi
fi

SYNC_UPDATED=0
SYNC_NOOP=0
SYNC_AHEAD=0
SYNC_DIVERGED=0
SYNC_FAILED=0

emit_result() { # repo branch status local peer
  # noop rows are counted but not printed (SYNC_REPO lists the repo); SYNC_VERBOSE=1 prints all.
  if [[ "$3" != "noop" || "${SYNC_VERBOSE:-0}" == "1" ]]; then
    echo "SYNC_RESULT repo=$1 branch=$2 status=$3 local=${4:--} peer=${5:--}"
  fi
  case "$3" in
    updated) SYNC_UPDATED=$((SYNC_UPDATED + 1)) ;;
    noop) SYNC_NOOP=$((SYNC_NOOP + 1)) ;;
    replica_ahead) SYNC_AHEAD=$((SYNC_AHEAD + 1)) ;;
    diverged) SYNC_DIVERGED=$((SYNC_DIVERGED + 1)) ;;
    fetch_failed) SYNC_FAILED=$((SYNC_FAILED + 1)) ;;
  esac
}

short() { printf '%s' "${1:0:12}"; }

sync_repo_from_peer() {
  local bare="$1" name url peer_heads before out rc psha pref br lsha bsha st
  name=$(basename "$bare" .git)
  url="${PEER_BASE}/${name}.git"
  if ! peer_heads=$(timeout 30 git ls-remote --heads "$url" 2>&1 </dev/null); then
    url="${PEER_BASE}/${name}"
    if ! peer_heads=$(timeout 30 git ls-remote --heads "$url" 2>&1 </dev/null); then
      echo "  ls-remote $name failed: $(printf '%s' "$peer_heads" | tail -1)"
      emit_result "$name" "*" fetch_failed - -
      return 0
    fi
  fi
  before=$(gitr --git-dir="$bare" for-each-ref --format='%(objectname) %(refname:short)' refs/heads 2>/dev/null || true)
  rc=0
  out=$(timeout 120 "${GITCMD[@]}" --git-dir="$bare" fetch "$url" 'refs/heads/*:refs/heads/*' 2>&1 </dev/null) || rc=$?
  if [[ "$rc" -ne 0 ]]; then
    printf '%s\n' "$out" | sed 's/^/  fetch: /'
  fi
  if [[ -z "$peer_heads" ]]; then
    echo "  $name: peer has no branches (empty repo)"
    emit_result "$name" "-" noop - -
  fi
  echo "SYNC_REPO repo=$name branches=$(awk 'NF{n++} END{print n+0}' <<<"$peer_heads")"
  while read -r psha pref; do
    [[ -z "${psha:-}" ]] && continue
    br="${pref#refs/heads/}"
    lsha=$(gitr --git-dir="$bare" rev-parse -q --verify "refs/heads/${br}^{commit}" 2>/dev/null || true)
    bsha=$(awk -v b="$br" '$2==b{print $1}' <<<"$before")
    if [[ "$lsha" == "$psha" ]]; then
      if [[ "$bsha" == "$psha" ]]; then st=noop; else st=updated; fi
    elif [[ -z "$lsha" ]]; then
      st=fetch_failed
    elif ! gitr --git-dir="$bare" cat-file -e "${psha}^{commit}" 2>/dev/null; then
      st=fetch_failed
    elif gitr --git-dir="$bare" merge-base --is-ancestor "$psha" "$lsha" 2>/dev/null; then
      st=replica_ahead
    elif gitr --git-dir="$bare" merge-base --is-ancestor "$lsha" "$psha" 2>/dev/null; then
      # Behind but the fast-forward did not land (e.g. branch checked out in a worktree).
      st=fetch_failed
    else
      st=diverged
    fi
    emit_result "$name" "$br" "$st" "$(short "$lsha")" "$(short "$psha")"
  done < <(awk '{print $1, $2}' <<<"$peer_heads")
  # Branches only this node has: informational (never pruned, never fatal).
  while read -r lsha br; do
    [[ -z "${br:-}" ]] && continue
    if ! awk -v r="refs/heads/$br" '$2==r{f=1} END{exit !f}' <<<"$peer_heads"; then
      emit_result "$name" "$br" local_only "$(short "$lsha")" -
    fi
  done <<<"$before"
}

if [[ -n "$PEER" && -d "$DATA" ]]; then
  echo "peer-fetch from $PEER"
  shopt -s nullglob
  # Catalog-missing repos: create empty bare then fill from peer (no GitLab needed).
  # Prefer the union of local authorized_repos AND the peer's on-disk repos so a
  # publisher-seeded slug (e.g. clevos-music) is ensured even when this node's
  # /api/config authorized list has not caught up yet.
  if [[ "$SKIP_CATALOG" != "1" ]] && command -v curl >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
    AUTH_JSON=$(curl -fsS -m 30 -X POST http://127.0.0.1:8080/api/config 2>/dev/null </dev/null || true)
    PEER_JSON=$(curl -fsS -m 30 -X POST "http://${PEER}:8080/api/config" 2>/dev/null </dev/null || true)
    NAMES=$(python3 -c 'import json,sys
names=[]
def add(raw):
  if not raw: return
  try:
    d=json.loads(raw)
  except Exception:
    return
  for key in ("authorized_repos", "repos"):
    for n in (d.get(key) or []):
      if isinstance(n, str) and n.strip() and n.strip() not in names:
        names.append(n.strip())
add(sys.argv[1]); add(sys.argv[2])
print("\n".join(names))
' "${AUTH_JSON:-}" "${PEER_JSON:-}" 2>/dev/null || true)
    while IFS= read -r name; do
      [[ -z "$name" ]] && continue
      bare="$DATA/${name}.git"
      if [[ ! -d "$bare" ]]; then
        echo "ensure-bare $name (in catalog/peer, missing locally)"
        curl -fsS -m 60 -X POST "http://127.0.0.1:8080/api/git/ensure-bare/${name}" </dev/null \
          || echo "WARN ensure-bare $name failed"
      fi
    done <<<"$NAMES"
  fi
  # No --prune: a branch only this node has is reported (local_only), never deleted.
  for bare in "$DATA"/*.git; do
    sync_repo_from_peer "$bare"
  done
fi
echo "catalog-sync end"
echo "SYNC_SUMMARY updated=$SYNC_UPDATED noop=$SYNC_NOOP replica_ahead=$SYNC_AHEAD diverged=$SYNC_DIVERGED fetch_failed=$SYNC_FAILED"
if [[ $((SYNC_AHEAD + SYNC_DIVERGED + SYNC_FAILED)) -gt 0 ]]; then
  echo "SYNC_FAILED: $((SYNC_AHEAD + SYNC_DIVERGED + SYNC_FAILED)) branch(es) did not align with peer ${PEER:-?}"
  exit 1
fi
