#!/usr/bin/env bash
# Exercises src/bin/relay-ops/sync_remote.sh against local bare repos:
#   behind -> updated (exit 0), noop (exit 0), replica ahead, diverged, unreachable (exit 1).
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="$HERE/../src/bin/relay-ops/sync_remote.sh"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export SYNC_GIT_PREFIX="" SYNC_SKIP_CATALOG=1 SYNC_PEER_BASE="$T/pub"

fail=0
check() { # name expected_rc expected_grep...
  local name="$1" want_rc="$2"; shift 2
  local out rc
  out=$(bash "$SCRIPT" pub1 9418 "$T/data" </dev/null 2>&1); rc=$?
  if [[ "$rc" -ne "$want_rc" ]]; then echo "FAIL $name: rc=$rc want=$want_rc"; echo "$out"; fail=1; return; fi
  local pat
  for pat in "$@"; do
    if ! grep -q -- "$pat" <<<"$out"; then echo "FAIL $name: missing '$pat'"; echo "$out"; fail=1; return; fi
  done
  echo "ok   $name"
}

mkpub() { # name -> commits c1 c2 on main in $T/pub/name.git; work clone in $T/w/name
  mkdir -p "$T/pub" "$T/w"
  git init -q --bare -b main "$T/pub/$1.git"
  git clone -q "$T/pub/$1.git" "$T/w/$1" 2>/dev/null
  git -C "$T/w/$1" checkout -q -b main 2>/dev/null || true
  echo 1 >"$T/w/$1/f"; git -C "$T/w/$1" add f; git -C "$T/w/$1" commit -q -m c1
  git -C "$T/w/$1" push -q origin main
}
advance() { echo "$2" >>"$T/w/$1/f"; git -C "$T/w/$1" commit -qam "$2"; git -C "$T/w/$1" push -q origin main; }
mkreplica() { mkdir -p "$T/data"; git clone -q --bare "$T/pub/$1.git" "$T/data/$1.git"; }

# 1) replica behind: fast-forward lands -> updated, exit 0
mkpub behind; mkreplica behind; advance behind c2
check behind 0 'status=updated' 'SYNC_SUMMARY updated=1'
# 2) rerun: noop
check behind-rerun 0 'SYNC_SUMMARY updated=0 noop=1' 'SYNC_REPO repo=behind'
rm -rf "$T/data" "$T/pub" "$T/w"

# 3) replica ahead (the clevertree-site case): exit 1 + replica_ahead
mkpub ahead; mkreplica ahead
git clone -q "$T/data/ahead.git" "$T/w/ahead-r" 2>/dev/null
echo extra >>"$T/w/ahead-r/f"; git -C "$T/w/ahead-r" commit -qam extra; git -C "$T/w/ahead-r" push -q origin HEAD:main
check ahead 1 'status=replica_ahead' 'SYNC_FAILED'
rm -rf "$T/data" "$T/pub" "$T/w"

# 4) diverged
mkpub div; mkreplica div
git clone -q "$T/data/div.git" "$T/w/div-r" 2>/dev/null
echo local >>"$T/w/div-r/f"; git -C "$T/w/div-r" commit -qam local; git -C "$T/w/div-r" push -q origin HEAD:main
advance div remote
check diverged 1 'status=diverged'
rm -rf "$T/data" "$T/pub" "$T/w"

# 5) peer unreachable (no repo on peer)
mkdir -p "$T/data" "$T/pub"; git init -q --bare -b main "$T/data/gone.git"
check unreachable 1 'status=fetch_failed'
rm -rf "$T/data" "$T/pub"

# 6) local-only branch is reported, never pruned, never fatal
mkpub lo; mkreplica lo
git -C "$T/data/lo.git" branch only-here main
check local-only 0 'status=local_only' 'branch=only-here'
git -C "$T/data/lo.git" rev-parse -q --verify refs/heads/only-here >/dev/null || { echo "FAIL local-only: branch pruned"; fail=1; }

exit "$fail"
