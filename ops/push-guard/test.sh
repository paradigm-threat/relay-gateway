#!/usr/bin/env bash
# Attacks a throwaway server repo through the push guard. Usage: ops/push-guard/test.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"; t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
export GIT_CONFIG_GLOBAL="$t/gitconfig" GIT_CONFIG_NOSYSTEM=1 RELAY_PUSH_GUARD_DIR="$t/conf" RELAY_PUSH_GUARD_NEXT="$t/next/pre-receive" RELAY_MASTER_CATALOG_PATH="$t/none" RELAY_REPO_PATH="$t"
git config --global user.name t; git config --global user.email t@t; git config --global init.defaultBranch main; git config --global gpg.format ssh; git config --global advice.detachedHead false
mkdir -p "$t/conf/allowed_signers.d" "$t/next"; printf '#!/bin/sh\ncat >/dev/null\n' >"$t/next/pre-receive"; chmod +x "$t/next/pre-receive"
for k in good bad job; do ssh-keygen -q -t ed25519 -N '' -f "$t/$k"; done
echo "fleet namespaces=\"git\" $(cut -d' ' -f1,2 "$t/good.pub")" >"$t/conf/allowed_signers"
echo "job namespaces=\"git\" $(cut -d' ' -f1,2 "$t/job.pub")" >"$t/conf/allowed_signers.d/demo"; echo "job2 namespaces=\"git\" $(cut -d' ' -f1,2 "$t/bad.pub")" >"$t/conf/allowed_signers.d/other"
echo "demo:comments" >"$t/conf/open_branches"
git init -q --bare "$t/demo.git"; mkdir -p "$t/demo.git/hooks"; for h in pre-receive reference-transaction; do ln -s "$here/push-guard" "$t/demo.git/hooks/$h"; done
git clone -q "$t/demo.git" "$t/w" 2>/dev/null; cd "$t/w"
say() { echo "$1" >>f; git add -A; }
unsigned() { say "$1"; git commit -q --no-gpg-sign -m "$1"; }
sign() { say "$2"; git -c user.signingkey="$t/$1" commit -q -S -m "$2"; }
fails=0
check() { local want=$1 name=$2; shift 2; local got=ok; REMOTE_ADDR=1.2.3.4 git push -q "$@" >"$t/out" 2>&1 || got=refused
  if [[ $got == "$want" ]]; then echo "pass  $name ($got)"; else echo "FAIL  $name: wanted $want, got $got"; cat "$t/out"; fails=1; fi; }
printf 'policy: allowUnsigned\n' >.relay.yaml; unsigned legacy; git -c core.hooksPath=/dev/null push -q --receive-pack="git -c core.hooksPath=/dev/null receive-pack" origin main; legacy=$(git rev-parse HEAD)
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
git push -q origin main; base=$(git rev-parse HEAD)
# Changes made on the server itself, without a push over git://.
srv() { local want=$1 name=$2; shift 2; local got=ok; git --git-dir="$t/demo.git" "$@" >"$t/out" 2>&1 || got=refused
  if [[ $got == "$want" ]]; then echo "pass  $name ($got)"; else echo "FAIL  $name: wanted $want, got $got"; cat "$t/out"; fails=1; fi; }
git clone -q --bare "$t/demo.git" "$t/peer.git"; git clone -q "$t/peer.git" "$t/p"; cd "$t/p"
unsigned peerspam; git push -q origin main; git push -q origin main:side
srv refused "server pulls an unsigned main from a peer" fetch "$t/peer.git" 'refs/heads/main:refs/heads/main'
srv refused "server force-pulls it" fetch "$t/peer.git" '+refs/heads/*:refs/heads/*'
srv ok "server pulls an unsigned branch that is not published" fetch "$t/peer.git" 'refs/heads/side:refs/heads/side'
srv refused "update-ref to an unsigned commit" update-ref refs/heads/main refs/heads/side
srv refused "update-ref rewriting main" update-ref refs/heads/main "$legacy"
srv refused "update-ref deleting main" update-ref -d refs/heads/main
git reset -q --hard $base; sign good peerok; git push -q -f origin main
srv ok "server pulls a signed main from a peer" fetch "$t/peer.git" 'refs/heads/main:refs/heads/main'
cd "$t/w"; git pull -q --ff-only origin main; unsigned localjob
if git push -q origin main >/dev/null 2>&1; then echo "FAIL  unsigned server job on main was accepted"; fails=1; else echo "pass  unsigned server job on main (refused)"; fi
git reset -q --hard HEAD~1; sign job jobok; if git push -q origin main 2>"$t/out"; then echo "pass  server job signing with its own key (ok)"; else echo "FAIL  signed job"; cat "$t/out"; fails=1; fi
sign good last; : >"$t/conf/allowed_signers"; check refused "no key list on the server" origin main
[[ $fails == 0 ]] && echo "all passed" || exit 1
