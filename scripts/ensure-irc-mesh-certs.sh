#!/usr/bin/env bash
# Provision Ergo TLS (:6697) + per-node CertFP client keys. No tunnels.
#
#   scripts/ensure-irc-mesh-certs.sh           # apply
#   scripts/ensure-irc-mesh-certs.sh --status
#
# Server TLS: copy Caddy LE material for pub1 into /opt/relay/chat/ergo/tls/
# Client certs: ECDSA P-256 under /opt/relay/irc-certs/<account>/ (relay-ops: ~/.config/relay-ops/irc-certs/)
# Registers fingerprints via NS CERT ADD after SASL login on TLS.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
FLEET_JSON="${RELAY_FLEET_JSON:-$REPO/ops/fleet.json}"
SECRETS="${RELAY_IRC_SECRETS:-$HOME/.config/relay-ops/irc-mesh-secrets.json}"
SSH_KEY="${RELAY_SSH_KEY:-$HOME/.ssh/id_ed25519_relay_gateway}"
PUB_FQDN="${RELAY_PUBLISH_FQDN:-pub1.relaygateway.net}"
MODE="${1:-apply}"

SSH=(ssh -i "$SSH_KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new)
SCP=(scp -i "$SSH_KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=15)

mapfile -t NODES < <(python3 - "$FLEET_JSON" <<'PY'
import json, sys
for n in json.load(open(sys.argv[1]))["nodes"]:
    print(n["fqdn"], n.get("sshUser", "root"))
PY
)

short() { echo "${1%%.*}"; }

gen_client_cert() {
  local dir="$1" cn="$2"
  mkdir -p "$dir"
  chmod 700 "$dir"
  if [[ -f "$dir/client.key" && -f "$dir/client.crt" ]]; then
    return 0
  fi
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout "$dir/client.key" -out "$dir/client.csr" -subj "/CN=$cn" >/dev/null 2>&1
  openssl x509 -req -in "$dir/client.csr" -signkey "$dir/client.key" \
    -out "$dir/client.crt" -days 825 >/dev/null 2>&1
  rm -f "$dir/client.csr"
  chmod 600 "$dir/client.key" "$dir/client.crt"
}

certfp_sha512() {
  openssl x509 -in "$1" -outform DER 2>/dev/null | openssl dgst -sha512 -hex | awk '{print $NF}'
}

status() {
  echo "== pub1 Ergo TLS"
  "${SSH[@]}" "root@$PUB_FQDN" 'ss -ltn | grep -E ":6697|:6667" || true; ls -la /opt/relay/chat/ergo/tls 2>/dev/null || echo "tls dir missing"'
  for entry in "${NODES[@]}"; do
    read -r fqdn user <<<"$entry"
    local acct; acct="$(short "$fqdn")"
    echo "== $fqdn ($acct)"
    "${SSH[@]}" "$user@$fqdn" "ls -la /opt/relay/irc-certs/$acct 2>/dev/null || echo 'no client certs'; grep -E 'RELAY_IRC_TLS|RELAY_IRC_MESH_ADDR|CLIENT' /opt/relay/irc-mesh.env 2>/dev/null || true"
  done
  echo "== relay-ops local"
  ls -la "$HOME/.config/relay-ops/irc-certs/relay-ops" 2>/dev/null || echo "no local relay-ops cert"
}

apply_server_tls() {
  echo "== install Ergo server TLS (pub1 Caddy cert → ergo/tls)"
  "${SSH[@]}" "root@$PUB_FQDN" bash -s <<'REMOTE'
set -euo pipefail
CADDY_DIR=/var/lib/caddy/.local/share/caddy/certificates/acme-v02.api.letsencrypt.org-directory/pub1.relaygateway.net
DEST=/opt/relay/chat/ergo/tls
mkdir -p "$DEST"
install -m 644 "$CADDY_DIR/pub1.relaygateway.net.crt" "$DEST/fullchain.pem"
install -m 640 "$CADDY_DIR/pub1.relaygateway.net.key" "$DEST/privkey.pem"
chown -R relay-chat:relay-chat "$DEST"
chmod 750 "$DEST"
# Restrict plaintext to loopback if still bound publicly
python3 - <<'PY'
from pathlib import Path
p = Path("/opt/relay/chat/ergo/ircd.yaml")
text = p.read_text()
needle = '''    listeners:
        # Hub + mesh socat → pub1:6667 (firewall: allow fleet peers; loopback included)
        "0.0.0.0:6667":
        "127.0.0.1:8097":
            websocket: true'''
repl = '''    listeners:
        # Local plaintext for chat-edge / logger on pub1 only (not fleet).
        "127.0.0.1:6667":
        # Fleet mesh + relay-ops: direct TLS IRC (CertFP + SASL). No socat / SSH tunnels.
        "0.0.0.0:6697":
            tls:
                cert: tls/fullchain.pem
                key: tls/privkey.pem
        "127.0.0.1:8097":
            websocket: true'''
if needle in text:
    text = text.replace(needle, repl)
    p.write_text(text)
    print("ircd.yaml listeners patched")
elif '"0.0.0.0:6697"' in text:
    print("ircd.yaml already has 6697")
else:
    # try simpler replace of public 6667
    if '"0.0.0.0:6667":' in text and '"0.0.0.0:6697"' not in text:
        text = text.replace('"0.0.0.0:6667":', '''"127.0.0.1:6667":
        "0.0.0.0:6697":
            tls:
                cert: tls/fullchain.pem
                key: tls/privkey.pem''', 1)
        p.write_text(text)
        print("ircd.yaml listeners patched (simple)")
    else:
        print("WARN: could not auto-patch listeners; check manually")
PY
systemctl restart flashback-ergo || systemctl restart ergo || true
sleep 2
ss -ltn | grep -E ':6697|:6667' || true
REMOTE
}

register_certfp() {
  local account="$1" password="$2" crt="$3"
  local fp; fp="$(certfp_sha512 "$crt")"
  echo "  certfp $account = $fp"
  # Connect with TLS+client cert+SASL and NS CERT ADD (python ssl)
  python3 - "$PUB_FQDN" "$account" "$password" "$crt" "${crt%.crt}.key" "$fp" <<'PY'
import base64, ssl, socket, sys, time
host, account, password, crt, key, fp = sys.argv[1:7]
ctx = ssl.create_default_context()
ctx.load_cert_chain(crt, keyfile=key)
raw = socket.create_connection((host, 6697), timeout=20)
sock = ctx.wrap_socket(raw, server_hostname=host)
def send(line):
    sock.sendall((line + "\r\n").encode())
def recv_until(pred, timeout=20):
    buf = b""
    end = time.time() + timeout
    while time.time() < end:
        sock.settimeout(max(0.2, end - time.time()))
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            continue
        if not chunk:
            break
        buf += chunk
        text = buf.decode("utf-8", "replace")
        for line in text.split("\n"):
            line = line.rstrip("\r")
            if pred(line):
                return text
    return buf.decode("utf-8", "replace")
plain = base64.b64encode(f"\0{account}\0{password}".encode()).decode()
send("CAP LS 302")
send(f"NICK {account}")
send(f"USER {account} 0 * :certfp register")
text = recv_until(lambda l: " CAP " in l and " LS " in l)
caps = []
for line in text.splitlines():
    if " CAP " in line and " LS " in line:
        caps = line.split(":", 1)[-1].split()
req = [c for c in ("sasl", "account-tag") if any(x.split("=")[0] == c for x in caps)]
send("CAP REQ :" + " ".join(req or ["sasl"]))
recv_until(lambda l: " CAP " in l and " ACK " in l)
send("AUTHENTICATE PLAIN")
recv_until(lambda l: l.endswith(" AUTHENTICATE +") or " AUTHENTICATE +" in l)
send("AUTHENTICATE " + plain)
recv_until(lambda l: " 903 " in l or " 900 " in l)
send("CAP END")
recv_until(lambda l: " 001 " in l)
send(f"NS CERT ADD {fp}")
time.sleep(1)
send("QUIT :done")
sock.close()
print("registered", account)
PY
}

apply() {
  [[ -f "$SECRETS" ]] || { echo "missing $SECRETS — run ensure-irc-mesh-accounts.sh first" >&2; exit 1; }
  apply_server_tls

  local tmp; tmp="$(mktemp -d)"
  trap 'rm -rf "${tmp:-}"' EXIT

  echo "== generate + distribute client certs"
  for entry in "${NODES[@]}"; do
    read -r fqdn user <<<"$entry"
    local acct; acct="$(short "$fqdn")"
    gen_client_cert "$tmp/$acct" "$acct"
    "${SSH[@]}" "$user@$fqdn" "mkdir -p /opt/relay/irc-certs/$acct && chmod 700 /opt/relay/irc-certs /opt/relay/irc-certs/$acct"
    "${SCP[@]}" "$tmp/$acct/client.crt" "$tmp/$acct/client.key" "$user@$fqdn:/opt/relay/irc-certs/$acct/"
    "${SSH[@]}" "$user@$fqdn" "chmod 600 /opt/relay/irc-certs/$acct/client.key /opt/relay/irc-certs/$acct/client.crt; chown -R relay:relay /opt/relay/irc-certs 2>/dev/null || true"
    # env drop-in for TLS mesh
    local pass; pass="$(python3 -c "import json;print(json.load(open('$SECRETS'))['$acct'])")"
    "${SSH[@]}" "$user@$fqdn" bash -s <<REMOTE
set -euo pipefail
umask 077
ENV=/opt/relay/irc-mesh.env
touch "\$ENV"
grep -q '^RELAY_IRC_TLS=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_TLS=.*|RELAY_IRC_TLS=1|' "\$ENV" || echo 'RELAY_IRC_TLS=1' >> "\$ENV"
grep -q '^RELAY_IRC_MESH_ADDR=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_MESH_ADDR=.*|RELAY_IRC_MESH_ADDR=$PUB_FQDN:6697|' "\$ENV" || echo "RELAY_IRC_MESH_ADDR=$PUB_FQDN:6697" >> "\$ENV"
grep -q '^RELAY_IRC_CLIENT_CERT=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_CLIENT_CERT=.*|RELAY_IRC_CLIENT_CERT=/opt/relay/irc-certs/$acct/client.crt|' "\$ENV" || echo "RELAY_IRC_CLIENT_CERT=/opt/relay/irc-certs/$acct/client.crt" >> "\$ENV"
grep -q '^RELAY_IRC_CLIENT_KEY=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_CLIENT_KEY=.*|RELAY_IRC_CLIENT_KEY=/opt/relay/irc-certs/$acct/client.key|' "\$ENV" || echo "RELAY_IRC_CLIENT_KEY=/opt/relay/irc-certs/$acct/client.key" >> "\$ENV"
# irc-agent
grep -q '^RELAY_IRC_HOST=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_HOST=.*|RELAY_IRC_HOST=$PUB_FQDN|' "\$ENV" || echo "RELAY_IRC_HOST=$PUB_FQDN" >> "\$ENV"
grep -q '^RELAY_IRC_PORT=' "\$ENV" 2>/dev/null && sed -i 's|^RELAY_IRC_PORT=.*|RELAY_IRC_PORT=6697|' "\$ENV" || echo "RELAY_IRC_PORT=6697" >> "\$ENV"
grep -q '^RELAY_IRC_TLS=' "\$ENV" || echo 'RELAY_IRC_TLS=1' >> "\$ENV"
chown root:relay "\$ENV" 2>/dev/null || true
chmod 640 "\$ENV"
REMOTE
    register_certfp "$acct" "$pass" "$tmp/$acct/client.crt" || echo "WARN: certfp register failed for $acct"
  done

  echo "== relay-ops local cert"
  gen_client_cert "$HOME/.config/relay-ops/irc-certs/relay-ops" "relay-ops"
  local ops_pass; ops_pass="$(python3 -c "import json;print(json.load(open('$SECRETS'))['relay-ops'])")"
  register_certfp "relay-ops" "$ops_pass" "$HOME/.config/relay-ops/irc-certs/relay-ops/client.crt" || echo "WARN: certfp register failed for relay-ops"
  local irc_env="$HOME/.config/relay-ops/irc.env"
  umask 077
  touch "$irc_env"
  grep -q '^RELAY_OPS_IRC_HOST=' "$irc_env" 2>/dev/null && sed -i "s|^RELAY_OPS_IRC_HOST=.*|RELAY_OPS_IRC_HOST=$PUB_FQDN|" "$irc_env" || echo "RELAY_OPS_IRC_HOST=$PUB_FQDN" >> "$irc_env"
  grep -q '^RELAY_OPS_IRC_PORT=' "$irc_env" 2>/dev/null && sed -i 's|^RELAY_OPS_IRC_PORT=.*|RELAY_OPS_IRC_PORT=6697|' "$irc_env" || echo 'RELAY_OPS_IRC_PORT=6697' >> "$irc_env"
  grep -q '^RELAY_OPS_IRC_TLS=' "$irc_env" 2>/dev/null && sed -i 's|^RELAY_OPS_IRC_TLS=.*|RELAY_OPS_IRC_TLS=1|' "$irc_env" || echo 'RELAY_OPS_IRC_TLS=1' >> "$irc_env"
  grep -q '^RELAY_OPS_IRC_CLIENT_CERT=' "$irc_env" 2>/dev/null && sed -i "s|^RELAY_OPS_IRC_CLIENT_CERT=.*|RELAY_OPS_IRC_CLIENT_CERT=$HOME/.config/relay-ops/irc-certs/relay-ops/client.crt|" "$irc_env" || echo "RELAY_OPS_IRC_CLIENT_CERT=$HOME/.config/relay-ops/irc-certs/relay-ops/client.crt" >> "$irc_env"
  grep -q '^RELAY_OPS_IRC_CLIENT_KEY=' "$irc_env" 2>/dev/null && sed -i "s|^RELAY_OPS_IRC_CLIENT_KEY=.*|RELAY_OPS_IRC_CLIENT_KEY=$HOME/.config/relay-ops/irc-certs/relay-ops/client.key|" "$irc_env" || echo "RELAY_OPS_IRC_CLIENT_KEY=$HOME/.config/relay-ops/irc-certs/relay-ops/client.key" >> "$irc_env"
  grep -q '^RELAY_OPS_IRC_TLS_SERVER_NAME=' "$irc_env" 2>/dev/null && sed -i "s|^RELAY_OPS_IRC_TLS_SERVER_NAME=.*|RELAY_OPS_IRC_TLS_SERVER_NAME=$PUB_FQDN|" "$irc_env" || echo "RELAY_OPS_IRC_TLS_SERVER_NAME=$PUB_FQDN" >> "$irc_env"
  chmod 600 "$irc_env"
  echo "done"
}

case "$MODE" in
  --status|status) status ;;
  --apply|apply|"") apply ;;
  *) echo "usage: $0 [--apply|--status]" >&2; exit 2 ;;
esac
