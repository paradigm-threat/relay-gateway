# Mesh IRC (Relay feature pack)

Ergo + per-node **irc-agent** are the preferred **control-plane signal bus**. HTTP **`POST /hooks/peer`** remains a **legacy fallback** when `RELAY_IRC_MESH` is off. Product chat rooms share the same Ergo network (separate channels); see [`RELAY_CHAT.md`](RELAY_CHAT.md).

**Server roles:** publisher = Ergo hub; light mesh = `--edge-only` → hub. Product doc: [`../../relay-os/docs/PROFILE_GATEWAY.md`](../../relay-os/docs/PROFILE_GATEWAY.md) · ports: [`../../relay-os/docs/SERVER_PORTS.md`](../../relay-os/docs/SERVER_PORTS.md).

## Architecture

- **Ergo** stays external (Flashback: `fan-edits/ops/chat` on the chat primary). Do not embed a full IRCd in `relay-gateway`.
- **Topology:** single Ergo network. **`pub1.relaygateway.net`** runs Ergo + chat-edge + irc-agent. **`mesh1` / `mesh2`** are `--edge-only` (Caddy `/chat/*` → pub1). Fleet IRC is **direct TLS to `pub1:6697` with CertFP** (no socat / SSH tunnels). Set `CHAT_PRIMARY_FQDN` / `RELAY_CHAT_PRIMARY_FQDN=pub1.relaygateway.net`.
- Each fleet node runs **irc-agent** (nick = short hostname: `pub1` / `mesh1` / `mesh2`). Historical Rackspace nicks `iad1` / `ord1` / `hkg1` are retired for this fleet.
- **Trim policy:** journal mirror is **warn/error only** (`PRIORITY ≤ 4`) into `#logs`. Curated `/emit` info is allowed on `#relay` / `#relay-stats` (tip apply, heartbeats); info is **not** accepted into `#logs*`. Ergo durable history is for **chat**, not server INFO.
- **Web traffic + RUM** stay on HTTP: `/api/status` `http` (`http_stats.sqlite`) and `/api/rum` — not IRC.
- **Tip sync signals:** preferred **`RELAY_IRC_MESH=1`** (`#relay` SYNC). Legacy **`POST /hooks/peer`** when IRC mesh is disabled. Fleet health authority remains **`relay-ops` probe**. Git objects still move over `git://` / `git fetch` only.

## Enable on gateway nodes

```bash
# systemd drop-in or relay.env
RELAY_IRC_EVENTS=1
RELAY_MESH_EVENT_CHANNEL=#relay
# optional override:
# RELAY_IRC_EMIT_URL=http://127.0.0.1:8099/emit
```

When set, the gateway POSTs tip apply / mesh validation / park rewrite lines to the local agent emit API. Install the agent via the site `ops/chat/install.sh` (primary or `--edge-only`).

## Enable brain → IRC bridge (laptop)

```bash
RELAY_OPS_IRC=1
# RELAY_OPS_IRC_HOST=pub1.relaygateway.net
# RELAY_OPS_IRC_PORT=6697
# RELAY_OPS_IRC_TLS=1
# RELAY_OPS_IRC_CLIENT_CERT=.../relay-ops/client.crt
# RELAY_OPS_IRC_CLIENT_KEY=.../relay-ops/client.key
# RELAY_OPS_IRC_CHANNELS=#relay,#logs
relay-ops brain serve   # or relay-brain
```

The brain joins as nick `RelayOps`, appends channel traffic into the JSONL feed, and accepts safe bot commands that hit the same `/chat` allowlist as CLI:

| IRC | Brain |
| --- | ----- |
| `!status` | overall brain status |
| `!status pub1` | last classification for that node |
| `!pause` / `!resume` / `!blocked` | same as `relay-ops brain say` |

UI **Brain** panel shows `IRC bus: up` when the subscriber is registered.

## IRC-driven catalog sync (`#relay`)

`#relay` is the single fleet log **and** the sync trigger. It is a registered, `+i` channel; only accounts
`pub1`, `mesh1`, `mesh2`, `relay-ops` (see `scripts/ensure-irc-mesh-accounts.sh`) can join. Trust is the
server-stamped `account` tag, never the message text.

| Line | Sender | Meaning |
| ---- | ------ | ------- |
| `SYNC repo= branch= sha= prev= origin= seq=` | publisher (account == origin short name) | new tip; replicas fetch over `git://` (ff-only) |
| `ACK` / `INDEX` / `ERR reason=` | replica | fetched / indexed / failed (`non_ff_replica_ahead`, `diverged`, `fetch_failed`, ...) |
| `MANIFEST origin= seq= part=i/n tips=` | publisher, every 5 min | drift detection / catch-up |
| `HELLO` / `RESYNC node=` | any / relay-ops | presence; ask the publisher for a manifest |

Env (`/opt/relay/relay.env`): `RELAY_IRC_MESH=1`, `RELAY_INTERNAL_URL=http://127.0.0.1:8080`,
`RELAY_ALLOW_REMOTE_PEER_HOOK=0`. Credentials come from `/opt/relay/irc-mesh.env` (gateway drop-in
`20-irc-mesh.conf`). `/hooks/peer`, `/internal/irc/sync`, `/internal/irc/status` are loopback-only.
Replicas never rewind: a replica ahead of the publisher reports `non_ff_replica_ahead`; relay-ops shows it
as *Replica ahead* and does not offer Sync. relay-ops reaches Ergo over **direct TLS IRC** (`pub1:6697`, CertFP client cert + SASL account
`relay-ops`) — no SSH tunnels / socat. Same log in the **#relay Mesh Log** card.

Fleet mesh clients (`RELAY_IRC_TLS=1`, `RELAY_IRC_MESH_ADDR=pub1.relaygateway.net:6697`,
`RELAY_IRC_CLIENT_CERT` / `RELAY_IRC_CLIENT_KEY`) use the same path. Provision with
`scripts/ensure-irc-mesh-certs.sh`. Plaintext IRC stays on `127.0.0.1:6667` for local chat-edge only.

## Mail inbox over IRC DM

relay-ops (same CertFP/SASL session as the `#relay` mesh log) can also act as a **private mail bot**:

- **Push:** new Maildir messages → `PRIVMSG` to the allowlisted SASL account (`RELAY_OPS_MAIL_IRC_*`).
- **Pull:** that account DMs `relay-ops` with `!mail list` / `latest` / `read` / `mark` / `markall`.
- **Not** for `#relay` or `#logs` (ops noise + leak risk). Authorize by **account tag**, not nick.

**Fleet UI surface:** Chat panel embeds Clevertree visitor IRC (`Direct @relay-ops` for mail; `#logs` / `#staff` / `#relay` / `#alerts` for ops). Operator Identity must be SASL **`clevertree`**. Human DMs use visitor_irc sessions on the chat host; the SI bridge stays ingest/system only.

See [`MAIL_INBOUND.md`](./MAIL_INBOUND.md) § IRC DM and § Fleet UI Chat embed.

## Non-goals

- Replacing Ergo with an in-binary IRCd
- Dumping access logs / visitor IPs into public channels
- Using IRC as the git mesh transport (IRC only *triggers*; objects move over `git://`)

## clevos / LAN defaults (Phase 10)

For home/LAN server profiles, `relay-os/scripts/enable-fleet-mesh.sh` writes `RELAY_IRC_MESH=1`, channel `#relay`, local `RELAY_IRC_MESH_ADDR=127.0.0.1:6667`, and `RELAY_INFERENCE_CACHE=1` / `RELAY_SI_CACHE=1` (SI fleet arm + durable store). Optional `RELAY_SI_CACHE_PEERS` lists peer HTTP bases. Gateway also accepts aliases `RELAY_IRC_ENABLED` and `RELAY_FLEET_CHANNEL`. Credentials still come from `RELAY_IRC_ACCOUNT` / `RELAY_IRC_PASSWORD` (or `/opt/relay/irc-mesh.env`).
