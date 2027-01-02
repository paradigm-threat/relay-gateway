# Relay MCP (Streamable HTTP)

Per-repo MCP over **`POST /api/mcp/:repo`**. Search tools **do not** reimplement ranking — they call the same **QUERY / search plugin** path as HTTP `QUERY`.

## Enable a repo

1. Add **`mcp.yaml`** at the repo root (tool catalog).
2. Wire **`.relay.yaml`**:

```yaml
server:
  hooks:
    index:
      path: hooks/server/index.cs
    query:
      path: hooks/server/query.cs   # import { search } from '@relay/search/sqlite'
    mcp:
      path: hooks/server/mcp.cs     # enables MCP endpoint
  search:
    plugin: sqlite                  # default
```

3. Keep CleverScript **thin** — return `{ plugin, collection, query }`; never scan corpora in CS.

## Endpoints

| Method | Path | Purpose |
|--------|------|---------|
| `GET` | `/api/mcp/:repo?health=1` | Health JSON (`mcpEnabled`, `toolCount`) |
| `POST` | `/api/mcp/:repo` | JSON-RPC (`initialize`, `tools/list`, `tools/call`, `ping`) |
| `DELETE` | `/api/mcp/:repo` | Stateless session teardown (HTTP 204) |

Optional header: **`X-Relay-Branch`** (default `main`).

## `mcp.yaml`

```yaml
name: my-repo
version: "0.1.0"
tools:
  search_site:
    aliases: [search]
    via: query
    collection: index
  get_site_claims:
    via: json_match
    source: site-claims.json
  get_event_dates:
    via: events_lookup
    source: data/events.json
  research_status:
    via: research_status
    collection: index
  read_article:
    aliases: [fetch]
    via: git_read
```

| `via` | Behavior |
|-------|----------|
| `query` | [`execute_search_limited`](../src/git/query.rs) — same as HTTP QUERY / sqlite |
| `git_read` | Slice a git blob by `path` (rejects `..` traversal) |
| `json_match` | AND-match terms (or `id`) against a JSON array / `{claims\|entries}` file |
| `events_lookup` | Find timeline event by `eventId` / `titleQuery`; return signed year + calendar / blip-adjusted elapsed |
| `research_status` | Coverage envelope from QUERY hits (`not_in_corpus` / `partial`) |

| `taste_read` | Taste repo reads selected by `op`: `list_taste`, `get_filter_context`, `apply_filter` (see `clevos-music-taste`) |
| `taste_write` | Taste repo writes selected by `op`: `set_feedback`, `batch_feedback`, `save_playlist`, `delete_playlist`, `set_filter_profile`, `batch_update` |
| `music_add_track` | Create a track in a music catalog with its permanent id (`catalog/next_id`, optional `catalog/id_source`) |

`tools/list` ships per-`via` **inputSchema** (overridable with `inputSchema:` in yaml) and `readOnlyHint: true`. Tool failures use MCP **`isError: true`** content results (not JSON-RPC errors) when `tools/call` itself is valid.

## Write tools

`taste_write` and `music_add_track` commit to the repo and are marked `readOnlyHint: false`.

- **Auth.** Set `RELAY_MCP_WRITE_TOKEN` on the gateway and send `Authorization: Bearer <token>`. With the variable unset every write tool fails. Read tools never need it.
- **User.** `X-Relay-User` (default `house`) names the acting user for taste writes.
- **Commits.** The gateway is the committer. One tool call is one unsigned commit (all entries of a batch together) on the request branch. The repo's `.relay.yaml` must allow it: `git.branchRules` that cover the branch with `allowUnsigned: true`. The repo's pre-commit hook runs on every write.
- **Limit.** Taste writes are limited to one commit per user per repo per hour (`RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS`, default 3600; state in `<repos_root>/.taste-commits.json`). A write inside the window changes nothing and returns HTTP **429** with `Retry-After: <secs>` and a JSON-RPC result `{ isError: true, structuredContent: { error: "rate_limited", retry_after_secs } }`. In a JSON-RPC batch the 429 mapping does not apply; read `structuredContent` per result.
- **Inline Filter rules.** `apply_filter` ignores `filter_rules` from a profile unless `RELAY_TASTE_ALLOW_INLINE_RULES=1`.

### Editing an account playlist

Read `list_taste` with `kind: "playlists"` to get the playlist and its opaque `revision`.
Send that value as `expected_revision` with `save_playlist` or `delete_playlist`.
Use an empty string with `save_playlist` to create a new slug without replacing one that already exists.
On `playlist_revision_conflict`, reload the playlist before applying the edit again.
Legacy calls that omit the field retain their behavior. A revision is a concurrency check and leaves existing write permissions in force.

## Cursor / HTTP client

```json
{
  "mcpServers": {
    "my-repo": {
      "url": "https://<relay-host>/api/mcp/my-repo"
    }
  }
}
```

## Relationship to paradigm-threat-site

The Next.js **`/api/mcp`** on paradigmthreat.net remains the aggregated public research MCP (claims + chronology + Neon submit). Relay MCP exposes **per-bare-repo** tools for hosts that talk to the gateway directly.

## Validate

```bash
node scripts/validate-relay-mcp.mjs http://127.0.0.1:8080 paradigm-threat-files
# or:
curl -sS 'http://127.0.0.1:8080/api/mcp/paradigm-threat-files?health=1'
```

See also [`QUERY_CLEVERSCRIPT.md`](./QUERY_CLEVERSCRIPT.md), [`SERVER_HOOKS.md`](./SERVER_HOOKS.md).

## Per-user batch tools

`via: user_batch` / `via: user_read` generalize the taste write path for other repos (QuizGate day stats). See [`USER_BATCH.md`](USER_BATCH.md) for the manifest, limiter / 429 contract and client queue rules.

### Passkey-approved Music writes

Chat Host issues personal Music grants from the Relay Master service directory. The ratings grant uses `batch_feedback` on `clevos-music-taste`. The catalog grant uses `add_track` on `clevos-music` and still requires the authenticated account to have repo write access. These grants are separate from browser device credentials and legacy shared write tokens.

Deploy Chat Host and Gateway on the same publisher and set their matching private `RELAY_GATEWAY_GRANT_KEY` environment variable after both builds are ready. Gateway validates the presented token using the local Chat Host, then enforces the token’s repo, branch, and exact operation alongside existing repo policy. Peer replication uses the usual publisher/mesh path.

Clients using the ratings grant must pass a stable `batch_id` made of Unix seconds, a dot, and 32 lowercase hexadecimal digits. Generate it once when creating an outbox batch. Retry with the same payload and ID. The identifier is valid for 48 hours, allowing up to 60 seconds of clock skew for creation. A replay returns the original commit ID and `duplicate: true`. Gateway stores the receipt as a commit trailer, so retrying after the ref was updated cannot publish a second commit for that batch. Legacy clients may continue using the existing wire format.

### Passkey-approved Music file imports

On the designated staging Gateway, set `RELAY_MUSIC_IMPORT_STAGING` to an absolute, private directory owned by the service account. Set `RELAY_MUSIC_IMPORT_STORAGE_URL` to the HTTPS object-storage zone root and `RELAY_MUSIC_IMPORT_CDN_URL` to the matching published HTTPS catalog media base, both with trailing slashes. Supply `RELAY_MUSIC_IMPORT_STORAGE_KEY` through the service's private environment. Use a staging catalog and storage zone before configuring the production Gateway. Without these settings the import tools stay disabled.

The issuer must load the GitLab service catalog containing `music-import`. The Gateway introspects the short-lived Relay token via the existing private grant endpoint. The tools accept only a grant for `clevos-music` on `main`. Tool discovery is public, but all four import calls require the grant. `music_import_prepare` issues a short-lived capability to PUT to the same-origin `/api/music-import/upload` route. Pass the receipt as `X-Relay-Upload-Receipt`, with the declared content type and length. Keep the bearer on MCP requests.

Staging verifies the byte count, SHA-256, and container signature before accepting the upload. Finalization copies validated media to the configured storage zone and commits its relative path. The durable content hash identifies the track across retries. Status becomes available after the index contains the track and its CDN URL responds. Keep the staging volume private and durable across restarts. Before enabling production, exercise a real audio fixture through prepare, upload, finalize, repeat, and playback. Confirm the staging storage root, source and branch, and verify that an expired or revoked grant cannot finalize a pending upload.

## Forgotten Future

`/api/mcp/ff-story` forwards to the fixed `/mcp/ff-story` route on the Chat origin configured by `FF_STORY_MCP_UPSTREAM`. It accepts HTTPS origins and loopback HTTP for a colocated service or staging. The shared Chat service supplies the tools from a pinned published Git snapshot and the fixed public IRC room. Gateway leaves the route unavailable until the operator supplies the upstream. Branch overrides, credentials, and arbitrary upstream paths are excluded from forwarding.
