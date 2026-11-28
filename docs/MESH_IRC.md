# Mesh IRC (optional Relay feature pack)

Treat Ergo + per-node **irc-agent** as a sidecar ops bus complementary to HTTP peer hooks and `relay-ops` probing.

Shared browser hosts + channel prefixes (`fb` / `ct` / `pt`, `#logs-*`): [`RELAY_CHAT.md`](RELAY_CHAT.md).

## Architecture

- **Ergo** stays external (Flashback: `fan-edits/ops/chat` on the chat primary). Do not embed a full IRCd in `relay-gateway`.
- **Topology:** single Ergo network. **`pub1.relaygateway.net`** runs Ergo + chat-edge + irc-agent. **`mesh1` / `mesh2`** are `--edge-only` (socat `:6667` → pub1, Caddy `/chat/*` → pub1). Set `CHAT_PRIMARY_FQDN` / `RELAY_CHAT_PRIMARY_FQDN=pub1.relaygateway.net`.
- Each fleet node runs **irc-agent** (nick = short hostname: `pub1` / `mesh1` / `mesh2`). Historical Rackspace nicks `iad1` / `ord1` / `hkg1` are retired for this fleet.
- **Trim policy:** journal mirror is **warn/error only** (`PRIORITY ≤ 4`) into `#logs`. Curated `/emit` info is allowed on `#relay` / `#relay-stats` (tip apply, heartbeats); info is **not** accepted into `#logs*`. Ergo durable history is for **chat**, not server INFO.
- **Web traffic + RUM** stay on HTTP: `/api/status` `http` (`http_stats.sqlite`) and `/api/rum` — not IRC.
- Tip sync authority remains **`POST /hooks/peer`**. Fleet health authority remains **`relay-ops` probe**.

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
# RELAY_OPS_IRC_HOST=flashbackrepository.org
# RELAY_OPS_IRC_PORT=6667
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
as *Replica ahead* and does not offer Sync. relay-ops reaches Ergo via `ssh -W 127.0.0.1:6667` (SASL account
`relay-ops`) and renders the same log in its **#relay Mesh Log** card.

## Non-goals

- Replacing Ergo with an in-binary IRCd
- Dumping access logs / visitor IPs into public channels
- Using IRC as the git mesh transport (IRC only *triggers*; objects move over `git://`)
