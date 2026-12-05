# Gateway docs

Pick by **job**. Do not start Android testing from this folder.

| Audience | Start here |
|----------|------------|
| **Android / web tester** | Sibling [`../relay-runtime/docs/ANDROID_WEB_TEST.md`](../relay-runtime/docs/ANDROID_WEB_TEST.md) · glossary [`TERMINOLOGY.md`](../relay-runtime/docs/TERMINOLOGY.md) |
| **Hook author** | [`SERVER_HOOKS.md`](SERVER_HOOKS.md) · [`CS_HOST_HELPERS.md`](CS_HOST_HELPERS.md) · runtime [`CLEVERSCRIPT.md`](../relay-runtime/docs/CLEVERSCRIPT.md) |
| **Fleet operator** | [`RELAY_OPS.md`](RELAY_OPS.md) · [`DEPLOY_LINODE.md`](DEPLOY_LINODE.md) · [`RELAY_INFRA_OPS.md`](RELAY_INFRA_OPS.md) · [`INSTALL_FEATURES.md`](INSTALL_FEATURES.md) · [`MAIL_INBOUND.md`](MAIL_INBOUND.md) (Inbox / optional OpenSMTPD) |
| **Mesh / index performance (plan)** | [`RELAY_PUBLISH_ONCE.md`](RELAY_PUBLISH_ONCE.md) — on-commit SearchStore, `publish_branch` **`main`**, `publish_origin` **pub1**; **client write fence** and **first-push provision** are live; replica skip is next |
| **SI OS MCP / routine cache (M1)** | [`CLEVOS_OS_MCP.md`](CLEVOS_OS_MCP.md) · [`SI_ROUTINE_CACHE.md`](SI_ROUTINE_CACHE.md) — `POST /api/mcp/clevos-os`; seed HIT demos |

GitLab project: **`clevertree/relay-gateway`**. Archived monorepo: **`clevertree/relay`**.

`RELAY_FLEET_CONSOLE.md` is a stub that points at `RELAY_OPS.md`. Retired notes live in [`archive/`](archive/).
