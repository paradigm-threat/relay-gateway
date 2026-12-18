//! `#relay` unified fleet log for relay-ops.
//!
//! relay-ops joins Ergo as the **`relay-ops`** account over **direct TLS IRC**
//! (`RELAY_OPS_IRC_HOST:6697`, CertFP client cert + SASL). No SSH tunnels / socat.
//! Ring buffer of `#relay` (CHATHISTORY + live), per-repo mesh state, `RESYNC`, UI lines.
//!
//! Credentials: `RELAY_OPS_IRC_ACCOUNT` / `RELAY_OPS_IRC_PASSWORD`
//! (`scripts/ensure-irc-mesh-accounts.sh` + `ensure-irc-mesh-certs.sh` write `~/.config/relay-ops/irc.env`).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use relay_server::irc_mesh::{parse_irc_line, parse_mesh_text, short_name, MeshMsg};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::serve::App;

const RING: usize = 600;
const HISTORY: usize = 300;

/// `modes` for `channel` from `relay-master/catalog/irc-channels.json`, applied only when
/// `RELAY_OPS_APPLY_CHANNEL_MODES=1`. Moderated `+m` silences unvoiced accounts, so every
/// mesh node account needs an Ergo AMODE `+v` (or higher) on the channel first.
fn catalog_channel_modes(channel: &str) -> Option<String> {
    let on = std::env::var("RELAY_OPS_APPLY_CHANNEL_MODES")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    if !on {
        return None;
    }
    let perms = relay_server::permissions::default_permissions_path()?;
    let path = perms.parent()?.join("irc-channels.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let modes = v.get("channels")?.get(channel)?.get("modes")?.as_str()?.trim();
    (!modes.is_empty()).then(|| modes.to_string())
}

trait IrcIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> IrcIo for T {}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogLine {
    /// ISO-8601 (`server-time` tag, or receive time).
    pub time: String,
    pub nick: String,
    pub account: String,
    pub text: String,
    /// `sync|manifest|ack|index|err|hello|resync|info|warn|error|log|ui`
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct NodeMeshState {
    /// `ack`, `index`, `err`
    pub state: String,
    pub sha: String,
    pub reason: String,
    pub time: String,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct RepoMeshRow {
    pub repo: String,
    pub branch: String,
    pub sha: String,
    pub origin: String,
    pub time: String,
    pub nodes: BTreeMap<String, NodeMeshState>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeshLogSnapshot {
    pub enabled: bool,
    pub connected: bool,
    pub account: String,
    pub channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub lines: Vec<LogLine>,
    pub repos: Vec<RepoMeshRow>,
}

struct Inner {
    lines: VecDeque<LogLine>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    connected: bool,
    last_error: Option<String>,
}

pub struct MeshLog {
    inner: Mutex<Inner>,
    tx: mpsc::UnboundedSender<String>,
    account: String,
    password: String,
    channel: String,
}

pub fn env_creds() -> Option<(String, String)> {
    let a = std::env::var("RELAY_OPS_IRC_ACCOUNT").ok()?.trim().to_string();
    let p = std::env::var("RELAY_OPS_IRC_PASSWORD").ok()?.trim().to_string();
    (!a.is_empty() && !p.is_empty()).then_some((a, p))
}

/// `days since 1970-01-01` → (y, m, d) (Howard Hinnant's civil_from_days).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Classify one channel message for the UI colouring / state derivation.
pub fn classify(text: &str) -> &'static str {
    if let Some(m) = parse_mesh_text(text) {
        return match m {
            MeshMsg::Sync { .. } => "sync",
            MeshMsg::Manifest { .. } => "manifest",
            MeshMsg::Ack { .. } => "ack",
            MeshMsg::Index { .. } => "index",
            MeshMsg::Err { .. } => "err",
            MeshMsg::Hello { .. } => "hello",
            MeshMsg::Resync { .. } => "resync",
            MeshMsg::SiCacheWarm { .. } => "si-cache-warm",
            MeshMsg::SiCacheInvalidate { .. } => "si-cache-invalidate",
        };
    }
    if text.starts_with("ops-ui ") {
        "ui"
    } else if text.contains(" | error | ") {
        "error"
    } else if text.contains(" | warn | ") {
        "warn"
    } else if text.contains(" | info | ") {
        "info"
    } else {
        "log"
    }
}

impl MeshLog {
    pub fn new(creds: Option<(String, String)>) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (account, password) = creds.unwrap_or_default();
        let log = Arc::new(Self {
            inner: Mutex::new(Inner {
                lines: VecDeque::new(),
                seen: HashSet::new(),
                seen_order: VecDeque::new(),
                connected: false,
                last_error: if account.is_empty() {
                    Some("relay-ops IRC account not configured (RELAY_OPS_IRC_ACCOUNT/PASSWORD)".into())
                } else {
                    None
                },
            }),
            tx,
            account,
            password,
            channel: std::env::var("RELAY_MESH_EVENT_CHANNEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "#relay".into()),
        });
        (log, rx)
    }

    pub fn enabled(&self) -> bool {
        !self.account.is_empty()
    }

    fn set_connected(&self, v: bool, err: Option<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.connected = v;
            if v {
                g.last_error = None;
            } else if err.is_some() {
                g.last_error = err;
            }
        }
    }

    /// Insert a line (dedup by `msgid`); keeps the ring time-ordered.
    pub fn push(&self, msgid: Option<&str>, line: LogLine) {
        let Ok(mut g) = self.inner.lock() else { return };
        if let Some(id) = msgid.filter(|s| !s.is_empty()) {
            if !g.seen.insert(id.to_string()) {
                return;
            }
            g.seen_order.push_back(id.to_string());
            if g.seen_order.len() > RING * 4 {
                if let Some(old) = g.seen_order.pop_front() {
                    g.seen.remove(&old);
                }
            }
        }
        let pos = g
            .lines
            .iter()
            .rposition(|l| l.time <= line.time)
            .map(|i| i + 1)
            .unwrap_or(0);
        g.lines.insert(pos, line);
        while g.lines.len() > RING {
            g.lines.pop_front();
        }
    }

    pub fn send_text(&self, text: &str) -> Result<(), String> {
        let connected = self.inner.lock().map(|g| g.connected).unwrap_or(false);
        if !connected {
            return Err("not connected to #relay".into());
        }
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(380)
            .collect();
        self.tx
            .send(format!("PRIVMSG {} :{}", self.channel, clean))
            .map_err(|e| e.to_string())?;
        // No echo-message: show our own line locally so the UI log is complete.
        self.push(
            None,
            LogLine {
                time: iso_now(),
                nick: self.account.clone(),
                account: self.account.clone(),
                kind: classify(&clean).to_string(),
                text: clean,
            },
        );
        Ok(())
    }

    /// Send a direct query (DM). Used for mail inbox notifies / `!mail` replies.
    /// Does **not** echo into the `#relay` ring buffer.
    pub fn send_privmsg(&self, target: &str, text: &str) -> Result<(), String> {
        let connected = self.inner.lock().map(|g| g.connected).unwrap_or(false);
        if !connected {
            return Err("not connected to IRC".into());
        }
        let nick: String = target
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '[' | ']' | '\\' | '`' | '{' | '}' | '|'))
            .take(32)
            .collect();
        if nick.is_empty() || nick.starts_with('#') {
            return Err("invalid PRIVMSG target".into());
        }
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(400)
            .collect();
        self.tx
            .send(format!("PRIVMSG {nick} :{clean}"))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn resync(&self, node: &str) -> Result<(), String> {
        let n: String = node
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '*'))
            .take(40)
            .collect();
        let n = if n.is_empty() { "*".to_string() } else { n };
        self.send_text(&format!("RESYNC node={n}"))
    }

    pub fn snapshot(&self, limit: usize) -> MeshLogSnapshot {
        let g = self.inner.lock().expect("mesh log poisoned");
        let n = g.lines.len();
        let lines: Vec<LogLine> = g.lines.iter().skip(n.saturating_sub(limit)).cloned().collect();
        let all: Vec<LogLine> = g.lines.iter().cloned().collect();
        MeshLogSnapshot {
            enabled: self.enabled(),
            connected: g.connected,
            account: self.account.clone(),
            channel: self.channel.clone(),
            last_error: g.last_error.clone(),
            lines,
            repos: derive_repo_rows(&all),
        }
    }

    /// Latest replica report for (`node`, repo, branch) is `ERR reason=non_ff_replica_ahead`.
    pub fn node_reports_ahead(&self, node_fqdn: &str, repo: &str, branch: &str) -> bool {
        let lines: Vec<LogLine> = match self.inner.lock() {
            Ok(g) => g.lines.iter().cloned().collect(),
            Err(_) => return false,
        };
        let acct = short_name(node_fqdn);
        derive_repo_rows(&lines)
            .iter()
            .find(|r| r.repo == repo && r.branch == branch)
            .and_then(|r| r.nodes.get(&acct))
            .map(|s| s.state == "err" && s.reason == "non_ff_replica_ahead")
            .unwrap_or(false)
    }
}

/// Fold the log into the current mesh state per (repo, branch): newest `SYNC` + each node's latest
/// `ACK` / `INDEX` / `ERR`. A node report older than the newest `SYNC` is cleared (pending again).
pub fn derive_repo_rows(lines: &[LogLine]) -> Vec<RepoMeshRow> {
    let mut rows: BTreeMap<(String, String), RepoMeshRow> = BTreeMap::new();
    for l in lines {
        let Some(msg) = parse_mesh_text(&l.text) else { continue };
        let who = if l.account.is_empty() { l.nick.to_ascii_lowercase() } else { l.account.to_ascii_lowercase() };
        match msg {
            MeshMsg::Sync { repo, branch, sha, origin, .. } => {
                let row = rows.entry((repo.clone(), branch.clone())).or_default();
                row.repo = repo;
                row.branch = branch;
                row.sha = sha;
                row.origin = origin;
                row.time = l.time.clone();
                row.nodes.clear();
            }
            MeshMsg::Ack { repo, branch, sha, .. } => {
                let row = rows.entry((repo.clone(), branch.clone())).or_default();
                row.repo = repo;
                row.branch = branch;
                row.nodes.insert(
                    who,
                    NodeMeshState { state: "ack".into(), sha, reason: String::new(), time: l.time.clone() },
                );
            }
            MeshMsg::Index { repo, branch, sha, .. } => {
                let row = rows.entry((repo.clone(), branch.clone())).or_default();
                row.repo = repo;
                row.branch = branch;
                row.nodes.insert(
                    who,
                    NodeMeshState { state: "index".into(), sha, reason: String::new(), time: l.time.clone() },
                );
            }
            MeshMsg::Err { repo, branch, sha, reason, .. } => {
                let row = rows.entry((repo.clone(), branch.clone())).or_default();
                row.repo = repo;
                row.branch = branch;
                row.nodes.insert(
                    who,
                    NodeMeshState { state: "err".into(), sha, reason, time: l.time.clone() },
                );
            }
            _ => {}
        }
    }
    rows.into_values().collect()
}

// ---------------------------------------------------------------------------------------------
// connection
// ---------------------------------------------------------------------------------------------

/// Start the reconnecting `#relay` client (no-op without credentials).
pub fn spawn(app: App, log: Arc<MeshLog>, mut out_rx: mpsc::UnboundedReceiver<String>) {
    if !log.enabled() {
        warn!("mesh_log: disabled — {}", log.snapshot(0).last_error.unwrap_or_default());
        return;
    }
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(3);
        loop {
            while out_rx.try_recv().is_ok() {}
            let started = std::time::Instant::now();
            let res = run_session(&app, &log, &mut out_rx).await;
            let err = res.err().map(|e| format!("{e:#}"));
            if let Some(e) = &err {
                warn!("mesh_log: {e}");
            }
            log.set_connected(false, err);
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(3);
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
}

pub(crate) fn ops_irc_endpoint(app: &App) -> (String, u16) {
    let host = std::env::var("RELAY_OPS_IRC_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // fall back to fleet publisher FQDN (set later if lock available)
            None
        })
        .unwrap_or_else(|| "pub1.relaygateway.net".into());
    let port = std::env::var("RELAY_OPS_IRC_PORT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(6697u16);
    let _ = app; // reserved for fleet lookup if env unset
    (host, port)
}

fn load_ops_tls_connector() -> anyhow::Result<tokio_native_tls::TlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();
    let cert = std::env::var("RELAY_OPS_IRC_CLIENT_CERT").ok().map(PathBuf::from);
    let key = std::env::var("RELAY_OPS_IRC_CLIENT_KEY").ok().map(PathBuf::from);
    if let (Some(cert_path), Some(key_path)) = (cert, key) {
        let cert_pem = std::fs::read(&cert_path)?;
        let key_pem = std::fs::read(&key_path)?;
        let identity = native_tls::Identity::from_pkcs8(&cert_pem, &key_pem)
            .map_err(|e| anyhow::anyhow!("client identity: {e}"))?;
        builder.identity(identity);
    }
    let sync = builder
        .build()
        .map_err(|e| anyhow::anyhow!("native_tls connector: {e}"))?;
    Ok(tokio_native_tls::TlsConnector::from(sync))
}

async fn run_session(
    app: &App,
    log: &Arc<MeshLog>,
    out_rx: &mut mpsc::UnboundedReceiver<String>,
) -> anyhow::Result<()> {
    let (mut host, port) = ops_irc_endpoint(app);
    if host == "pub1.relaygateway.net" {
        if let Ok(g) = app.inner.try_lock() {
            if let Some(p) = g.fleet.publisher_fqdn() {
                if std::env::var("RELAY_OPS_IRC_HOST").is_err() {
                    host = p.to_string();
                }
            }
        }
    }
    let addr = format!("{host}:{port}");
    let tcp = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(&addr)).await??;
    let _ = tcp.set_nodelay(true);
    let use_tls = std::env::var("RELAY_OPS_IRC_TLS")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(true);
    let stream: Box<dyn IrcIo> = if use_tls {
        let sni = std::env::var("RELAY_OPS_IRC_TLS_SERVER_NAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .filter(|s| s.parse::<std::net::IpAddr>().is_err())
            .unwrap_or_else(|| {
                if host.parse::<std::net::IpAddr>().is_ok() {
                    "pub1.relaygateway.net".into()
                } else {
                    host.clone()
                }
            });
        let connector = load_ops_tls_connector()?;
        let tls = tokio::time::timeout(Duration::from_secs(15), connector.connect(&sni, tcp))
            .await??;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = BufReader::new(rd).lines();
    info!(%addr, account=%log.account, tls=%use_tls, "mesh_log: connecting direct IRC");

    async fn send<W: AsyncWriteExt + Unpin>(wr: &mut W, line: &str) -> anyhow::Result<()> {
        wr.write_all(line.as_bytes()).await?;
        wr.write_all(b"\r\n").await?;
        wr.flush().await?;
        Ok(())
    }

    send(&mut wr, "CAP LS 302").await?;
    send(&mut wr, &format!("NICK {}", log.account)).await?;
    send(&mut wr, &format!("USER relayops 0 * :relay-ops operator console")).await?;

    let want = ["sasl", "account-tag", "server-time", "message-tags", "batch", "draft/chathistory", "chathistory"];
    let mut offered: HashSet<String> = HashSet::new();
    let mut acked: HashSet<String> = HashSet::new();
    let mut batches: BTreeMap<String, Vec<(Option<String>, LogLine)>> = BTreeMap::new();
    let mut joined = false;
    let mut ping = tokio::time::interval(Duration::from_secs(60));
    ping.tick().await;
    let mut last_rx = std::time::Instant::now();

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { anyhow::bail!("IRC connection closed") };
                last_rx = std::time::Instant::now();
                let Some(l) = parse_irc_line(&line) else { continue };
                match l.command.as_str() {
                    "PING" => send(&mut wr, &format!("PONG :{}", l.params.first().cloned().unwrap_or_default())).await?,
                    "CAP" => {
                        let sub = l.params.get(1).map(|s| s.to_ascii_uppercase()).unwrap_or_default();
                        let list = l.params.last().cloned().unwrap_or_default();
                        match sub.as_str() {
                            "LS" => {
                                for c in list.split_whitespace() { offered.insert(c.split('=').next().unwrap_or(c).to_string()); }
                                if !l.params.get(2).map(|p| p == "*").unwrap_or(false) {
                                    if !offered.contains("sasl") { anyhow::bail!("server does not offer SASL"); }
                                    let req: Vec<&str> = want.iter().copied().filter(|c| offered.contains(*c)).collect();
                                    send(&mut wr, &format!("CAP REQ :{}", req.join(" "))).await?;
                                }
                            }
                            "ACK" => {
                                for c in list.split_whitespace() { acked.insert(c.to_string()); }
                                send(&mut wr, "AUTHENTICATE PLAIN").await?;
                            }
                            "NAK" => anyhow::bail!("CAP REQ rejected"),
                            _ => {}
                        }
                    }
                    "AUTHENTICATE" => {
                        if l.params.first().map(|p| p == "+").unwrap_or(false) {
                            let tok = base64::engine::general_purpose::STANDARD
                                .encode(format!("\0{}\0{}", log.account, log.password));
                            send(&mut wr, &format!("AUTHENTICATE {tok}")).await?;
                        }
                    }
                    "903" => send(&mut wr, "CAP END").await?,
                    "902" | "904" | "905" | "906" | "907" => anyhow::bail!("SASL authentication failed ({})", l.command),
                    "001" => {
                        send(&mut wr, &format!("OPER {} {}", log.account, log.password)).await?;
                        send(&mut wr, &format!("JOIN {}", log.channel)).await?;
                    }
                    "473" | "474" | "475" | "477" => anyhow::bail!("cannot join {} ({}): is relay-ops in the channel AMODE list?", log.channel, l.command),
                    "JOIN" => {
                        if !joined && l.nick().map(|n| n.eq_ignore_ascii_case(&log.account)).unwrap_or(false) {
                            joined = true;
                            log.set_connected(true, None);
                            info!("mesh_log: joined {}", log.channel);
                            if let Some(modes) = catalog_channel_modes(&log.channel) {
                                send(&mut wr, &format!("MODE {} {modes}", log.channel)).await?;
                                info!(%modes, "mesh_log: applied catalog channel modes");
                            }
                            if acked.contains("draft/chathistory") || acked.contains("chathistory") {
                                send(&mut wr, &format!("CHATHISTORY LATEST {} * {HISTORY}", log.channel)).await?;
                            }
                        }
                    }
                    "BATCH" => {
                        if let Some(r) = l.params.first() {
                            if let Some(id) = r.strip_prefix('+') {
                                if l.params.get(1).map(|t| t.ends_with("chathistory")).unwrap_or(false) {
                                    batches.insert(id.to_string(), Vec::new());
                                }
                            } else if let Some(id) = r.strip_prefix('-') {
                                if let Some(items) = batches.remove(id) {
                                    for (mid, ll) in items { log.push(mid.as_deref(), ll); }
                                }
                            }
                        }
                    }
                    "PRIVMSG" => {
                        let target = l.params.first().map(String::as_str).unwrap_or("");
                        let text = l.params.get(1).cloned().unwrap_or_default();
                        let nick = l.nick().unwrap_or("?").to_string();
                        let account = l.tags.get("account").cloned().unwrap_or_default();

                        // Channel traffic → mesh log ring (unchanged).
                        if target.eq_ignore_ascii_case(&log.channel) {
                            let ll = LogLine {
                                time: l.tags.get("time").cloned().unwrap_or_else(iso_now),
                                nick,
                                account,
                                kind: classify(&text).to_string(),
                                text,
                            };
                            let mid = l.tags.get("msgid").cloned();
                            match l.tags.get("batch").and_then(|b| batches.get_mut(b)) {
                                Some(v) => v.push((mid, ll)),
                                None => log.push(mid.as_deref(), ll),
                            }
                            continue;
                        }

                        // DM to us → optional !mail command loop (never honor channel !mail).
                        let to_us = target.eq_ignore_ascii_case(&log.account);
                        if to_us {
                            if let Some(replies) =
                                crate::mail_irc::handle_dm(app, &account, &nick, &text).await
                            {
                                for reply in replies {
                                    let clean: String = reply
                                        .chars()
                                        .map(|c| if c.is_control() { ' ' } else { c })
                                        .take(400)
                                        .collect();
                                    if clean.is_empty() {
                                        continue;
                                    }
                                    send(&mut wr, &format!("PRIVMSG {nick} :{clean}")).await?;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            out = out_rx.recv() => {
                match out {
                    Some(line) => send(&mut wr, &line).await?,
                    None => return Ok(()),
                }
            }
            _ = ping.tick() => {
                if last_rx.elapsed() > Duration::from_secs(190) { anyhow::bail!("ping timeout"); }
                send(&mut wr, "PING :relay-ops").await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn line(time: &str, nick: &str, text: &str) -> LogLine {
        LogLine {
            time: time.into(),
            nick: nick.into(),
            account: nick.into(),
            text: text.into(),
            kind: classify(text).into(),
        }
    }

    #[test]
    fn classify_mesh_and_log_lines() {
        assert_eq!(classify(&format!("SYNC repo=r branch=main sha={A} prev=- origin=pub1.x seq=1")), "sync");
        assert_eq!(classify(&format!("ACK repo=r branch=main sha={A} ms=3")), "ack");
        assert_eq!(classify("mesh1 | warn | mesh | pull_validation_failed"), "warn");
        assert_eq!(classify("ops-ui mesh1: countdown cancelled"), "ui");
        assert_eq!(classify("hello world"), "log");
    }

    #[test]
    fn repo_rows_track_sync_then_node_replies() {
        let ls = vec![
            line("2026-01-01T00:00:01Z", "pub1", &format!("SYNC repo=r branch=main sha={A} prev=- origin=pub1.relaygateway.net seq=1")),
            line("2026-01-01T00:00:02Z", "mesh1", &format!("ACK repo=r branch=main sha={A} ms=40")),
            line("2026-01-01T00:00:03Z", "mesh2", &format!("ERR repo=r branch=main sha={A} reason=non_ff_replica_ahead detail=x")),
            line("2026-01-01T00:00:04Z", "mesh1", &format!("INDEX repo=r branch=main sha={A} ms=900")),
        ];
        let rows = derive_repo_rows(&ls);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha, A);
        assert_eq!(rows[0].nodes["mesh1"].state, "index");
        assert_eq!(rows[0].nodes["mesh2"].state, "err");
        assert_eq!(rows[0].nodes["mesh2"].reason, "non_ff_replica_ahead");

        // A newer SYNC resets every node to pending.
        let mut ls2 = ls.clone();
        ls2.push(line("2026-01-01T00:01:00Z", "pub1", &format!("SYNC repo=r branch=main sha={B} prev={A} origin=pub1.relaygateway.net seq=2")));
        let rows = derive_repo_rows(&ls2);
        assert_eq!(rows[0].sha, B);
        assert!(rows[0].nodes.is_empty());
    }

    #[test]
    fn ring_is_time_ordered_and_deduped_by_msgid() {
        let (log, _rx) = MeshLog::new(Some(("relay-ops".into(), "x".into())));
        log.push(Some("m2"), line("2026-01-01T00:00:02Z", "a", "two"));
        log.push(Some("m1"), line("2026-01-01T00:00:01Z", "a", "one"));
        log.push(Some("m1"), line("2026-01-01T00:00:01Z", "a", "one-dup"));
        log.push(None, line("2026-01-01T00:00:03Z", "a", "three"));
        let snap = log.snapshot(10);
        let texts: Vec<&str> = snap.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["one", "two", "three"]);
    }

    #[test]
    fn node_reports_ahead_from_latest_err() {
        let (log, _rx) = MeshLog::new(Some(("relay-ops".into(), "x".into())));
        log.push(None, line("2026-01-01T00:00:01Z", "pub1", &format!("SYNC repo=r branch=main sha={A} prev=- origin=pub1.relaygateway.net seq=1")));
        log.push(None, line("2026-01-01T00:00:02Z", "mesh1", &format!("ERR repo=r branch=main sha={A} reason=non_ff_replica_ahead detail=x")));
        assert!(log.node_reports_ahead("mesh1.relaygateway.net", "r", "main"));
        assert!(!log.node_reports_ahead("mesh2.relaygateway.net", "r", "main"));
        log.push(None, line("2026-01-01T00:00:09Z", "mesh1", &format!("ACK repo=r branch=main sha={A} ms=1")));
        assert!(!log.node_reports_ahead("mesh1.relaygateway.net", "r", "main"));
    }

    #[test]
    fn iso_time_shape() {
        let t = iso_now();
        assert_eq!(t.len(), 24, "{t}");
        assert!(t.ends_with('Z') && t.contains('T'));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }

    #[test]
    fn send_requires_connection() {
        let (log, _rx) = MeshLog::new(Some(("relay-ops".into(), "x".into())));
        assert!(log.resync("*").is_err());
        log.set_connected(true, None);
        assert!(log.resync("mesh1").is_ok());
    }
}
