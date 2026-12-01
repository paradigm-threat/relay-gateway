# Relay mesh chat (IRC-first)

Fleet chat uses **one Ergo IRC network** on the chat primary (**`pub1.relaygateway.net`**, TLS **`:6697`** + CertFP). Browsers never open IRC TCP; they use thin **HTTPS/WSS adapters** (park same-origin `/chat/*` → chat-edge, or the Clevertree room host).

**Current product UX:** Clevertree Chat room / dock (`clevertree-room.js`, park-native Clevertree overlay).  
**Legacy:** park-native `LiveChat` / `ChatApp` hosts that spoke `/chat/ws` directly — retired on Paradigm Threat; demoted elsewhere. Prefer Clevertree dock markers (`data-relay-park-native="fb-live-chat"` still mounts the Clevertree path on PT).

**Related:** [`MESH_IRC.md`](./MESH_IRC.md) (ops `#relay` / CertFP), [`RELAY_MESH_NETWORKING_PLAN.md`](./RELAY_MESH_NETWORKING_PLAN.md) (planes), clevertree-chat [`docs/irc-backbone.md`](../../../../clevertree-chat/docs/irc-backbone.md), fan-edits `ops/chat/README.md`.

## Planes (do not mix)

| Plane | SoT | Notes |
|-------|-----|--------|
| **Live chat** | Ergo PRIVMSG + **CHATHISTORY** | Durable room history |
| **Browser fan-out** | chat-edge `/chat/ws` (primary for park sites) | Adapter only; same Ergo underneath |
| **Search / hydrate read model** | `/chat/api/history` (edge SQLite cache) | Convenience API — not a second write path |
| **Git tips** | `git fetch` / catalog | IRC `#relay` SYNC only **signals** |
| **External mirrors** | Slack / Discord (optional) | Never authoritative |

## Master channel inventory (IaC)

Product/ops channels that must exist after rebuild live in **`relay-master/catalog/irc-channels.json`**. Per-repo defaults are `catalog/repos/<repo>.json` → `chat.default_channel`. Chat install seeds Ergo/chat-edge from that inventory (`fan-edits/ops/chat/scripts/ensure-irc-channels.sh`). Clevertree room `channel-policy.json` `product_hosts` / `website_default_channels` are refreshed from the catalog via `clevertree-chat/scripts/generate_channel_policy_from_catalog.py`.

## Channel organization

Short **repo prefixes** avoid collisions; sites may join any channel.

| Prefix | Catalog repo | Lobby | Pages | Movies / docs | Ops logs |
|--------|--------------|-------|-------|---------------|----------|
| `fb` | fan-edits | `#flashback` (legacy) / `#fb` | `#page-*` (legacy) / `#fb-page-*` | `#movie-*` / `#fb-movie-*` | `#logs-fb` |
| `ct` | clevertree-site | `#ct` | `#ct-page-*` | — | `#logs-ct` |
| `pt` | paradigm-threat-files | `#pt` | `#pt-page-*` | `#pt-doc-*` | `#logs-pt` |

**Fleet-wide (not per-repo):** `#relay` (mesh tip / agent notices), `#relay-stats` (light usage heartbeats), `#logs` (**warn/error journal only** — not INFO dumps). Durable Ergo history is chat channels (`#flashback`, `#movie-*`, `#pt`, …); ops channels are ephemeral relative to chat. Web traffic/debug stats live on `/api/status` `http` + `/api/rum`, not IRC.

Placeholder attrs (Clevertree host mount — not legacy mesh LiveChat UI):

```html
<div
  data-relay-park-native="fb-live-chat"
  data-channel="pt-general"
  data-prefix="pt"
  data-title="Open chat"
></div>
```

- `data-prefix` — short repo id (`fb` / `ct` / `pt`)
- `data-chat-origin` — optional absolute origin for `/chat/api` + WS (default: same-origin; park Caddy proxies `/chat/*` to the chat primary)

## Publishing hosts

Canonical Clevertree room sources: `clevertree-chat/fronts/room/`.  
Legacy park-native chat stubs (if still published): `relay-client-web/park-native/chat/` → `relay-web-assets/assets/chat/` via `scripts/publish-web-assets.sh` — treat as **legacy**, not the product room.

## Etymology

Relay echoes IRC: servers hop messages and heal after netsplits — the same mental model as tip mesh and multi-A edges. **Chat is the human/pubsub plane on Ergo**; Git tips remain authoritative for objects. HTTPS peer notify is a **legacy** control fallback when IRC mesh is off.

## Mobile and notifications

See clevertree-chat [`docs/mobile-and-notifications.md`](../../../../clevertree-chat/docs/mobile-and-notifications.md): connected = IRC via WSS; **no background IRC polling**; OS push (if ever) = sparse wake + deep link only.
