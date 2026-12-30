#!/usr/bin/env bash
# Attacks a throwaway server repo through the push guard. Usage: ops/push-guard/test.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"; t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
export GIT_CONFIG_GLOBAL="$t/gitconfig" GIT_CONFIG_NOSYSTEM=1 RELAY_PUSH_GUARD_DIR="$t/conf" RELAY_PUSH_GUARD_NEXT="$t/next/pre-receive" RELAY_MASTER_CATALOG_PATH="$t/none"
git config --global user.name t; git config --global user.email t@t; git config --global init.defaultBranch main; git config --global gpg.format ssh; git config --global advice.detachedHead false
mkdir -p "$t/conf/allowed_signers.d" "$t/next"; printf '#!/bin/sh\ncat >/dev/null\n' >"$t/next/pre-receive"; chmod +x "$t/next/pre-receive"
for k in good bad job; do ssh-keygen -q -t ed25519 -N '' -f "$t/$k"; done
echo "fleet namespaces=\"git\" $(cut -d' ' -f1,2 "$t/good.pub")" >"$t/conf/allowed_signers"
echo "job namespaces=\"git\" $(cut -d' ' -f1,2 "$t/job.pub")" >"$t/conf/allowed_signers.d/demo"; echo "job2 namespaces=\"git\" $(cut -d' ' -f1,2 "$t/bad.pub")" >"$t/conf/allowed_signers.d/other"
echo "demo:comments" >"$t/conf/open_branches"
git init -q --bare "$t/demo.git"; mkdir -p "$t/demo.git/hooks"; ln -s "$here/pre-receive" "$t/demo.git/hooks/pre-receive"
git clone -q "$t/demo.git" "$t/w" 2>/dev/null; cd "$t/w"
say() { echo "$1" >>f; git add -A; }
unsigned() { say "$1"; git commit -q --no-gpg-sign -m "$1"; }
sign() { say "$2"; git -c user.signingkey="$t/$1" commit -q -S -m "$2"; }
fails=0
check() { local want=$1 name=$2; shift 2; local got=ok; REMOTE_ADDR=1.2.3.4 git push -q "$@" >"$t/out" 2>&1 || got=refused
  if [[ $got == "$want" ]]; then echo "pass  $name ($got)"; else echo "FAIL  $name: wanted $want, got $got"; cat "$t/out"; fails=1; fi; }
printf 'policy: allowUnsigned\n' >.relay.yaml; unsigned legacy; git push -q origin main; legacy=$(git rev-parse HEAD)
printf 'policy: requireSigned\n' >.relay.yaml; sign good lockdown; check ok "signed by a known key" origin main; base=$(git rev-parse HEAD)
unsigned spam; check refused "unsigned commit on main" origin main; git reset -q --hard $base
sign bad spam; check refused "signed by a key trusted only for another repo" origin main; git reset -q --hard $base
sign job jobwork; check ok "signed by this repo's own job key" origin main; base=$(git rev-parse HEAD)
unsigned hidden; sign good cover; check refused "unsigned commit hidden under a signed one" origin main; git reset -q --hard $base
git checkout -q -B evil $legacy; echo x >spam.html; git add -A; git commit -q --no-gpg-sign -m evil; git merge -q --no-gpg-sign -s ours -m m $base
check refused "old-policy merge that fast-forwards main" origin evil:main
check refused "rewriting main to older history" -f origin $legacy:main
check refused "deleting main" origin :main
check refused "unsigned new branch" origin evil:feature
check refused "hidden ref" origin evil:refs/x/y
check refused "unsigned tag" origin evil:refs/tags/v1
git checkout -q -B c $base; unsigned hello; check ok "unsigned post to the comments branch" origin c:comments
check refused "rewriting the comments branch" -f origin $legacy:comments
git checkout -q main; sign good more; check ok "signed feature branch" origin main:feature
: >"$t/conf/allowed_signers"; check refused "no key list on the server" origin main
unset REMOTE_ADDR; git checkout -q -B job main; unsigned job; git push -q origin job:jobs && echo "pass  server job by local path (ok)"
[[ $fails == 0 ]] && echo "all passed" || exit 1
