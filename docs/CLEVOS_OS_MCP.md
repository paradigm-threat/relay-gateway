# clevos OS MCP (`/api/mcp/clevos-os`)

**Milestone:** M1 — seed cache + MCP surface  
**Canonical catalog:** sibling `relay-os/docs/SI_OS_MCP.md` · cache plan `relay-os/docs/SI_ROUTINE_CACHE.md`

## Endpoint

| Method | Path | Purpose |
|--------|------|---------|
| `GET` | `/api/mcp/clevos-os?health=1` | Health (`mcpEnabled`, `toolCount`, `cacheArmed`, `seedCount`) |
| `POST` | `/api/mcp/clevos-os` | JSON-RPC: `initialize`, `tools/list`, `tools/call`, `ping` |
| `DELETE` | `/api/mcp/clevos-os` | Stateless session teardown (HTTP 204) |

Same Streamable HTTP shape as per-repo `POST /api/mcp/:repo`. Agent and user/console share this endpoint — no private host APIs.

## Seed cache

Fourteen demo OS routines ship embedded (`src/si_routine_seed.json`), loaded in-process at startup. `si_cache_lookup` HITs by **template_id** (not exact prompt text) and rebinds slots into the MCP tool plan.

Env (fleet arm, optional for local HIT demos):

- `RELAY_INFERENCE_CACHE=1`
- alias `RELAY_SI_CACHE=1`

## Tools (M1)

**SI spine:** `si_classify`, `si_cache_lookup`, `si_cache_put`, `si_cache_stats`  
**OS (read / stub):** `os_sys_status`, `os_apps_list`, `os_net_status`, `os_wifi_list`, `os_mesh_status`, `os_settings_open`, `os_receiver_leave`  
**OS (confirm-gated stubs — no real execute until M2):** `os_sys_shutdown`, `os_sys_restart`, `os_pkg_install`, `os_pkg_update`, `os_pkg_remove`, `os_wifi_connect`, `os_receiver_enter`

## Chat / console (M3)

Canonical console model: sibling **`relay-os/docs/CHAT.md`** (dual input + non-blocking).

Later Profile C Chat or console should:

1. Accept **both** command-line style and plain spoken natural language on one surface (product: **SI**, not “AI”)
2. `tools/call` → `si_classify` with the user ask (SI decides CLI vs NL / how to route)
3. On OS template → `si_cache_lookup`
4. On HIT → show plan; call named `os_*` tools (with `confirm: true` when required)
5. Same URL as ops clients: `http://127.0.0.1:<port>/api/mcp/clevos-os`
6. Stay **non-blocking**: do not treat the console as a wait-for-reply REPL — users may send more while prior classify/lookup/tool jobs run (queue / schedule / concurrent jobs)

Agent and user share this MCP endpoint only — no private host APIs.

Do **not** flip Profile D `HOME=yes` for this work.

## Smoke

```bash
# with gateway listening on :8080
node scripts/validate-clevos-os-mcp.mjs http://127.0.0.1:8080

# or curls — classify → lookup HIT
curl -sS 'http://127.0.0.1:8080/api/mcp/clevos-os?health=1'

curl -sS -X POST 'http://127.0.0.1:8080/api/mcp/clevos-os' \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"si_classify","arguments":{"ask":"Shut down"}}}'

curl -sS -X POST 'http://127.0.0.1:8080/api/mcp/clevos-os' \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"si_cache_lookup","arguments":{"template_id":"os.sys.shutdown","slots":{}}}}'

curl -sS -X POST 'http://127.0.0.1:8080/api/mcp/clevos-os' \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"si_classify","arguments":{"ask":"Install Firefox"}}}'
```
