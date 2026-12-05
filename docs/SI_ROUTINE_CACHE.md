# SI routine cache (gateway)

**Canonical product + architecture doc:** sibling checkout **`relay-os/docs/SI_ROUTINE_CACHE.md`** (clevos).  
**OS MCP tool catalog:** **`relay-os/docs/SI_OS_MCP.md`** — proposed `POST /api/mcp/clevos-os` (agent and user share tools). This file is the gateway-facing stub.

## Gateway role

| Piece | Today | Target |
|-------|-------|--------|
| `RELAY_INFERENCE_CACHE=1` | Arms stub (`src/inference_cache.rs`) | Persist + HTTP for SI routine / inference cache; alias **`RELAY_SI_CACHE`** proposed |
| IRC mesh | Live HELLO / RESYNC / SYNC | Discovery + warm / invalidate signals for cache |
| Per-repo MCP | `POST /api/mcp/:repo` | Sibling **`/api/mcp/clevos-os`** for manage-my-OS tools + cache classify/lookup |
| Product language | — | **SI** in user-facing copy; never “AI” |

**Mainstream Relay rule:** when backends answer a **common** ask, cache it (node DB/store and/or git-distributed catalog) so the next HIT is immediate. Same edge HIT/MISS shape as Fastly’s **AI** Accelerator (external citation only). For OS asks, key as **routine template + variable slots** (paths/filenames may differ; scenario still HITs). Cached OS answers are **MCP tool plans**, not a private agent channel.

Enablement: `relay.env.example` · `RELAY_INFERENCE_CACHE=1`. Fleet bus: [`MESH_IRC.md`](MESH_IRC.md). Build milestones M0–M5: `relay-os/docs/SI_ROUTINE_CACHE.md`.
