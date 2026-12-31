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

When the taste repository uses the strict catalog policy, the scoped `batch_feedback` tool saves a validated batch in the Gateway's private ratings queue. Reusing an identical batch ID returns the original queued status. An edited request using the same ID is rejected. The response includes a batch ID and never claims Git publication.

The strict-mode intake accepts feedback fields only. Listening metrics require a separate account-private store and a host-authorized station aggregate path. Enable the Music policy after the local review and signing publisher can consume the pending queue and reconcile the resulting signed commits. Direct signed Git pushes use the same catalog verification path.
