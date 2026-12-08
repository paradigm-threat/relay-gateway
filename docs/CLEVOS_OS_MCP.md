# clevos OS MCP (`/api/mcp/clevos-os`)

**Milestone:** **M6** + Phase **16 C1/C2-MCP** + **twofold console** (Cache A `si_curate_topics` / outbox / overlay / jobs; Cache B OS plans; `si_curation_*` daily default).  
**Canonical docs:** `clevos/docs/SI_OS_MCP.md` · `SI_TWOFOLD_CACHE.md` · `SI_ROUTINE_CACHE.md` · `SI_OS_CURATION.md` · `SI_ONBOARD_STOPGAP.md` · seed `clevos/si-cache/` (**24** routines) · state `src/si_console_state.rs` (`RELAY_SI_CONSOLE_STATE_PATH`)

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

**Twenty-four** curated OS routines load at startup (`source: distro`, `privacy: distro`) — 14 manage-my-OS demo + **7** `os.git.*` + **Finder** `os.fs.find` + **2** `os.curation.*`:

1. **`RELAY_SI_SEED_PATH`** if set  
2. Else `$RELAY_INSTALL_ROOT/si-cache/si_routine_seed.json` (appliance: `/opt/clevos/si-cache/…`)  
3. Else embedded `src/si_routine_seed.json`  

Canonical OS-repo copy: **`clevos/si-cache/si_routine_seed.json`**. Empty durable store still HITs the seed offline.

Env:

- `RELAY_INFERENCE_CACHE=1` / alias `RELAY_SI_CACHE=1` — fleet arm (LAN lookup + IRC warm on fleet put)
- `RELAY_SI_CACHE_PEERS` — comma/semicolon HTTP bases
- `RELAY_SI_CACHE_PATH` — override Cache B persist file
- `RELAY_SI_CONSOLE_STATE_PATH` — override twofold console state (outbox / overlay / jobs / curation rules)
- `RELAY_SI_SEED_PATH` — override curated distro seed JSON
- `RELAY_SI_CURATION_REPO` / `CLEVOS_SHELL_OVERLAY` — primary shell-overlay git root (default `~/.clevos/shell`); Desktop uses `CLEVOS_DESKTOP` / `~/Desktop` via `path_allow`
- `RELAY_SI_CURATION_REAL_GIT=0` — stub `os_git_*` even for the overlay (default: real git for overlay)
- `RELAY_SI_CURATION_SCHEDULER=0` — disable C3b daily/idle background tick (default on)
- `RELAY_SI_BACKEND=0` — disable backends on miss (default on)
- `RELAY_SI_BACKEND_URL` / `RELAY_SI_BACKEND_TOKEN` — optional hosted planner (ops)

Lookup order for `si_cache_lookup`: tip-local → LAN peers → **built-in backends** (put + HIT). HIT chip `source`: `local` \| `lan` \| `distro` \| `backend`.

## Confirm + execute (M2)

| Call | Result |
|------|--------|
| Destructive tool **without** `confirm: true` | `{ status: "confirm_required", executed: false }` — even after a cache HIT |
| Destructive tool **with** `confirm: true` | `{ executed: true, mode: "simulated"\|"host", … }` |

Default mode is **simulated**. Set `RELAY_OS_MCP_REAL_EXEC=1` for host `shutdown` / `apt-get` / `nmcli` / real git (appliance only).

## Tools

**SI spine (Cache B):** `si_classify`, `si_cache_lookup`, `si_cache_put`, `si_cache_stats`, `si_mesh_history`  
**Twofold Console (Cache A + jobs):** `si_outbox_append`, `si_outbox_delta`, `si_outbox_ack`, `si_curate_topics`, `si_overlay_get`, `si_jobs_list`, `si_job_plan`, `si_job_approve`, `si_job_cancel`, `si_topic_reassign`, `si_panel_snapshot`  
**File-history curation (C2 MCP + C3 dual-root):** `si_curation_get_rules`, `si_curation_put_rules`, `si_curation_run_once` (default cadence **daily**; default `path_allow` shell + Desktop; skips non-git Desktop; shell root via `CLEVOS_SHELL_OVERLAY` / `RELAY_SI_CURATION_REPO`)  
**OS (read / stub):** `os_sys_status`, `os_apps_list`, `os_net_status`, `os_wifi_list`, `os_settings_open`, `os_receiver_leave`, `os_fs_find`, `os_net_port_owner`  
**OS (mesh):** `os_mesh_status`  
**OS (confirm-gated):** `os_sys_shutdown`, `os_sys_restart`, `os_pkg_install`, `os_pkg_update`, `os_pkg_remove`, `os_wifi_connect`, `os_fs_delete`, `os_fs_move`  
**OS (mild confirm):** `os_receiver_enter`  
**OS git (C1 stubs):** `os_git_status`, `os_git_log`, `os_git_diff`, `os_git_branch_list`; `os_git_add`, `os_git_commit`, `os_git_stash`, `os_git_branch_create`, `os_git_branch_checkout`

## Chat / console

Canonical model: **`clevos/docs/CHAT.md`** + **`SI_TWOFOLD_CACHE.md`**.

Profile C Console:

1. Compose (CLI or NL) auto-tags `[[t:N]]` when filtered  
2. `clevos:console-send` → outbox → `si_curate_topics` → jobs / `si_job_plan`  
3. Live SI panel (`si_panel_snapshot` / `{{widget:si.jobs}}`) — Approve / Cancel / Details  
4. Destructive + topic switch + curation run require `confirm: true`  
5. Non-blocking; Unorganized (id 6) tracks non-OS asks  

Do **not** flip Profile D `HOME=yes` for this work.

## Smoke

```bash
cd relay-gateway
# Match GitHub Actions si-verify (CI is GitHub-only — GitLab runners disabled for minute limits)
cargo test --locked --lib si_console_state
cargo test --locked --lib si_curation_worker
cargo test --locked --lib inference_cache
cargo test --locked --lib mcp_os
bash scripts/check-si-seed-parity.sh   # skip if sibling clevos missing; fail on hash drift
# Live MCP (gateway already running with RELAY_SI_CACHE=1, SCHEDULER=0, temp overlay):
node scripts/validate-clevos-os-mcp.mjs http://127.0.0.1:8088
# CI-safe temp overlay + temp Desktop smoke (never ~/.clevos/shell or ~/Desktop):
bash scripts/si-curation-ci-smoke.sh http://127.0.0.1:18081
# Full local smoke (shell overlay + temp Desktop under /tmp):
../clevos/scripts/si-curation-local-smoke.sh
```

**Seed sync:** after editing `clevos/si-cache/si_routine_seed.json`, copy → `src/si_routine_seed.json` before release.  
**CI:** [`.github/workflows/si-verify.yml`](../.github/workflows/si-verify.yml) on `paradigm-threat/relay-gateway` (push/PR/`workflow_dispatch`). GitLab CI is off.
