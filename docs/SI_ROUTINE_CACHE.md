# SI routine cache (gateway)

**Canonical product + architecture doc:** sibling checkout **`relay-os/docs/SI_ROUTINE_CACHE.md`** (clevos).  
**OS MCP tool catalog:** **`relay-os/docs/SI_OS_MCP.md`** · gateway runtime: [`CLEVOS_OS_MCP.md`](CLEVOS_OS_MCP.md).

## Gateway role

| Piece | Today (M1) | Later |
|-------|------------|-------|
| `RELAY_INFERENCE_CACHE=1` / `RELAY_SI_CACHE=1` | Arms fleet flag; seed always loaded | Persist + LAN HTTP (M4) |
| In-process seed | 14 demo routines (`src/si_routine_seed.json`) | Distro promotion (M5) |
| OS MCP | **`POST /api/mcp/clevos-os`** — `si_*` + confirm-gated `os_*` (M2 simulated execute) | Chat prefer cache (M3); LAN persist (M4) |
| IRC mesh | Live HELLO / RESYNC / SYNC | Warm / invalidate signals for cache |
| Per-repo MCP | `POST /api/mcp/:repo` | Unchanged sibling |

**Mainstream Relay rule:** when backends answer a **common** ask, cache it (node DB/store and/or git-distributed catalog) so the next HIT is immediate. Same edge HIT/MISS shape as Fastly’s **AI** Accelerator (external citation only). For OS asks, key as **routine template + variable slots** (paths/filenames may differ; scenario still HITs). Cached OS answers are **MCP tool plans**, not a private agent channel.

**Console:** dual input (CLI-style + natural language; **SI** classifies → cache/backends) and **non-blocking** concurrent jobs — not a REPL. Product language **SI**, never “AI.” See `relay-os/docs/CHAT.md`.

Enablement: `relay.env.example` · `RELAY_INFERENCE_CACHE=1` (alias `RELAY_SI_CACHE`). Fleet bus: [`MESH_IRC.md`](MESH_IRC.md). Smoke: `node scripts/validate-clevos-os-mcp.mjs`. Build milestones M0–M5: `relay-os/docs/SI_ROUTINE_CACHE.md`.
