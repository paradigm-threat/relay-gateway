# Per-user batch writes (`user_batch` / `user_read`)

One contract for every Relay site that collects small per-user data in batches:
music taste (likes/thumbs), QuizGate day stats, and anything similar later. The
gateway is the **only committer**; clients queue locally and send one batch.

This generalizes the machinery behind `taste_write` ([`RELAY_MCP.md`](RELAY_MCP.md)):
auth, per-user lock, hourly commit limiter, `429 Retry-After`, validation hook, and
one unsigned commit per call. `taste_write` keeps working unchanged.

## Declaring a tool (`mcp.yaml`)

```yaml
tools:
  batch_stats:
    via: user_batch
    description: "Upload day stats (one commit per user per interval)."
    userBatch:
      user: uuid                       # uuid | slug (key shape of X-Relay-User)
      tokenEnv: RELAY_QUIZGATE_WRITE_TOKEN   # per-repo write scope (default RELAY_MCP_WRITE_TOKEN)
      minIntervalSecs: 3600            # 0 = no limiter (admin tools)
      newUsersPerHour: 60              # global cap on first-ever writes per repo
      analyzer: quizgate_readiness     # optional built-in analyzer run in the same commit
      collections:
        days:                          # argument name in the tool call
          path: "users/{user}/days/{id}.json"
          id: day                      # item field that supplies {id}
          idKind: date                 # date (YYYY-MM-DD) | slug
          merge: shallow               # replace | shallow (new top-level keys win, absent keys kept)
          counter: sync_count          # optional: incremented on each rewrite
          require: [today]
          maxItems: 8
          maxItemBytes: 65536
          retain: 120                  # keep newest N ids under the collection dir
  get_user:
    via: user_read
    userBatch:
      user: uuid
      files:   { profile: "users/{user}/profile.json", analysis: "users/{user}/analysis.json" }
      lists:   { days: "users/{user}/days" }
```

A collection with `single: true` takes one object (not an array), has no `{id}`, and
is written to `path` (for example a standing `profile`).

## Call shape

`POST /api/mcp/<repo>` JSON-RPC `tools/call`:

| Header | Meaning |
|--------|---------|
| `Authorization: Bearer <token>` | Token from `tokenEnv`. Writes fail when the env var is unset. Reads need no token. |
| `X-Relay-User` | Acting user key (UUID for QuizGate). Never trusted for path escape; validated by `user`. |

Arguments: one property per declared collection, for example
`{"days":[{"day":"2026-12-20","today":{...}}]}`.

## Rules the gateway enforces

- **One commit per call.** All collections plus the analyzer output land together.
- **One accepted commit per user per `minIntervalSecs`.** State: `<repos_root>/.user-batch-commits.json`, key `repo:tool:user`. A second write inside the window changes nothing and returns HTTP `429` with `Retry-After` and
  `structuredContent {"error":"rate_limited","retry_after_secs":N}` (same shape as taste).
- **New-user cap.** The first write for a user (no files under `users/<user>/`) counts against `newUsersPerHour`; over the cap returns the same `rate_limited` result. State: `<repos_root>/.user-batch-newusers.json`.
- **Bounded JSON.** Items must be objects, at most `maxItemBytes` serialized, depth ≤ 5, ≤ 256 keys per object, strings ≤ 400 chars. Ids must match `idKind`. Duplicate ids in one batch collapse (later wins).
- **Retention.** After a write, ids older than the newest `retain` are deleted in the same commit.
- **Repo hook.** The repo's pre-commit hook still runs on every changed path.
- **No listing of users.** `user_read` takes a user key and only reads that user's paths.

## Client contract (every client, any language)

Local-first. Copy the constants unless the server says otherwise.

| Rule | Value |
|------|-------|
| Queue | Persist pending items locally; last write per id wins; bounded (QuizGate: 8 days per batch) |
| Idle gate | Do not send until the user has been idle `idleMs` (QuizGate: day batches are sent when the quiz/Setup closes, so idle is 0; music: 10 min) |
| Interval guard | Never send within `minCommitIntervalMs` (default 1 h) of the last accepted batch; persist `lastCommitAt` across restarts |
| 429 | Keep the queue; next attempt exactly `retry_after_secs` later (body field, else `Retry-After` header) |
| Other failure | Keep the queue; back off `failureBackoffMs` (5 min) |
| Success | Clear sent items, record `lastCommitAt` |

Reference implementations: Kotlin `TasteFeedbackQueue` (relay-client-android) and Java
`StatsUploadQueue` (QuizGate). Share the constants and tests' scenarios, not code.

## Built-in analyzers

An analyzer runs after the planned files are staged and returns extra files for the same
commit. `quizgate_readiness` writes `users/<user>/analysis.json`: window counters over the last
7 day files, per-question accuracy (`first_try / (first_try + missed)`, legacy `right /
(right + wrong taps)` fallback), the soft-gate level-up evaluation, and a **proposal**. It never
changes `curriculum_level`; parents confirm through the admin path.

Golden cases shared with the QuizGate JS and Java implementations live in
`tests/fixtures/level_up_golden.json` (copy of `data-plane/fixtures/level_up_golden.json` in the
QuizGate repo). Change both together.
