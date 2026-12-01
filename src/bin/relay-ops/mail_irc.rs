//! IRC DM front-end for the Maildir inbox (SASL account–gated).
//!
//! Enable with `RELAY_OPS_MAIL_IRC=1` and designate the operator SASL account via
//! `RELAY_OPS_MAIL_IRC_ACCOUNT` (optional nick hint `RELAY_OPS_MAIL_IRC_NICK`).
//! Notify + `!mail` commands run only as DMs to/from that account — never in `#relay`/`#logs`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use tracing::{debug, info, warn};

use crate::mail::{self, MailListItem, MailMessage};
use crate::serve::App;

const BODY_CAP: usize = 1800;
const PRIVMSG_CHUNK: usize = 350;
const LIST_DEFAULT: usize = 10;
const SEEN_CAP: usize = 5000;

struct Inner {
    short_to_full: HashMap<String, String>,
    seen: HashSet<String>,
    /// True after the first successful poll seeds (or loads) the seen set.
    seeded: bool,
    /// Learned nick for the allowlisted account (from inbound DMs).
    operator_nick: Option<String>,
}

fn state() -> &'static Mutex<Inner> {
    static STATE: OnceLock<Mutex<Inner>> = OnceLock::new();
    STATE.get_or_init(|| {
        let mut inner = Inner {
            short_to_full: HashMap::new(),
            seen: HashSet::new(),
            seeded: false,
            operator_nick: None,
        };
        if let Some((seen, seeded)) = load_seen() {
            inner.seen = seen;
            inner.seeded = seeded;
        }
        Mutex::new(inner)
    })
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

pub fn enabled() -> bool {
    env_truthy("RELAY_OPS_MAIL_IRC") && operator_account().is_some()
}

fn operator_account() -> Option<String> {
    std::env::var("RELAY_OPS_MAIL_IRC_ACCOUNT")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// PRIVMSG target for notifies. Prefer learned nick, then env nick, then account name.
/// Call only when the mail_irc state mutex is **not** already held (or use `notify_target_locked`).
fn notify_target() -> Option<String> {
    let account = operator_account()?;
    let learned = state()
        .lock()
        .ok()
        .and_then(|g| g.operator_nick.clone())
        .filter(|s| !s.is_empty());
    Some(notify_target_from(learned, &account))
}

fn notify_target_from(learned_nick: Option<String>, account: &str) -> String {
    if let Some(n) = learned_nick.filter(|s| !s.is_empty()) {
        return n;
    }
    std::env::var("RELAY_OPS_MAIL_IRC_NICK")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| account.to_string())
}

fn authorized(account: &str) -> bool {
    let Some(want) = operator_account() else {
        return false;
    };
    let got = account.trim().to_ascii_lowercase();
    !got.is_empty() && got == want
}

fn seen_path() -> PathBuf {
    dirs_state_dir().join("mail-irc-seen.json")
}

fn dirs_state_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_STATE_HOME") {
        let p = PathBuf::from(x.trim());
        if !p.as_os_str().is_empty() {
            return p.join("relay-ops");
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state/relay-ops")
}

fn load_seen() -> Option<(HashSet<String>, bool)> {
    let path = seen_path();
    let raw = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let arr = v.get("seen_ids")?.as_array()?;
    let mut out = HashSet::new();
    for x in arr {
        if let Some(s) = x.as_str() {
            out.insert(s.to_string());
        }
    }
    // Require explicit seeded flag so an empty/new file never floods the inbox.
    let seeded = v.get("seeded").and_then(|x| x.as_bool()).unwrap_or(false);
    Some((out, seeded))
}

fn save_seen(seen: &HashSet<String>) {
    let path = seen_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut ids: Vec<&String> = seen.iter().collect();
    ids.sort();
    // Keep file bounded: newest-looking ids tend to sort last for epoch-prefix Maildir names.
    if ids.len() > SEEN_CAP {
        ids = ids.split_off(ids.len() - SEEN_CAP);
    }
    let body = serde_json::json!({ "seen_ids": ids, "seeded": true });
    if let Err(e) = std::fs::write(&path, body.to_string()) {
        warn!("mail_irc: failed to persist seen set: {e}");
    }
}

/// Short stable token from a Maildir id (`epoch.hash.host` → `hash`, else trailing segment).
pub fn short_id(full: &str) -> String {
    let parts: Vec<&str> = full.split('.').collect();
    if parts.len() >= 2 {
        let mid = parts[1];
        if mid.len() >= 6 && mid.chars().all(|c| c.is_ascii_hexdigit()) {
            return mid.to_ascii_lowercase();
        }
    }
    parts
        .last()
        .copied()
        .unwrap_or(full)
        .chars()
        .take(16)
        .collect()
}

fn rebuild_short_map(items: &[MailListItem], g: &mut Inner) {
    g.short_to_full.clear();
    for m in items {
        let mut s = short_id(&m.id);
        if let Some(existing) = g.short_to_full.get(&s) {
            if existing != &m.id {
                // Collision: fall back to longer unique prefix of full id.
                s = m
                    .id
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .take(12)
                    .collect();
            }
        }
        g.short_to_full.insert(s, m.id.clone());
    }
}

fn resolve_id(token: &str, g: &Inner) -> Option<String> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(full) = g.short_to_full.get(t) {
        return Some(full.clone());
    }
    // Case-insensitive short lookup.
    let lower = t.to_ascii_lowercase();
    if let Some((_, full)) = g
        .short_to_full
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&lower))
    {
        return Some(full.clone());
    }
    // Allow full Maildir id if it looks valid.
    if mail::validate_mail_id(t).is_ok() {
        return Some(t.to_string());
    }
    None
}

fn scrub_one_line(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_control() || c == '\n' || c == '\r' { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

fn format_notify(item: &MailListItem) -> String {
    let box_dom = mail::recipient_domain(&item.to);
    let from = scrub_one_line(&item.from, 80);
    let subj = scrub_one_line(&item.subject, 100);
    let id = short_id(&item.id);
    format!("MAIL new [{box_dom}] from={from} subj={subj} id={id}")
}

fn format_list_line(item: &MailListItem) -> String {
    let flag = if item.unread { "U" } else { " " };
    let from = scrub_one_line(&item.from, 40);
    let subj = scrub_one_line(&item.subject, 60);
    format!(
        "{} {} {} | {}",
        short_id(&item.id),
        flag,
        from,
        subj
    )
}

fn help_text() -> Vec<String> {
    vec![
        "MAIL usage: !mail list [box] | latest [box] | read <id> | mark <id> | markall".into(),
        "ids are short hash tokens from notify/list; bodies only via !mail read".into(),
    ]
}

fn filter_box<'a>(items: &'a [MailListItem], box_filter: Option<&str>) -> Vec<&'a MailListItem> {
    match box_filter.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        None => items.iter().collect(),
        Some(b) => items
            .iter()
            .filter(|m| mail::recipient_domain(&m.to) == b || m.to.to_ascii_lowercase().contains(&b))
            .collect(),
    }
}

fn chunk_body(prefix: &str, body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let cleaned: String = body
        .chars()
        .map(|c| if c == '\r' { ' ' } else { c })
        .collect();
    let capped: String = cleaned.chars().take(BODY_CAP).collect();
    let mut rest = capped.as_str();
    let mut first = true;
    while !rest.is_empty() {
        let take = if first {
            PRIVMSG_CHUNK.saturating_sub(prefix.len() + 1).max(80)
        } else {
            PRIVMSG_CHUNK
        };
        let mut end = rest.len().min(take);
        if end < rest.len() {
            if let Some(sp) = rest[..end].rfind(|c: char| c.is_whitespace()) {
                if sp > take / 3 {
                    end = sp;
                }
            }
        }
        let piece = rest[..end].trim();
        rest = rest[end..].trim_start();
        if piece.is_empty() {
            continue;
        }
        if first {
            out.push(format!("{prefix} {piece}"));
            first = false;
        } else {
            out.push(piece.to_string());
        }
    }
    if out.is_empty() {
        out.push(format!("{prefix} (empty)"));
    }
    out
}

/// Handle an inbound DM. Returns `Some(replies)` when this is a `!mail` command for an
/// authorized account; `None` if not a mail command (or feature disabled). Unauthorized
/// `!mail` is ignored silently.
pub async fn handle_dm(app: &App, account: &str, nick: &str, text: &str) -> Option<Vec<String>> {
    if !enabled() {
        return None;
    }
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with("!mail") {
        return None;
    }
    if !authorized(account) {
        debug!(%nick, account = %account, "mail_irc: ignoring !mail from non-allowlisted account");
        return Some(Vec::new());
    }
    if let Ok(mut g) = state().lock() {
        g.operator_nick = Some(nick.to_string());
    }

    let args = text.split_whitespace().collect::<Vec<_>>();
    // args[0] == !mail
    let sub = args.get(1).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let replies = match sub.as_str() {
        "" | "help" | "?" => help_text(),
        "list" => cmd_list(app, args.get(2).copied()).await,
        "latest" => cmd_latest(app, args.get(2).copied()).await,
        "read" => {
            let id = args.get(2).copied().unwrap_or("");
            cmd_read(app, id).await
        }
        "mark" => {
            let id = args.get(2).copied().unwrap_or("");
            cmd_mark(app, id).await
        }
        "markall" | "mark-all" | "mark_all" => cmd_markall(app).await,
        _ => vec![format!("MAIL unknown subcommand; try !mail help")],
    };
    Some(replies)
}

async fn with_list<F, T>(app: &App, f: F) -> Result<T, String>
where
    F: FnOnce(&[MailListItem], &mut Inner) -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    tokio::task::spawn_blocking(move || {
        let items = mail::list_messages(&cfg, &fleet).map_err(|e| format!("{e:#}"))?;
        let mut g = state().lock().map_err(|_| "mail_irc state poisoned".to_string())?;
        rebuild_short_map(&items, &mut g);
        f(&items, &mut g)
    })
    .await
    .map_err(|e| format!("join: {e}"))?
}

async fn cmd_list(app: &App, box_filter: Option<&str>) -> Vec<String> {
    let box_owned = box_filter.map(|s| s.to_string());
    match with_list(app, move |items, _g| {
        let filtered = filter_box(items, box_owned.as_deref());
        let mut sorted = filtered;
        sorted.sort_by(|a, b| {
            b.mtime
                .partial_cmp(&a.mtime)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let take = sorted.into_iter().take(LIST_DEFAULT).collect::<Vec<_>>();
        if take.is_empty() {
            return Ok(vec!["MAIL list: (empty)".into()]);
        }
        let mut out = vec![format!("MAIL list ({n}):", n = take.len())];
        for m in take {
            out.push(format_list_line(m));
        }
        Ok(out)
    })
    .await
    {
        Ok(v) => v,
        Err(e) => vec![format!("MAIL list error: {e}")],
    }
}

async fn cmd_latest(app: &App, box_filter: Option<&str>) -> Vec<String> {
    let box_owned = box_filter.map(|s| s.to_string());
    let pick = with_list(app, move |items, _g| {
        let filtered = filter_box(items, box_owned.as_deref());
        let unread = filtered.iter().copied().filter(|m| m.unread).collect::<Vec<_>>();
        let pool = if unread.is_empty() { filtered } else { unread };
        let best = pool.into_iter().max_by(|a, b| {
            a.mtime
                .partial_cmp(&b.mtime)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(best.map(|m| m.id.clone()))
    })
    .await;
    match pick {
        Ok(Some(id)) => cmd_read(app, &id).await,
        Ok(None) => vec!["MAIL latest: (empty)".into()],
        Err(e) => vec![format!("MAIL latest error: {e}")],
    }
}

async fn cmd_read(app: &App, token: &str) -> Vec<String> {
    if token.is_empty() {
        return vec!["MAIL read needs <id>".into()];
    }
    let token = token.to_string();
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    let resolved = {
        let g = match state().lock() {
            Ok(g) => g,
            Err(_) => return vec!["MAIL read error: state poisoned".into()],
        };
        resolve_id(&token, &g)
    };
    let Some(id) = resolved else {
        // Refresh map once, then retry.
        let token2 = token.clone();
        let again = with_list(app, move |_items, g| {
            resolve_id(&token2, g).ok_or_else(|| format!("unknown id {token2}"))
        })
        .await;
        match again {
            Ok(id) => return fetch_and_format(app, &cfg, &fleet, &id).await,
            Err(e) => return vec![format!("MAIL read error: {e}")],
        }
    };
    fetch_and_format(app, &cfg, &fleet, &id).await
}

async fn fetch_and_format(
    app: &App,
    cfg: &crate::config::OpsConfig,
    fleet: &crate::topology::FleetFile,
    id: &str,
) -> Vec<String> {
    let cfg = cfg.clone();
    let fleet = fleet.clone();
    let id = id.to_string();
    let msg = match tokio::task::spawn_blocking(move || mail::get_message(&cfg, &fleet, &id)).await
    {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return vec![format!("MAIL read error: {e:#}")],
        Err(e) => return vec![format!("MAIL read error: {e}")],
    };
    // Opening via get marks read in helper — refresh tray.
    crate::serve::push_tray_inbox_public(app);
    format_message(&msg)
}

fn format_message(msg: &MailMessage) -> Vec<String> {
    let box_dom = mail::recipient_domain(&msg.to);
    let head = format!(
        "MAIL [{}] id={} from={} subj={}",
        box_dom,
        short_id(&msg.id),
        scrub_one_line(&msg.from, 60),
        scrub_one_line(&msg.subject, 80)
    );
    let mut out = vec![head];
    out.extend(chunk_body("MAIL body:", &msg.body));
    out
}

async fn cmd_mark(app: &App, token: &str) -> Vec<String> {
    if token.is_empty() {
        return vec!["MAIL mark needs <id>".into()];
    }
    let token = token.to_string();
    let id = match with_list(app, move |_items, g| {
        resolve_id(&token, g).ok_or_else(|| format!("unknown id {token}"))
    })
    .await
    {
        Ok(id) => id,
        Err(e) => return vec![format!("MAIL mark error: {e}")],
    };
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    match tokio::task::spawn_blocking(move || mail::mark_read(&cfg, &fleet, &id)).await {
        Ok(Ok(item)) => {
            crate::serve::push_tray_inbox_public(app);
            vec![format!(
                "MAIL marked read id={} unread={}",
                short_id(&item.id),
                item.unread
            )]
        }
        Ok(Err(e)) => vec![format!("MAIL mark error: {e:#}")],
        Err(e) => vec![format!("MAIL mark error: {e}")],
    }
}

async fn cmd_markall(app: &App) -> Vec<String> {
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    match tokio::task::spawn_blocking(move || mail::mark_read_all(&cfg, &fleet)).await {
        Ok(Ok(out)) => {
            crate::serve::push_tray_inbox_public(app);
            vec![format!("MAIL markall: marked {}", out.marked)]
        }
        Ok(Err(e)) => vec![format!("MAIL markall error: {e:#}")],
        Err(e) => vec![format!("MAIL markall error: {e}")],
    }
}

/// Diff inbox against the seen set and DM the operator about newly appeared messages.
pub fn on_inbox_poll(app: &App, items: &[MailListItem]) {
    if !enabled() {
        return;
    }
    let Some(account) = operator_account() else {
        return;
    };

    // Prepare notify lines without holding the mutex across IRC sends (and without
    // re-entering the mutex via notify_target — that deadlocked the first seed).
    enum Pending {
        Digest { target: String, text: String },
        Fresh { target: String, lines: Vec<String> },
        None,
    }
    let pending = {
        let Ok(mut g) = state().lock() else {
            return;
        };
        rebuild_short_map(items, &mut g);
        let target = notify_target_from(g.operator_nick.clone(), &account);

        if !g.seeded {
            for m in items {
                g.seen.insert(m.id.clone());
            }
            g.seeded = true;
            save_seen(&g.seen);
            let unread = items.iter().filter(|m| m.unread).count();
            let boxes = {
                let (_, _, b) = mail::summarize_inbox(items);
                b.len()
            };
            info!(unread, boxes, "mail_irc: seeded seen set (no flood)");
            Pending::Digest {
                target,
                text: format!("MAIL: {unread} unread across {boxes} boxes"),
            }
        } else {
            let mut fresh: Vec<&MailListItem> = items
                .iter()
                .filter(|m| !g.seen.contains(&m.id))
                .collect();
            if fresh.is_empty() {
                Pending::None
            } else {
                fresh.sort_by(|a, b| {
                    a.mtime
                        .partial_cmp(&b.mtime)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let mut lines = Vec::new();
                for m in &fresh {
                    g.seen.insert(m.id.clone());
                    lines.push(format_notify(m));
                }
                save_seen(&g.seen);
                Pending::Fresh { target, lines }
            }
        }
    };

    match pending {
        Pending::None => {}
        Pending::Digest { target, text } => {
            if let Err(e) = app.mesh_log.send_privmsg(&target, &text) {
                debug!("mail_irc: digest send deferred: {e}");
            }
            // Seed digest may include unread count — refresh tray/badge immediately.
            crate::serve::push_tray_inbox_public(app);
        }
        Pending::Fresh { target, lines } => {
            for line in lines {
                if let Err(e) = app.mesh_log.send_privmsg(&target, &line) {
                    warn!("mail_irc: notify failed: {e}");
                } else {
                    info!(%target, "mail_irc: notified");
                }
            }
            // Same cycle as IRC DM — don't wait for the next poll tick.
            crate::serve::push_tray_inbox_public(app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_from_maildir() {
        assert_eq!(
            short_id("1796130060.d7335ada.pub1.relaygateway.net"),
            "d7335ada"
        );
    }

    #[test]
    fn notify_line_is_single_scrubbed() {
        let item = MailListItem {
            id: "1796130060.d7335ada.pub1.relaygateway.net".into(),
            folder: "new".into(),
            from: "Groq <hello@groq.com>\n".into(),
            to: "ari@clevertree.net".into(),
            subject: "Re: limits\r\nmore".into(),
            date: "".into(),
            unread: true,
            mtime: 1.0,
        };
        let line = format_notify(&item);
        assert!(!line.contains('\n'));
        assert!(line.contains("clevertree.net"));
        assert!(line.contains("id=d7335ada"));
        assert!(line.starts_with("MAIL new "));
    }

    #[test]
    fn chunk_body_splits() {
        let long = "word ".repeat(200);
        let parts = chunk_body("MAIL body:", &long);
        assert!(parts.len() > 1);
        assert!(parts[0].starts_with("MAIL body:"));
        assert!(parts.iter().all(|p| p.len() <= PRIVMSG_CHUNK + 20));
    }
}
