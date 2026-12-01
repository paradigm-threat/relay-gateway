# Groq contact → Clevertree inbox watch

**Submitted:** 2026-12-01 (Groq “Contact us” — public SI / education limits ask).  
**Mailbox:** `ari@clevertree.net` → pub1 Maildir `/home/arl/Maildir` (relay-ops **Inbox**).

**Auto-ack already received:** `We received your message to Groq` from `support@groq.com` (unread in `new/`).

## Daily check (host cron)

- Script: `~/bin/watch-groq-clevertree-inbox.sh`
- Cron: `15 9 * * *` (`CRON_TZ=America/New_York`)
- State: `~/.local/state/groq-inbox-watch/` (`seen.json`, `log.txt`, `LAST_HIT.txt` on real reply)
- On a non-ack Groq message: writes `LAST_HIT.txt` + `notify-send`

Agents: if `LAST_HIT.txt` exists or log shows `HIT`, open fleet Inbox / `maildir_inbox.py get` and surface the reply. Manual run: `watch-groq-clevertree-inbox.sh`.
