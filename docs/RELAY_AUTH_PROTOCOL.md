# Relay auth and trust (normative summary)

This document ties together signing policy, ingest paths, and HTTP writes. The authoritative implementation is **`relay-hook-handler`** (`pre-receive`), **`handlers/write`** (PUT/DELETE), **`peer_hook`** (peer fetch), and catalog sync (forge URL) as documented in [RELAY_TRUST_AND_BOOTSTRAP.md](./RELAY_TRUST_AND_BOOTSTRAP.md).

## Per-commit policy

For ref updates to `refs/heads/*`, policy is read from **`.relay.yaml` at each commit `c`** in `git rev-list old..new` (oldest first). Missing file or uncovered branch → **reject**. Branch rule resolution: **exact name** → **`name: "*"`** → optional **`default`** → else reject.

## Policy I vs II

- **Policy I (implemented):** Verify every commit **newly introduced** by the push (`old..new`). Unsigned objects already reachable from `old` are not re-checked.
- **Policy II (catalog opt-in):** Set `require_signed_history: true` with active `signing_keys`, `signing_keys_source: catalog`, and a parentless `relay_root_commit`. Admission checks the full reachable history. Strict repositories need complete clones. Explicit catalog branch features still govern unsigned exceptions.

## Signing technology

SSH commit signing (`gpg.format=ssh`, `user.signingkey`, server-side temp `gpg.ssh.allowedSignersFile` from `allowedKeys`) is the primary path. OpenPGP may be added later.

## HTTP PUT / DELETE

Same branch rules as `git push`: server-created unsigned commits are allowed only when the resolved rule allows unsigned commits (e.g. `develop` with `allowUnsigned: true`).

## Ingest

- **Catalog replacement:** Strict repositories use full staging clones and the same signature checks before promotion. Other catalog entries retain their existing anchor checks.
- **Peer `git://` fetch:** Stage the candidate in a private ref, verify the catalog anchor and signing policy, then compare and advance the published ref only on a fast-forward.
- **Startup sync:** Install `relay-branch-policy-check` alongside Gateway before enabling the strict flag. The Relay Master startup script uses its `admit` command on a full staging clone.

## Fast-forward only

Bare repos should set **`receive.denyNonFastForwards=true`** (applied by `ensure-bare`). Peer **auto-push** uses **`git push` without `--force`**. Resolve divergence with merges on the forge or signed merges — not force-push to relay.

## Key governance

Changes to allowed key lines in `.relay.yaml` must be **signed by a key already on the parent’s allowlist** when the parent rule required signatures (see `branch_policy` governance check).

## Local parity

Use [scripts/verify-push-range.sh](../scripts/verify-push-range.sh) as a quick client check; for full allowlist parity, mirror server `allowedKeys` materialization.

## Music ratings intake

When the taste repository uses the strict catalog policy, the scoped `batch_feedback` tool saves a validated batch in the Gateway's private ratings queue. Reusing an identical batch ID returns its queued or published status. An edited request using the same ID is rejected. The response includes a batch ID and never claims Git publication.

The strict-mode intake accepts feedback fields only. Listening metrics require a separate account-private store and a host-authorized station aggregate path. Direct signed Git pushes use the same catalog verification path.

The first batches can be reviewed by a Mac operator with a catalog-authorized SSH signing key configured in local Git. Use an authenticated operator connection to run `relay-music-batches export QUEUE` on the Gateway. Save the output locally with private permissions. The queue is `.relay-music-feedback/queue.sqlite3` under the repository data directory.

1. Fetch the published taste `main` into the Mac's local clone. Use that full commit ID for `BASE`.
2. Run `relay-music-batches review REPO BASE SNAPSHOT` and inspect the diff.
3. Run `relay-music-batches sign REPO BASE SNAPSHOT APPROVAL music-batch/NAME CATALOG` using the reviewed approval digest. This creates a signed local candidate branch. Git signs with the configured local key and Relay checks the commit against the reviewed catalog.
4. Publish during the rollout window using the existing signed, fast-forward Git path. Run `relay-music-batches reconcile BARE_REPO CATALOG QUEUE COMMIT` on the Gateway before reviewing the next snapshot. Reconciliation checks that the commit reached `main`, verifies its signature, and independently rebuilds the expected tree before marking its receipts published.

Deploy the admission gate and operator command to staging first. Keep the Music policy disabled in production until the signed roots, operator key, client behavior, and review flow have been verified there. Daily scheduling and listening statistics are separate rollout steps.
