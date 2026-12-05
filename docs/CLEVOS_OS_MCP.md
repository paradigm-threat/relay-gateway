# clevos OS MCP (`/api/mcp/clevos-os`)

**Milestone:** **M6** + Phase **16 C1** — durable SI store + LAN + distro seed (14 demo + **7 git** = 21) + **built-in backends on miss**; MCP sole agent/user contract; `os_git_*` stubs.  
**Canonical catalog:** sibling `relay-os/docs/SI_OS_MCP.md` · cache plan `relay-os/docs/SI_ROUTINE_CACHE.md` · SI OS curation `relay-os/docs/SI_OS_CURATION.md` · seed `relay-os/si-cache/`

## Endpoint

| Method | Path | Purpose |
|--------|------|---------|
| `GET` | `/api/mcp/clevos-os?health=1` | Health (`mcpEnabled`, `toolCount`, `cacheArmed`, `seedCount`) |
| `POST` | `/api/mcp/clevos-os` | JSON-RPC: `initialize`, `tools/list`, `tools/call`, `ping` |
| `DELETE` | `/api/mcp/clevos-os` | Stateless session teardown (HTTP 204) |

Same Streamable HTTP shape as per-repo `POST /api/mcp/:repo`. Agent and user/console share this endpoint — no private host APIs.

### Peer HTTP (LAN plumbing — not for agents)

| Method | Path | Purpose |
|--------|------|---------|
| `GET` | `/api/si-cache` | Health + persist path + peer list |
| `GET` | `/api/si-cache/lookup?template_id=` | **Local-only** HIT/MISS (no recursive LAN) |
| `GET` | `/api/si-cache/entry?template_id=` | Raw entry (placeholders) for warm |
| `PUT` | `/api/si-cache/entry` | Accept fleet/distro put from a peer |

## Seed + durable cache

Twenty-one curated OS routines load at startup (`source: distro`, `privacy: distro`) — 14 manage-my-OS demo + **7** Phase 16 C1 `os.git.*`:

1. **`RELAY_SI_SEED_PATH`** if set  
2. Else `$RELAY_INSTALL_ROOT/si-cache/si_routine_seed.json` (appliance: `/opt/clevos/si-cache/…` from payload)  
3. Else embedded `src/si_routine_seed.json`  

Canonical OS-repo copy: **`relay-os/si-cache/si_routine_seed.json`** (also tip/`web/si-cache/`). Empty durable store still HITs the seed offline.

Env:

- `RELAY_INFERENCE_CACHE=1` / alias `RELAY_SI_CACHE=1` — fleet arm (LAN lookup + IRC warm on fleet put)
- `RELAY_SI_CACHE_PEERS` — comma/semicolon HTTP bases (`http://127.0.0.1:8089`)
- `RELAY_SI_CACHE_PATH` — override persist file (else `$RELAY_INSTALL_ROOT/state/si-routine-cache.json` or `~/.local/state/clevos/si-routine-cache.json`)
- `RELAY_SI_SEED_PATH` — override curated distro seed JSON (M5)
- `RELAY_SI_BACKEND=0` — disable backends on miss (default on)
- `RELAY_SI_BACKEND_URL` / `RELAY_SI_BACKEND_TOKEN` — optional hosted planner (ops)

Lookup order for `si_cache_lookup`: tip-local → LAN peers → **built-in backends** (put + HIT). HIT chip `source`: `local` \| `lan` \| `distro` \| `backend`. Opt out: `RELAY_SI_BACKEND=0`. Optional `RELAY_SI_BACKEND_URL` / `RELAY_SI_BACKEND_TOKEN` (ops only — no end-user API keys).

**Mesh-history prefer:** `si_mesh_history` / `GET /api/si-cache/mesh-history` returns recent fleet IRC events so Chat/console can answer from local mesh before remote backends. Clevertree `!question` probes local OS MCP first when reachable.

`si_cache_put` with `privacy: fleet|distro` requires `confirm: true`, persists, pushes to peers, and posts `SI_CACHE WARM` on IRC when connected. **`privacy: distro`** redacts home paths / emails before store/propagate; LAN (`fleet`) may stay richer.

## Confirm + execute (M2)

| Call | Result |
|------|--------|
| Destructive tool **without** `confirm: true` | `{ status: "confirm_required", executed: false }` — even after a cache HIT |
| Destructive tool **with** `confirm: true` | `{ executed: true, mode: "simulated"\|"host", … }` |

Default mode is **simulated** (safe for demos/tests — never powers off or runs apt). Set `RELAY_OS_MCP_REAL_EXEC=1` for host `shutdown` / `apt-get` / `nmcli` (appliance only).

## Tools

**SI spine:** `si_classify`, `si_cache_lookup`, `si_cache_put`, `si_cache_stats`  
**OS (read / stub):** `os_sys_status`, `os_apps_list`, `os_net_status`, `os_wifi_list`, `os_settings_open`, `os_receiver_leave`  
**OS (mesh):** `os_mesh_status` — live IRC connected/peers when hub is up  
**OS (confirm-gated execute — M2):** `os_sys_shutdown`, `os_sys_restart`, `os_pkg_install`, `os_pkg_update`, `os_pkg_remove`, `os_wifi_connect`, `os_fs_delete`, `os_fs_move`  
**OS (read stub — M6):** `os_net_port_owner`  
**OS (mild confirm):** `os_receiver_enter`  
**OS git (C1 stubs):** `os_git_status`, `os_git_log`, `os_git_diff`, `os_git_branch_list` (read); `os_git_add`, `os_git_commit`, `os_git_stash`, `os_git_branch_create`, `os_git_branch_checkout` (mild confirm)  
**C2 (deferred):** `si_curation_get_rules`, `si_curation_put_rules`, `si_curation_run_once`

## Chat / console (M3)

Canonical console model: sibling **`relay-os/docs/CHAT.md`** (dual input + non-blocking).

Profile C `/chat/` / `/si-chat/` ships a local **SI console** strip (`relay-os` `/assets/clevos-si-console.js`) that:

1. Accepts **both** command-line style and plain spoken natural language (product: **SI**, not “AI”)
2. `tools/call` → `si_classify` with the user ask
3. On OS template → `si_cache_lookup`
4. On HIT → shows plan + truthful `SI cache: local|lan|distro` chip; destructive steps need an explicit Confirm click (`confirm: true`)
5. Same URL as ops clients: `http://127.0.0.1:<port>/api/mcp/clevos-os` (override `?mcp=` / `localStorage.clevosMcpBase`)
6. Stays **non-blocking**: jobs run concurrently; input never waits for a reply

Clevertree Chat iframe remains the cloud SI surface. Agent and user share this MCP endpoint only — no private host APIs.

Do **not** flip Profile D `HOME=yes` for this work.

## Smoke

```bash
# Dev/fleet default :8080 (run-debug / RELAY_HTTP_PORT). Appliance image: :8088
# (relay-os systemd RELAY_BIND=127.0.0.1:8088); console UI defaults to :8088.
GW="${GW:-http://127.0.0.1:8080}"
node scripts/validate-clevos-os-mcp.mjs "$GW"

# seed + store health (M5: seedOrigin / seedPath)
curl -sS "$GW/api/si-cache"
curl -sS "$GW/api/mcp/clevos-os?health=1"

# peer LAN put → HIT (two gateways; B has RELAY_SI_CACHE_PEERS=http://A:port)
curl -sS -X POST "$GW/api/mcp/clevos-os" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"si_classify","arguments":{"ask":"Shut down"}}}'

curl -sS -X POST "$GW/api/mcp/clevos-os" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"si_cache_lookup","arguments":{"template_id":"os.sys.shutdown","slots":{}}}}'
```
