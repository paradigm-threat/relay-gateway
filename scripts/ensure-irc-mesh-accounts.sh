#!/usr/bin/env bash
# Provision the fleet IRC identity layer (Ergo accounts + locked #relay) and roll authenticated agents.
#
#   scripts/ensure-irc-mesh-accounts.sh            # secrets + accounts + lock channels + agents
#   scripts/ensure-irc-mesh-accounts.sh --status   # show what is provisioned (no changes)
#
# Secrets (never committed): ${RELAY_IRC_SECRETS:-~/.config/relay-ops/irc-mesh-secrets.json}  (0600)
#   {"pub1": "...", "mesh1": "...", "mesh2": "...", "relay-ops": "..."}
# Per node: /opt/relay/irc-mesh.env (0600)  RELAY_IRC_ACCOUNT / RELAY_IRC_PASSWORD
#   consumed by flashback-irc-agent (and relay-gateway irc_mesh) via systemd drop-ins.
#
# Order matters: Ergo nick-reservation is strict once an account exists, so every agent is stopped,
# accounts are registered, the ops channels are locked while EMPTY, and only then do authenticated
# agents start. Downtime of the IRC agents is ~20s per run (journal → #logs lines are not queued).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
FLEET_JSON="${RELAY_FLEET_JSON:-$REPO/ops/fleet.json}"
SECRETS="${RELAY_IRC_SECRETS:-$HOME/.config/relay-ops/irc-mesh-secrets.json}"
SSH_KEY="${RELAY_SSH_KEY:-$HOME/.ssh/id_ed25519_relay_gateway}"
AGENT_SRC="${FAN_EDITS_IRC_AGENT:-$HOME/dev/fan-edits/ops/chat/irc-agent}"
CHANNELS="${RELAY_IRC_LOCK_CHANNELS:-#relay #relay-stats}"
PUB_FQDN="${RELAY_PUBLISH_FQDN:-pub1.relaygateway.net}"
MODE="${1:-apply}"

SSH=(ssh -i "$SSH_KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new)

mapfile -t NODES < <(python3 - "$FLEET_JSON" <<'PY'
import json, sys
for n in json.load(open(sys.argv[1]))["nodes"]:
    print(n["fqdn"], n.get("sshUser", "root"))
PY
)

short() { echo "${1%%.*}"; }
ssh_node() { local fqdn="$1" user="$2"; shift 2; "${SSH[@]}" "$user@$fqdn" "$@"; }

ensure_secrets() {
  umask 077
  mkdir -p "$(dirname "$SECRETS")"
  python3 - "$SECRETS" "$FLEET_JSON" <<'PY'
import json, os, secrets, sys
path, fleet = sys.argv[1], sys.argv[2]
want = [n["fqdn"].split(".")[0] for n in json.load(open(fleet))["nodes"]] + ["relay-ops"]
cur = json.load(open(path)) if os.path.exists(path) else {}
added = [k for k in want if k not in cur]
for k in added:
    cur[k] = secrets.token_urlsafe(24)
if added or not os.path.exists(path):
    with open(path, "w") as f:
        json.dump(cur, f, indent=2)
    os.chmod(path, 0o600)
    print("secrets: generated " + ",".join(added), file=sys.stderr)
PY
  chmod 600 "$SECRETS"
}

status() {
  echo "== secrets: $SECRETS ($( [[ -f $SECRETS ]] && echo present || echo missing ))"
  for entry in "${NODES[@]}"; do
    read -r fqdn user <<<"$entry"
    echo "== $fqdn"
    ssh_node "$fqdn" "$user" 'test -f /opt/relay/irc-mesh.env && echo "irc-mesh.env: present" || echo "irc-mesh.env: MISSING";
      systemctl is-active flashback-irc-agent;
      journalctl -u flashback-irc-agent -n 3 --no-pager 2>/dev/null | tail -3' 2>&1 || true
  done
}

apply() {
  [[ -d "$AGENT_SRC" ]] || { echo "agent source missing: $AGENT_SRC" >&2; exit 1; }
  ensure_secrets

  echo "== stop agents"
  for entry in "${NODES[@]}"; do
    read -r fqdn user <<<"$entry"
    ssh_node "$fqdn" "$user" 'systemctl stop flashback-irc-agent' || true
  done
  sleep 2   # let Ergo reap the dropped sessions so nicks/channels are free

  echo "== provision Ergo on $PUB_FQDN"
  local puser
  puser="$(awk -v f="$PUB_FQDN" '$1==f{print $2}' < <(printf '%s\n' "${NODES[@]}"))"
  puser="${puser:-root}"
  "${SSH[@]}" "$puser@$PUB_FQDN" 'umask 077; cat > /opt/relay/chat/irc_mesh_provision.py' <"$HERE/irc_mesh_provision.py"
  python3 - "$SECRETS" "$CHANNELS" <<'PY' | "${SSH[@]}" "$puser@$PUB_FQDN" 'python3 /opt/relay/chat/irc_mesh_provision.py'
import json, sys
print(json.dumps({"accounts": json.load(open(sys.argv[1])), "founder": "relay-ops",
                  "channels": sys.argv[2].split()}))
PY

  echo "== roll authenticated agents"
  for entry in "${NODES[@]}"; do
    read -r fqdn user <<<"$entry"
    local acct pw
    acct="$(short "$fqdn")"
    pw="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$SECRETS" "$acct")"
    rsync -a --delete --exclude node_modules -e "ssh -i $SSH_KEY -o IdentitiesOnly=yes" \
      "$AGENT_SRC/" "$user@$fqdn:/opt/relay/chat/irc-agent/"
    printf 'RELAY_IRC_ACCOUNT=%s\nRELAY_IRC_PASSWORD=%s\n' "$acct" "$pw" |
      ssh_node "$fqdn" "$user" 'umask 077; cat > /opt/relay/irc-mesh.env; chmod 600 /opt/relay/irc-mesh.env;
        mkdir -p /etc/systemd/system/flashback-irc-agent.service.d;
        printf "[Service]\nEnvironmentFile=/opt/relay/irc-mesh.env\n" > /etc/systemd/system/flashback-irc-agent.service.d/20-irc-account.conf;
        systemctl daemon-reload; systemctl restart flashback-irc-agent; sleep 3;
        systemctl is-active flashback-irc-agent;
        journalctl -u flashback-irc-agent -n 4 --no-pager | tail -4'
  done

  # relay-ops (this machine) reads the same secrets file; write a convenience env for its unit.
  local ropw
  ropw="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["relay-ops"])' "$SECRETS")"
  umask 077
  mkdir -p "$HOME/.config/relay-ops"
  printf 'RELAY_OPS_IRC_ACCOUNT=relay-ops\nRELAY_OPS_IRC_PASSWORD=%s\n' "$ropw" >"$HOME/.config/relay-ops/irc.env"
  chmod 600 "$HOME/.config/relay-ops/irc.env"
  echo "== done (relay-ops env: ~/.config/relay-ops/irc.env)"
}

case "$MODE" in
  --status|status) status ;;
  apply|--apply) apply ;;
  *) echo "usage: $0 [--status|--apply]" >&2; exit 2 ;;
esac
