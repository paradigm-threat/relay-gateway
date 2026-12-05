# SI routine cache (gateway)

**Canonical product + architecture doc:** sibling checkout **`relay-os/docs/SI_ROUTINE_CACHE.md`** (clevos).  
**OS MCP tool catalog:** **`relay-os/docs/SI_OS_MCP.md`** · gateway runtime: [`CLEVOS_OS_MCP.md`](CLEVOS_OS_MCP.md).

## Gateway role

| Piece | Today (M6) | Later |
|-------|------------|-------|
| `RELAY_INFERENCE_CACHE=1` / `RELAY_SI_CACHE=1` | Fleet arm; enables LAN lookup + IRC warm on fleet put | — |
| Durable store | Disk JSON (`RELAY_SI_CACHE_PATH` or install-root / XDG state) | — |
| Distro seed | `RELAY_SI_SEED_PATH` / tip / `/opt/clevos/si-cache/` / embed | Auto user-traffic promotion (still curated-only) |
| Peer HTTP | `GET/PUT /api/si-cache/*` (LAN plumbing) | Auth / mDNS peer list |
| OS MCP | **`POST /api/mcp/clevos-os`** — sole agent/user contract + backends on miss | Hosted provider expansion |
| IRC mesh | `SI_CACHE WARM` / `INVALIDATE` | Richer invalidation |
| Per-repo MCP | `POST /api/mcp/:repo` | Unchanged sibling |

**Mainstream Relay rule:** when backends answer a **common** ask, cache it (node DB/store and/or git-distributed catalog) so the next HIT is immediate. Same edge HIT/MISS shape as Fastly’s **AI** Accelerator (external citation only). For OS asks, key as **routine template + variable slots** (paths/filenames may differ; scenario still HITs). Cached OS answers are **MCP tool plans**, not a private agent channel.

**Lookup order:** tip-local (seed + puts) → LAN peers (`RELAY_SI_CACHE_PEERS`) → **built-in backends** (local planner / optional `RELAY_SI_BACKEND_URL`) → auto put → HIT. HIT `source`: `local` \| `lan` \| `distro` \| `backend`.

**Console:** dual input (CLI-style + natural language; **SI** classifies → cache/backends) and **non-blocking** concurrent jobs — not a REPL. Product language **SI**, never “AI.” See `relay-os/docs/CHAT.md`.

Enablement: `relay.env.example` · `RELAY_INFERENCE_CACHE=1` (alias `RELAY_SI_CACHE`) · `RELAY_SI_CACHE_PEERS=http://peer:8080` · `RELAY_SI_SEED_PATH` (M5) · backends default-on (`RELAY_SI_BACKEND=0` to disable; optional `RELAY_SI_BACKEND_URL`). Fleet bus: [`MESH_IRC.md`](MESH_IRC.md). Smoke: `node scripts/validate-clevos-os-mcp.mjs`. Build milestones M0–M6: `relay-os/docs/SI_ROUTINE_CACHE.md`.
