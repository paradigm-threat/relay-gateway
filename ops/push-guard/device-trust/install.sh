#!/usr/bin/env bash
# Run on a server, as root, from a folder holding this directory's files, push-guard and relay-trust.
#   install.sh main   the server that accepts pushes and runs Inbox
#   install.sh copy   a server that follows it
# Safe to run again. Phone approvals start working once a device list has been accepted.
set -euo pipefail
role="${1:-}"; [[ "$role" == main || "$role" == copy ]] || { echo "usage: install.sh main|copy" >&2; exit 2; }
here="$(cd "$(dirname "$0")" && pwd)"; conf=/etc/relay/push-guard
[[ -s "$conf/allowed_signers" ]] || { echo "install the push guard first" >&2; exit 1; }
install -d /usr/local/lib/relay-trust; install -d -m 700 /var/lib/relay-trust /var/lib/relay-trust/drop
put() { install -m "$1" "$2" "$3.new"; mv -f "$3.new" "$3"; }
put 755 "$here/relay-trust" /usr/local/bin/relay-trust
[[ "$(/usr/local/bin/relay-trust 2>&1 || true)" == relay-trust:* ]] || { echo "relay-trust does not run here" >&2; exit 1; }
[[ -s "$conf/root_signers" ]] || put 644 "$here/root_signers" "$conf/root_signers"
cp -p "$conf/push-guard" "$conf/push-guard.bak"
if [[ "$role" == main ]]; then
  put 755 "$here/relay-trust-apply" /usr/local/lib/relay-trust/relay-trust-apply
  rm -f "$conf/follow"; units=(relay-trust-apply.service relay-trust-apply.path); start=relay-trust-apply.path
else
  touch "$conf/follow"; units=(relay-trust-sync.service relay-trust-sync.timer); start=relay-trust-sync.timer
fi
for u in "${units[@]}"; do put 644 "$here/$u" "/etc/systemd/system/$u"; done
put 755 "$here/push-guard" "$conf/push-guard"
systemctl daemon-reload; systemctl enable --now "$start"
echo "installed as $role"
