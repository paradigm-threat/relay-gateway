//! IRC-driven mesh synchronization (`#relay`).
//!
//! The gateway keeps one authenticated connection to the fleet Ergo IRCd (SASL PLAIN as the node's
//! account — `pub1`, `mesh1`, `mesh2`). `#relay` is both the **trigger plane** and the **single fleet
//! log**: every state change is one human-readable line.
//!
//! ```text
//! <pub1>   SYNC repo=clevertree-site branch=release sha=<40hex> prev=<40hex|-> origin=pub1.relaygateway.net seq=7
//! <mesh1>  ACK  repo=clevertree-site branch=release sha=<40hex> ms=412
//! <mesh1>  INDEX repo=clevertree-site branch=release sha=<40hex> ms=1830
//! <mesh2>  ERR  repo=clevertree-site branch=release sha=<40hex> reason=non_ff_replica_ahead detail=local_abc..._vs_peer_def...
//! <pub1>   MANIFEST origin=pub1.relaygateway.net seq=8 part=1/2 tips=a@release:0123456789ab,b@main:fedcba987654
//! <mesh1>  HELLO role=replica ver=0.3.15
//! <relay-ops> RESYNC node=*
//! ```
//!
//! Trust rules (all enforced from the **server-stamped `account` message tag**, never from message text):
//! * `SYNC` / `MANIFEST` are acted on only when the sender's account equals the short name of the
//!   announced `origin` FQDN (`pub1` ⇔ `pub1.relaygateway.net`) and is not this node.
//! * `ACK` / `ERR` / `INDEX` are attributed to the sender's account (the `node=` text is not trusted).
//! * `RESYNC` is honoured from `RELAY_IRC_CONTROL_ACCOUNTS` (default `relay-ops`) and fleet accounts.
//!
//! Replicas only ever **fast-forward** (see `peer_hook::fetch_from_peer_url`); a replica that is ahead
//! of or diverged from the publisher reports `ERR reason=non_ff_replica_ahead|diverged` instead of
//! being rewound. Periodic `MANIFEST` lines are the anti-entropy safety net for missed `SYNC`s.
//!
//! Enable with `RELAY_IRC_MESH=1` plus `RELAY_IRC_ACCOUNT` / `RELAY_IRC_PASSWORD`.
//! Prefer TLS (`RELAY_IRC_TLS=1`, `RELAY_IRC_MESH_ADDR=pub1.relaygateway.net:6697`) with optional
//! CertFP client cert (`RELAY_IRC_CLIENT_CERT` / `RELAY_IRC_CLIENT_KEY`). No SSH/socat tunnels.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, info, warn};

use crate::peer_hook::{self, PeerFetchError, PeerHookBody};
use crate::types::AppState;

/// Hard cap for one protocol line (IRC limit is 512 including framing).
pub const MAX_LINE: usize = 380;
const EVENT_RING: usize = 400;
const WAIT_RING: usize = 256;

// ---------------------------------------------------------------------------------------------
// env / identity helpers
// ---------------------------------------------------------------------------------------------

fn env_trim(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_truthy(key: &str) -> bool {
    matches!(
        env_trim(key).unwrap_or_default().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// True when IRC mesh mode is enabled (`RELAY_IRC_MESH=1`): `#relay` replaces HTTPS peer fan-out.
/// Also accepts clevos alias `RELAY_IRC_ENABLED=1` (Phase 10 / enable-fleet-mesh.sh).
pub fn mesh_mode_active() -> bool {
    env_truthy("RELAY_IRC_MESH") || env_truthy("RELAY_IRC_ENABLED")
}

/// `pub1.relaygateway.net` → `pub1` (lowercase first DNS label).
pub fn short_name(fqdn: &str) -> String {
    fqdn.trim()
        .trim_end_matches('.')
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Account tag ⇔ announced origin FQDN, and not our own account.
pub fn trusted_origin(account: &str, origin: &str, own_account: &str) -> bool {
    let a = account.trim().to_ascii_lowercase();
    !a.is_empty() && a == short_name(origin) && a != own_account.to_ascii_lowercase()
}

/// Short account names of every other fleet node (`RELAY_MASTER_PEER_LIST`, self excluded).
pub fn expected_replica_accounts() -> Vec<String> {
    let own = env_trim("RELAY_IRC_ACCOUNT").unwrap_or_default().to_ascii_lowercase();
    let mut v: Vec<String> = crate::post_push_sync::master_peer_hosts()
        .iter()
        .map(|h| short_name(h))
        .filter(|a| !a.is_empty() && *a != own)
        .collect();
    v.sort();
    v.dedup();
    v
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Replace whitespace / control chars so a value is one protocol token; truncate to `max` chars.
fn token(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() || c.is_control() { '_' } else { c })
        .take(max)
        .collect()
}

fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 100
        && !b.contains("..")
        && !b.contains('/')
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

// ---------------------------------------------------------------------------------------------
// IRC line parsing
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IrcLine {
    pub tags: HashMap<String, String>,
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
}

impl IrcLine {
    /// Nick part of `nick!user@host`.
    pub fn nick(&self) -> Option<&str> {
        self.prefix.as_deref().map(|p| p.split('!').next().unwrap_or(p))
    }
}

/// Parse `@tags :prefix COMMAND p1 p2 :trailing`.
pub fn parse_irc_line(line: &str) -> Option<IrcLine> {
    let mut rest = line.trim_end_matches(['\r', '\n']);
    if rest.is_empty() {
        return None;
    }
    let mut out = IrcLine::default();
    if let Some(r) = rest.strip_prefix('@') {
        let (tags, tail) = r.split_once(' ')?;
        for t in tags.split(';') {
            let (k, v) = t.split_once('=').unwrap_or((t, ""));
            out.tags.insert(k.to_string(), v.to_string());
        }
        rest = tail.trim_start();
    }
    if let Some(r) = rest.strip_prefix(':') {
        let (pre, tail) = r.split_once(' ')?;
        out.prefix = Some(pre.to_string());
        rest = tail.trim_start();
    }
    let (cmd, mut tail) = match rest.split_once(' ') {
        Some((c, t)) => (c, t),
        None => (rest, ""),
    };
    out.command = cmd.to_ascii_uppercase();
    loop {
        tail = tail.trim_start();
        if tail.is_empty() {
            break;
        }
        if let Some(t) = tail.strip_prefix(':') {
            out.params.push(t.to_string());
            break;
        }
        match tail.split_once(' ') {
            Some((p, t)) => {
                out.params.push(p.to_string());
                tail = t;
            }
            None => {
                out.params.push(tail.to_string());
                break;
            }
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// #relay wire protocol
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestTip {
    pub repo: String,
    pub branch: String,
    /// First 12 hex chars of the publisher tip.
    pub sha12: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshMsg {
    Sync {
        repo: String,
        branch: String,
        sha: String,
        prev: Option<String>,
        origin: String,
        seq: u64,
    },
    Manifest {
        origin: String,
        seq: u64,
        part: u32,
        parts: u32,
        tips: Vec<ManifestTip>,
    },
    Ack {
        repo: String,
        branch: String,
        sha: String,
        ms: u64,
    },
    Err {
        repo: String,
        branch: String,
        sha: String,
        reason: String,
        detail: String,
    },
    Index {
        repo: String,
        branch: String,
        sha: String,
        ms: u64,
    },
    Hello {
        role: String,
        ver: String,
    },
    Resync {
        node: String,
    },
    /// SI routine cache warm — peers should pull `template_id` from configured HTTP peers.
    SiCacheWarm {
        template_id: String,
        schema: String,
    },
    /// SI routine cache invalidate — drop non-distro tip-local entry.
    SiCacheInvalidate {
        template_id: String,
    },
}

impl MeshMsg {
    pub fn verb(&self) -> &'static str {
        match self {
            MeshMsg::Sync { .. } => "SYNC",
            MeshMsg::Manifest { .. } => "MANIFEST",
            MeshMsg::Ack { .. } => "ACK",
            MeshMsg::Err { .. } => "ERR",
            MeshMsg::Index { .. } => "INDEX",
            MeshMsg::Hello { .. } => "HELLO",
            MeshMsg::Resync { .. } => "RESYNC",
            MeshMsg::SiCacheWarm { .. } => "SI_CACHE",
            MeshMsg::SiCacheInvalidate { .. } => "SI_CACHE",
        }
    }

    pub fn to_text(&self) -> String {
        let t = match self {
            MeshMsg::Sync { repo, branch, sha, prev, origin, seq } => format!(
                "SYNC repo={repo} branch={branch} sha={sha} prev={} origin={origin} seq={seq}",
                prev.as_deref().unwrap_or("-")
            ),
            MeshMsg::Manifest { origin, seq, part, parts, tips } => {
                let list: Vec<String> = tips
                    .iter()
                    .map(|t| format!("{}@{}:{}", t.repo, t.branch, t.sha12))
                    .collect();
                format!(
                    "MANIFEST origin={origin} seq={seq} part={part}/{parts} tips={}",
                    list.join(",")
                )
            }
            MeshMsg::Ack { repo, branch, sha, ms } => {
                format!("ACK repo={repo} branch={branch} sha={sha} ms={ms}")
            }
            MeshMsg::Err { repo, branch, sha, reason, detail } => format!(
                "ERR repo={repo} branch={branch} sha={sha} reason={} detail={}",
                token(reason, 40),
                token(detail, 160)
            ),
            MeshMsg::Index { repo, branch, sha, ms } => {
                format!("INDEX repo={repo} branch={branch} sha={sha} ms={ms}")
            }
            MeshMsg::Hello { role, ver } => {
                format!("HELLO role={} ver={}", token(role, 20), token(ver, 20))
            }
            MeshMsg::Resync { node } => format!("RESYNC node={}", token(node, 40)),
            MeshMsg::SiCacheWarm { template_id, schema } => format!(
                "SI_CACHE WARM template_id={} schema={}",
                token(template_id, 80),
                token(schema, 16)
            ),
            MeshMsg::SiCacheInvalidate { template_id } => format!(
                "SI_CACHE INVALIDATE template_id={}",
                token(template_id, 80)
            ),
        };
        t.chars().take(MAX_LINE).collect()
    }
}

fn kv_map(rest: &str) -> HashMap<&str, &str> {
    rest.split_whitespace()
        .filter_map(|t| t.split_once('='))
        .collect()
}

fn get_repo(m: &HashMap<&str, &str>) -> Option<String> {
    let r = m.get("repo")?;
    peer_hook::validate_repo_slug(r).ok()
}

fn get_branch(m: &HashMap<&str, &str>) -> Option<String> {
    let b = m.get("branch")?;
    valid_branch(b).then(|| b.to_string())
}

fn get_sha(m: &HashMap<&str, &str>, key: &str) -> Option<String> {
    let s = m.get(key)?;
    is_hex(s, 40, 40).then(|| s.to_ascii_lowercase())
}

/// Parse one `#relay` message body; `None` for human/log lines and malformed protocol lines.
pub fn parse_mesh_text(text: &str) -> Option<MeshMsg> {
    let text = text.trim();
    let (verb, rest) = text.split_once(' ').unwrap_or((text, ""));
    match verb {
        "SYNC" => {
            let m = kv_map(rest);
            let origin = peer_hook::validate_peer_host(m.get("origin")?).ok()?;
            let prev = match m.get("prev").copied() {
                None | Some("-") | Some("") => None,
                Some(p) if is_hex(p, 40, 40) => Some(p.to_ascii_lowercase()),
                _ => return None,
            };
            Some(MeshMsg::Sync {
                repo: get_repo(&m)?,
                branch: get_branch(&m)?,
                sha: get_sha(&m, "sha")?,
                prev,
                origin,
                seq: m.get("seq").and_then(|s| s.parse().ok()).unwrap_or(0),
            })
        }
        "MANIFEST" => {
            let m = kv_map(rest);
            let origin = peer_hook::validate_peer_host(m.get("origin")?).ok()?;
            let (part, parts) = m
                .get("part")
                .and_then(|p| p.split_once('/'))
                .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
                .unwrap_or((1, 1));
            let mut tips = Vec::new();
            for item in m.get("tips").copied().unwrap_or("").split(',').filter(|s| !s.is_empty()) {
                let (rb, sha12) = item.rsplit_once(':')?;
                let (repo, branch) = rb.split_once('@')?;
                let repo = peer_hook::validate_repo_slug(repo).ok()?;
                if !valid_branch(branch) || !is_hex(sha12, 7, 40) {
                    return None;
                }
                tips.push(ManifestTip {
                    repo,
                    branch: branch.to_string(),
                    sha12: sha12.to_ascii_lowercase(),
                });
            }
            Some(MeshMsg::Manifest {
                origin,
                seq: m.get("seq").and_then(|s| s.parse().ok()).unwrap_or(0),
                part,
                parts,
                tips,
            })
        }
        "ACK" | "INDEX" => {
            let m = kv_map(rest);
            let (repo, branch, sha) = (get_repo(&m)?, get_branch(&m)?, get_sha(&m, "sha")?);
            let ms = m.get("ms").and_then(|s| s.parse().ok()).unwrap_or(0);
            Some(if verb == "ACK" {
                MeshMsg::Ack { repo, branch, sha, ms }
            } else {
                MeshMsg::Index { repo, branch, sha, ms }
            })
        }
        "ERR" => {
            let (head, detail) = match rest.split_once(" detail=") {
                Some((h, d)) => (h, d.trim().to_string()),
                None => (rest, String::new()),
            };
            let m = kv_map(head);
            Some(MeshMsg::Err {
                repo: get_repo(&m)?,
                branch: get_branch(&m)?,
                sha: get_sha(&m, "sha").unwrap_or_else(|| "0".repeat(40)),
                reason: token(m.get("reason").copied().unwrap_or("unknown"), 40),
                detail,
            })
        }
        "HELLO" => {
            let m = kv_map(rest);
            Some(MeshMsg::Hello {
                role: token(m.get("role").copied().unwrap_or("replica"), 20),
                ver: token(m.get("ver").copied().unwrap_or("?"), 20),
            })
        }
        "RESYNC" => {
            let m = kv_map(rest);
            Some(MeshMsg::Resync {
                node: token(m.get("node").copied().unwrap_or("*"), 40),
            })
        }
        "SI_CACHE" => {
            let (op, kv) = rest.split_once(' ').unwrap_or((rest, ""));
            let m = kv_map(kv);
            let tid = token(m.get("template_id").copied().unwrap_or(""), 80);
            if tid.is_empty() {
                return None;
            }
            match op {
                "WARM" => Some(MeshMsg::SiCacheWarm {
                    template_id: tid,
                    schema: token(m.get("schema").copied().unwrap_or("1"), 16),
                }),
                "INVALIDATE" => Some(MeshMsg::SiCacheInvalidate { template_id: tid }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Split publisher tips into `MANIFEST` lines that each fit [`MAX_LINE`].
pub fn chunk_manifest(origin: &str, seq: u64, tips: &[ManifestTip]) -> Vec<MeshMsg> {
    let mut groups: Vec<Vec<ManifestTip>> = Vec::new();
    let mut cur: Vec<ManifestTip> = Vec::new();
    for t in tips {
        let mut trial = cur.clone();
        trial.push(t.clone());
        let probe = MeshMsg::Manifest {
            origin: origin.to_string(),
            seq,
            part: 99,
            parts: 99,
            tips: trial,
        }
        .to_text();
        if probe.len() >= MAX_LINE - 4 && !cur.is_empty() {
            groups.push(std::mem::take(&mut cur));
        }
        cur.push(t.clone());
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    let parts = groups.len() as u32;
    groups
        .into_iter()
        .enumerate()
        .map(|(i, tips)| MeshMsg::Manifest {
            origin: origin.to_string(),
            seq,
            part: i as u32 + 1,
            parts,
            tips,
        })
        .collect()
}

/// Tips of every repo this node publishes (catalog `publish_origin == this node`).
pub fn build_manifest_tips(repo_root: &Path, node_fqdn: Option<&str>) -> Vec<ManifestTip> {
    let mut out = Vec::new();
    let mut names = crate::git::bare_repo_names(&repo_root.to_path_buf());
    names.sort();
    for name in names {
        let bare = repo_root.join(format!("{name}.git"));
        let Some(rec) = crate::git::publish_origin_record(&bare, node_fqdn) else {
            continue;
        };
        let Ok(repo) = git2::Repository::open_bare(&bare) else {
            continue;
        };
        let Ok(oid) = repo.refname_to_id(&format!("refs/heads/{}", rec.publish_branch)) else {
            continue;
        };
        out.push(ManifestTip {
            repo: name,
            branch: rec.publish_branch.clone(),
            sha12: oid.to_string()[..12].to_string(),
        });
    }
    out
}

// ---------------------------------------------------------------------------------------------
// local tip classification (replica side)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    /// Local branch tip already equals (or starts with) the announced sha.
    UpToDate,
    /// Local tip is a strict descendant of the announced sha — never rewind.
    Ahead,
    /// Missing branch / behind / diverged — a fast-forward fetch must decide.
    NeedFetch,
}

pub fn classify_local(bare: &Path, branch: &str, sha: &str) -> LocalState {
    let Ok(repo) = git2::Repository::open_bare(bare) else {
        return LocalState::NeedFetch;
    };
    let Ok(local) = repo.refname_to_id(&format!("refs/heads/{branch}")) else {
        return LocalState::NeedFetch;
    };
    let local_s = local.to_string();
    if local_s.starts_with(&sha.to_ascii_lowercase()) {
        return LocalState::UpToDate;
    }
    let announced = if sha.len() == 40 {
        git2::Oid::from_str(sha).ok()
    } else {
        repo.revparse_single(sha).ok().map(|o| o.id())
    };
    match announced {
        Some(a) if repo.graph_descendant_of(local, a).unwrap_or(false) => LocalState::Ahead,
        _ => LocalState::NeedFetch,
    }
}

/// Map a fetch failure to a stable `ERR reason=` token.
pub fn err_reason(e: &PeerFetchError) -> (&'static str, String) {
    match e {
        PeerFetchError::PullPolicyValidation { message, .. } => ("validation_failed", message.clone()),
        PeerFetchError::Other(m) => {
            let reason = if m.contains("non-fast-forward (replica_ahead)") {
                "non_ff_replica_ahead"
            } else if m.contains("non-fast-forward") {
                "diverged"
            } else if m.contains("signing policy") {
                "signing_policy"
            } else if m.contains("not found") {
                "no_bare"
            } else if m.contains("not listed") || m.contains("not in authorized") {
                "not_authorized"
            } else if m.contains("timed out") {
                "fetch_timeout"
            } else {
                "fetch_failed"
            };
            (reason, m.clone())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// hub: shared state
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct MeshEvent {
    pub ts: u64,
    pub account: String,
    pub text: String,
    pub replay: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeErr {
    pub node: String,
    pub reason: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeInfo {
    pub last_seen: u64,
    pub role: String,
    pub ver: String,
}

#[derive(Default)]
struct WaitEntry {
    acked: HashSet<String>,
    indexed: HashSet<String>,
    errs: HashMap<String, (String, String)>,
}

type WaitKey = (String, String, String);

#[derive(Default)]
struct HubInner {
    events: VecDeque<MeshEvent>,
    waits: HashMap<WaitKey, WaitEntry>,
    wait_order: VecDeque<WaitKey>,
    err_reported: HashMap<(String, String, String), Instant>,
    nodes: HashMap<String, NodeInfo>,
    connected: bool,
    last_manifest: Option<Instant>,
    role: Option<String>,
    last_hello: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullSource {
    /// Fresh `SYNC` — publisher (and operators) are waiting for our ACK.
    Live,
    /// Periodic anti-entropy / `RESYNC` answer.
    Manifest,
    /// `CHATHISTORY` replay after (re)connect.
    Replay,
}

#[derive(Debug, Clone)]
pub struct PullJob {
    pub repo: String,
    pub branch: String,
    /// Full sha for `SYNC`, 12-char prefix for `MANIFEST`.
    pub sha: String,
    pub origin: String,
    pub source: PullSource,
    pub received: Instant,
}

#[derive(Debug, Clone)]
pub struct MeshConfig {
    pub addr: String,
    pub account: String,
    pub password: String,
    pub channel: String,
    pub manifest_secs: u64,
    pub control_accounts: Vec<String>,
    pub node_fqdn: Option<String>,
    pub tls: bool,
    /// SNI / cert hostname when `addr` is an IP (IPv6 Happy-Eyeballs can stall otherwise).
    pub tls_server_name: Option<String>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
}

impl MeshConfig {
    pub fn from_env() -> Option<Self> {
        let account = env_trim("RELAY_IRC_ACCOUNT")?.to_ascii_lowercase();
        let password = env_trim("RELAY_IRC_PASSWORD")?;
        let tls = env_truthy("RELAY_IRC_TLS");
        let default_addr = if tls {
            "pub1.relaygateway.net:6697".to_string()
        } else {
            "127.0.0.1:6667".to_string()
        };
        Some(Self {
            addr: env_trim("RELAY_IRC_MESH_ADDR").unwrap_or(default_addr),
            account,
            password,
            channel: env_trim("RELAY_IRC_MESH_CHANNEL")
                .or_else(|| env_trim("RELAY_FLEET_CHANNEL"))
                .unwrap_or_else(|| "#relay".into()),
            manifest_secs: env_trim("RELAY_IRC_MANIFEST_SECS")
                .and_then(|s| s.parse().ok())
                .filter(|&n: &u64| n >= 10)
                .unwrap_or(300),
            control_accounts: env_trim("RELAY_IRC_CONTROL_ACCOUNTS")
                .unwrap_or_else(|| "relay-ops".into())
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            node_fqdn: crate::mesh_role::node_fqdn_normalized()
                .or_else(|| env_trim("RELAY_NODE_FQDN")),
            tls,
            tls_server_name: env_trim("RELAY_IRC_TLS_SERVER_NAME"),
            client_cert: env_trim("RELAY_IRC_CLIENT_CERT").map(PathBuf::from),
            client_key: env_trim("RELAY_IRC_CLIENT_KEY").map(PathBuf::from),
        })
    }
}

trait IrcIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> IrcIo for T {}

async fn tcp_connect_prefer_ipv4(addr: &str) -> anyhow::Result<TcpStream> {
    let addr = addr.to_string();
    tokio::task::spawn_blocking(move || {
        let mut last = None;
        let iter: Box<dyn Iterator<Item = std::net::SocketAddr>> =
            if let Ok(sa) = addr.parse::<std::net::SocketAddr>() {
                Box::new(std::iter::once(sa))
            } else {
                let mut v: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&addr)?.collect();
                v.sort_by_key(|a| a.is_ipv6());
                Box::new(v.into_iter())
            };
        for sa in iter {
            match std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
                Ok(s) => {
                    s.set_nonblocking(true)?;
                    return Ok(TcpStream::from_std(s)?);
                }
                Err(e) => last = Some(e),
            }
        }
        Err(anyhow::anyhow!(
            "connect {addr}: {}",
            last.map(|e| e.to_string()).unwrap_or_else(|| "no addresses".into())
        ))
    })
    .await?
}

fn load_irc_native_tls_connector(
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> anyhow::Result<tokio_native_tls::TlsConnector> {
    // OpenSSL (same stack as Node irc-agent) — rustls hung mid-handshake on the fleet.
    let mut builder = native_tls::TlsConnector::builder();
    if let (Some(cert_path), Some(key_path)) = (client_cert, client_key) {
        let cert_pem = std::fs::read(cert_path)
            .map_err(|e| anyhow::anyhow!("read RELAY_IRC_CLIENT_CERT: {e}"))?;
        let key_pem = std::fs::read(key_path)
            .map_err(|e| anyhow::anyhow!("read RELAY_IRC_CLIENT_KEY: {e}"))?;
        let identity = native_tls::Identity::from_pkcs8(&cert_pem, &key_pem)
            .map_err(|e| anyhow::anyhow!("client identity: {e}"))?;
        builder.identity(identity);
    }
    let sync = builder
        .build()
        .map_err(|e| anyhow::anyhow!("native_tls connector: {e}"))?;
    Ok(tokio_native_tls::TlsConnector::from(sync))
}

pub struct MeshHub {
    pub cfg: MeshConfig,
    out_tx: mpsc::UnboundedSender<String>,
    pull_tx: mpsc::UnboundedSender<PullJob>,
    inner: Mutex<HubInner>,
    notify: Notify,
    manifest_now: Notify,
    seq: AtomicU64,
}

static HUB: OnceLock<Arc<MeshHub>> = OnceLock::new();

/// The running hub (when `RELAY_IRC_MESH=1` and credentials are configured).
pub fn hub() -> Option<&'static Arc<MeshHub>> {
    HUB.get()
}

#[derive(Debug, Clone, Serialize)]
pub struct AnnounceOutcome {
    pub status: String,
    pub connected: bool,
    pub timed_out: bool,
    pub acked: Vec<String>,
    pub indexed: Vec<String>,
    pub pending: Vec<String>,
    pub errors: Vec<NodeErr>,
}

impl MeshHub {
    pub fn new(
        cfg: MeshConfig,
    ) -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<String>,
        mpsc::UnboundedReceiver<PullJob>,
    ) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (pull_tx, pull_rx) = mpsc::unbounded_channel();
        let hub = Arc::new(Self {
            cfg,
            out_tx,
            pull_tx,
            inner: Mutex::new(HubInner::default()),
            notify: Notify::new(),
            manifest_now: Notify::new(),
            seq: AtomicU64::new(now_unix() % 1_000_000),
        });
        (hub, out_rx, pull_rx)
    }

    pub fn account(&self) -> &str {
        &self.cfg.account
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().map(|g| g.connected).unwrap_or(false)
    }

    fn set_connected(&self, v: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.connected = v;
        }
        self.notify.notify_waiters();
    }

    /// Queue a raw IRC line for the connection task.
    pub fn send_raw(&self, line: String) {
        let _ = self.out_tx.send(line);
    }

    /// Post one protocol message to the mesh channel.
    pub fn send_mesh(&self, msg: &MeshMsg) {
        self.send_raw(format!("PRIVMSG {} :{}", self.cfg.channel, msg.to_text()));
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn push_event(&self, account: &str, text: &str, replay: bool) {
        if let Ok(mut g) = self.inner.lock() {
            if g.events.len() >= EVENT_RING {
                g.events.pop_front();
            }
            g.events.push_back(MeshEvent {
                ts: now_unix(),
                account: account.to_string(),
                text: text.to_string(),
                replay,
            });
        }
    }

    pub fn recent_events(&self, limit: usize) -> Vec<MeshEvent> {
        let g = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let n = g.events.len();
        g.events.iter().skip(n.saturating_sub(limit)).cloned().collect()
    }

    pub fn known_nodes(&self) -> HashMap<String, NodeInfo> {
        self.inner.lock().map(|g| g.nodes.clone()).unwrap_or_default()
    }

    /// Record a replica reply (`ACK`/`ERR`/`INDEX`) against any registered waiter.
    pub fn record_response(&self, account: &str, msg: &MeshMsg) {
        let account = account.to_ascii_lowercase();
        if account.is_empty() || account == self.cfg.account {
            return;
        }
        let key = match msg {
            MeshMsg::Ack { repo, branch, sha, .. }
            | MeshMsg::Index { repo, branch, sha, .. }
            | MeshMsg::Err { repo, branch, sha, .. } => (repo.clone(), branch.clone(), sha.clone()),
            _ => return,
        };
        if let Ok(mut g) = self.inner.lock() {
            if let Some(w) = g.waits.get_mut(&key) {
                match msg {
                    MeshMsg::Ack { .. } => {
                        w.errs.remove(&account);
                        w.acked.insert(account);
                    }
                    MeshMsg::Index { .. } => {
                        w.indexed.insert(account);
                    }
                    MeshMsg::Err { reason, detail, .. } => {
                        w.errs.insert(account, (reason.clone(), detail.clone()));
                    }
                    _ => {}
                }
            }
        }
        self.notify.notify_waiters();
    }

    fn register_wait(&self, key: WaitKey) {
        if let Ok(mut g) = self.inner.lock() {
            if !g.waits.contains_key(&key) {
                if g.wait_order.len() >= WAIT_RING {
                    if let Some(old) = g.wait_order.pop_front() {
                        g.waits.remove(&old);
                    }
                }
                g.wait_order.push_back(key.clone());
            }
            g.waits.insert(key, WaitEntry::default());
        }
    }

    fn snapshot_wait(&self, key: &WaitKey) -> (HashSet<String>, HashSet<String>, HashMap<String, (String, String)>) {
        self.inner
            .lock()
            .ok()
            .and_then(|g| {
                g.waits
                    .get(key)
                    .map(|w| (w.acked.clone(), w.indexed.clone(), w.errs.clone()))
            })
            .unwrap_or_default()
    }

    /// Publish `SYNC` for a new tip on this node and wait for every `expected` replica to `ACK`/`ERR`.
    pub async fn announce_and_wait(
        &self,
        repo: &str,
        branch: &str,
        sha: &str,
        prev: Option<&str>,
        origin: &str,
        expected: &[String],
        wait: Duration,
    ) -> AnnounceOutcome {
        let connected = self.is_connected();
        let mut exp: Vec<String> = expected.iter().map(|s| s.to_ascii_lowercase()).collect();
        exp.sort();
        exp.dedup();
        if !connected {
            return AnnounceOutcome {
                status: "fail".into(),
                connected: false,
                timed_out: false,
                acked: vec![],
                indexed: vec![],
                pending: exp,
                errors: vec![NodeErr {
                    node: self.cfg.account.clone(),
                    reason: "irc_disconnected".into(),
                    detail: "gateway is not connected to #relay".into(),
                }],
            };
        }
        let key: WaitKey = (repo.to_string(), branch.to_string(), sha.to_ascii_lowercase());
        self.register_wait(key.clone());
        let msg = MeshMsg::Sync {
            repo: repo.to_string(),
            branch: branch.to_string(),
            sha: sha.to_ascii_lowercase(),
            prev: prev
                .map(|p| p.to_ascii_lowercase())
                .filter(|p| p.len() == 40 && p.chars().any(|c| c != '0')),
            origin: origin.to_ascii_lowercase(),
            seq: self.next_seq(),
        };
        self.push_event(&self.cfg.account.clone(), &msg.to_text(), false);
        self.send_mesh(&msg);

        let deadline = Instant::now() + wait;
        let mut timed_out = false;
        loop {
            let (acked, _idx, errs) = self.snapshot_wait(&key);
            if exp.iter().all(|n| acked.contains(n) || errs.contains_key(n)) {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                break;
            }
            let remaining = deadline - now;
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(500)),
                self.notify.notified(),
            )
            .await;
        }
        let (acked, indexed, errs) = self.snapshot_wait(&key);
        let pending: Vec<String> = exp
            .iter()
            .filter(|n| !acked.contains(*n) && !errs.contains_key(*n))
            .cloned()
            .collect();
        let errors: Vec<NodeErr> = exp
            .iter()
            .filter(|n| !acked.contains(*n))
            .filter_map(|n| {
                errs.get(n).map(|(r, d)| NodeErr {
                    node: n.clone(),
                    reason: r.clone(),
                    detail: d.clone(),
                })
            })
            .collect();
        let all_ok = exp.iter().all(|n| acked.contains(n));
        let mut acked_v: Vec<String> = acked.into_iter().collect();
        acked_v.sort();
        let mut idx_v: Vec<String> = indexed.into_iter().collect();
        idx_v.sort();
        AnnounceOutcome {
            status: if all_ok {
                "success".into()
            } else if acked_v.is_empty() {
                "fail".into()
            } else {
                "partial".into()
            },
            connected: true,
            timed_out,
            acked: acked_v,
            indexed: idx_v,
            pending,
            errors,
        }
    }

    fn throttle_err(&self, repo: &str, branch: &str, reason: &str, live: bool) -> bool {
        if live {
            return true;
        }
        let key = (repo.to_string(), branch.to_string(), reason.to_string());
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return true,
        };
        if let Some(t) = g.err_reported.get(&key) {
            if t.elapsed() < Duration::from_secs(1800) {
                return false;
            }
        }
        g.err_reported.insert(key, Instant::now());
        true
    }

    /// Post `HELLO` with our joined role; at most once per 5s so a burst of `RESYNC`s cannot flood.
    fn send_hello(&self, role: Option<&str>) {
        let role = {
            let mut g = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if let Some(r) = role {
                g.role = Some(r.to_string());
            }
            if g.last_hello.map(|t| t.elapsed() < Duration::from_secs(5)).unwrap_or(false) {
                return;
            }
            let Some(r) = g.role.clone() else { return };
            g.last_hello = Some(Instant::now());
            r
        };
        self.send_mesh(&MeshMsg::Hello { role, ver: env!("CARGO_PKG_VERSION").into() });
    }

    fn request_manifest(&self) {
        let recent = self
            .inner
            .lock()
            .ok()
            .and_then(|g| g.last_manifest)
            .map(|t| t.elapsed() < Duration::from_secs(5))
            .unwrap_or(false);
        if !recent {
            self.manifest_now.notify_one();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// inbound handling
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Inbound {
    pub account: String,
    pub text: String,
    pub replay: bool,
}

/// React to one channel message (trigger plane). Pure routing — the heavy work is in the pull worker.
pub fn handle_inbound(hub: &MeshHub, inb: &Inbound) {
    let Some(msg) = parse_mesh_text(&inb.text) else {
        return;
    };
    let account = inb.account.to_ascii_lowercase();
    hub.push_event(&account, &inb.text, inb.replay);
    let own = hub.cfg.account.clone();
    match &msg {
        MeshMsg::Sync { repo, branch, sha, origin, .. } => {
            if !trusted_origin(&account, origin, &own) {
                if account != own {
                    warn!(%account, %origin, %repo, "irc_mesh: ignoring SYNC from untrusted account");
                }
                return;
            }
            let _ = hub.pull_tx.send(PullJob {
                repo: repo.clone(),
                branch: branch.clone(),
                sha: sha.clone(),
                origin: origin.clone(),
                source: if inb.replay { PullSource::Replay } else { PullSource::Live },
                received: Instant::now(),
            });
        }
        MeshMsg::Manifest { origin, tips, .. } => {
            if inb.replay || !trusted_origin(&account, origin, &own) {
                return;
            }
            for t in tips {
                let _ = hub.pull_tx.send(PullJob {
                    repo: t.repo.clone(),
                    branch: t.branch.clone(),
                    sha: t.sha12.clone(),
                    origin: origin.clone(),
                    source: PullSource::Manifest,
                    received: Instant::now(),
                });
            }
        }
        MeshMsg::Ack { .. } | MeshMsg::Err { .. } | MeshMsg::Index { .. } => {
            if !inb.replay {
                hub.record_response(&account, &msg);
            }
        }
        MeshMsg::Hello { role, ver } => {
            if let Ok(mut g) = hub.inner.lock() {
                g.nodes.insert(
                    account,
                    NodeInfo { last_seen: now_unix(), role: role.clone(), ver: ver.clone() },
                );
            }
        }
        MeshMsg::Resync { .. } => {
            if inb.replay || account == own {
                return;
            }
            // A late joiner only sees our earlier HELLO if history replays it; answer so it learns us.
            hub.send_hello(None);
            let allowed = hub.cfg.control_accounts.iter().any(|a| *a == account)
                || expected_replica_accounts().iter().any(|a| *a == account);
            if allowed {
                hub.request_manifest();
            }
        }
        MeshMsg::SiCacheWarm { template_id, .. } => {
            if inb.replay || account == own {
                return;
            }
            let _ = crate::inference_cache::store().warm_from_peers(template_id);
        }
        MeshMsg::SiCacheInvalidate { template_id } => {
            if inb.replay || account == own {
                return;
            }
            let _ = crate::inference_cache::store().invalidate(template_id);
        }
    }
}

/// Best-effort IRC warm for a fleet SI cache put. Returns true when queued.
pub fn announce_si_cache_warm(template_id: &str) -> bool {
    let Some(hub) = hub() else {
        return false;
    };
    if !hub.is_connected() {
        return false;
    }
    hub.send_mesh(&MeshMsg::SiCacheWarm {
        template_id: template_id.to_string(),
        schema: crate::inference_cache::store().schema_version().to_string(),
    });
    true
}

/// Snapshot of recent fleet mesh events for SI / Chat prefer-local (before remote backends).
/// Filter `q` is a case-insensitive substring over account + text. Empty hub → `available: false`.
pub fn mesh_history_for_si(limit: usize, q: Option<&str>) -> serde_json::Value {
    let limit = limit.clamp(1, 200);
    let Some(hub) = hub() else {
        return serde_json::json!({
            "ok": true,
            "available": false,
            "source": "mesh",
            "irc_connected": false,
            "irc_enabled": mesh_mode_active(),
            "events": [],
            "nodes": {},
            "message": "mesh hub not running",
        });
    };
    let needle = q
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut events: Vec<serde_json::Value> = hub
        .recent_events(limit.saturating_mul(2).min(EVENT_RING))
        .into_iter()
        .filter(|ev| {
            let Some(ref n) = needle else {
                return true;
            };
            let hay = format!("{} {}", ev.account, ev.text).to_ascii_lowercase();
            hay.contains(n)
        })
        .take(limit)
        .map(|ev| {
            serde_json::json!({
                "ts": ev.ts,
                "account": ev.account,
                "text": ev.text,
                "replay": ev.replay,
            })
        })
        .collect();
    // Prefer newest-last for Chat hydrate consumers.
    if needle.is_some() {
        // already filtered; keep chronological from ring
    }
    let nodes = hub.known_nodes();
    let node_map: serde_json::Map<String, serde_json::Value> = nodes
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                serde_json::json!({
                    "role": v.role,
                    "ver": v.ver,
                    "last_seen": v.last_seen,
                }),
            )
        })
        .collect();
    // If filter emptied the list, still return unfiltered tip so callers know mesh is live.
    let filtered = needle.is_some();
    if events.is_empty() && filtered {
        events = hub
            .recent_events(limit.min(20))
            .into_iter()
            .map(|ev| {
                serde_json::json!({
                    "ts": ev.ts,
                    "account": ev.account,
                    "text": ev.text,
                    "replay": ev.replay,
                })
            })
            .collect();
    }
    serde_json::json!({
        "ok": true,
        "available": true,
        "source": "mesh",
        "prefer": "local",
        "irc_connected": hub.is_connected(),
        "irc_enabled": mesh_mode_active(),
        "account": hub.cfg.account,
        "channel": hub.cfg.channel,
        "events": events,
        "nodes": serde_json::Value::Object(node_map),
        "q": q.unwrap_or(""),
    })
}

/// Keep only the newest `SYNC` per (repo, branch) from a chathistory replay batch.
pub fn collapse_replay(batch: Vec<Inbound>, own_account: &str) -> Vec<Inbound> {
    let mut latest: HashMap<(String, String), Inbound> = HashMap::new();
    for inb in batch {
        if let Some(MeshMsg::Sync { repo, branch, origin, .. }) = parse_mesh_text(&inb.text) {
            if trusted_origin(&inb.account, &origin, own_account) {
                latest.insert((repo, branch), inb);
            }
        }
    }
    latest.into_values().collect()
}

// ---------------------------------------------------------------------------------------------
// replica pull worker
// ---------------------------------------------------------------------------------------------

async fn pull_worker(state: AppState, hub: Arc<MeshHub>, mut rx: mpsc::UnboundedReceiver<PullJob>) {
    while let Some(first) = rx.recv().await {
        // Coalesce a burst: newest job per (repo, branch) wins, Live beats Manifest/Replay.
        let mut batch: HashMap<(String, String), PullJob> = HashMap::new();
        let mut order: Vec<(String, String)> = Vec::new();
        let mut add = |j: PullJob, batch: &mut HashMap<(String, String), PullJob>| {
            let k = (j.repo.clone(), j.branch.clone());
            if !batch.contains_key(&k) {
                order.push(k.clone());
            }
            match batch.get(&k) {
                Some(old) if old.source == PullSource::Live && j.source != PullSource::Live => {}
                _ => {
                    batch.insert(k, j);
                }
            }
        };
        add(first, &mut batch);
        while let Ok(j) = rx.try_recv() {
            add(j, &mut batch);
        }
        for k in order {
            if let Some(job) = batch.remove(&k) {
                process_pull(&state, &hub, job).await;
            }
        }
    }
}

async fn process_pull(state: &AppState, hub: &Arc<MeshHub>, job: PullJob) {
    let live = job.source == PullSource::Live;
    let bare = state.repo_path.join(format!("{}.git", job.repo));
    let (b2, br2, sha2) = (bare.clone(), job.branch.clone(), job.sha.clone());
    let local = tokio::task::spawn_blocking(move || classify_local(&b2, &br2, &sha2))
        .await
        .unwrap_or(LocalState::NeedFetch);
    let full_sha = if job.sha.len() == 40 { job.sha.clone() } else { String::new() };
    let ack_sha = if full_sha.is_empty() { None } else { Some(full_sha.clone()) };

    let send_err = |reason: &str, detail: String| {
        if !hub.throttle_err(&job.repo, &job.branch, reason, live) {
            return;
        }
        let sha = ack_sha.clone().unwrap_or_else(|| "0".repeat(40));
        hub.send_mesh(&MeshMsg::Err {
            repo: job.repo.clone(),
            branch: job.branch.clone(),
            sha,
            reason: reason.to_string(),
            detail,
        });
    };

    match local {
        LocalState::UpToDate => {
            if live {
                if let Some(sha) = ack_sha.clone() {
                    hub.send_mesh(&MeshMsg::Ack {
                        repo: job.repo.clone(),
                        branch: job.branch.clone(),
                        sha,
                        ms: job.received.elapsed().as_millis() as u64,
                    });
                }
            }
            return;
        }
        LocalState::Ahead => {
            if job.source != PullSource::Replay {
                send_err(
                    "non_ff_replica_ahead",
                    format!("local tip is ahead of publisher {} (not rewinding)", short_name(&job.origin)),
                );
            }
            return;
        }
        LocalState::NeedFetch => {}
    }

    let port = crate::post_push_sync::git_port();
    let mut last: Option<PeerFetchError> = None;
    let mut result = None;
    for attempt in 0..3u32 {
        let body = PeerHookBody {
            repo: job.repo.clone(),
            peer: job.origin.clone(),
            branch: job.branch.clone(),
            new_sha: None,
            via: vec![],
            hops_remaining: None,
        };
        let root = state.repo_path.clone();
        let authorized = state.authorized_repos.clone();
        let sid = state.relay_server_id.clone();
        let res = tokio::task::spawn_blocking(move || {
            peer_hook::run_peer_fetch(&root, &body, authorized.as_deref(), sid.as_deref(), port)
        })
        .await;
        match res {
            Ok(Ok(r)) => {
                result = Some(r);
                break;
            }
            Ok(Err(e)) => {
                let (reason, _) = err_reason(&e);
                let transient = matches!(reason, "fetch_failed" | "fetch_timeout");
                last = Some(e);
                if !transient || attempt == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2 * (attempt as u64 + 1))).await;
            }
            Err(e) => {
                last = Some(PeerFetchError::Other(format!("worker join: {e}")));
                break;
            }
        }
    }

    let Some(resp) = result else {
        let e = last.unwrap_or_else(|| PeerFetchError::Other("fetch failed".into()));
        let (reason, detail) = err_reason(&e);
        warn!(repo=%job.repo, branch=%job.branch, reason, "irc_mesh: pull failed");
        send_err(reason, detail);
        return;
    };

    let after = resp.after.clone().unwrap_or_default();
    // Publisher may have advanced past the announced sha; that is fine as long as it descends from it.
    if !full_sha.is_empty() && !after.is_empty() && after != full_sha {
        let (b3, a3, f3) = (bare.clone(), after.clone(), full_sha.clone());
        let descends = tokio::task::spawn_blocking(move || {
            let repo = git2::Repository::open_bare(&b3).ok()?;
            let (a, f) = (git2::Oid::from_str(&a3).ok()?, git2::Oid::from_str(&f3).ok()?);
            Some(repo.graph_descendant_of(a, f).unwrap_or(false))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
        if !descends {
            send_err("tip_mismatch", format!("fetched {} expected {}", &after[..12.min(after.len())], &full_sha[..12]));
            return;
        }
    }

    let started = job.received;
    let ack = ack_sha.clone().unwrap_or_else(|| after.clone());
    let hub_idx = hub.clone();
    let (repo_n, branch_n, idx_sha) = (job.repo.clone(), job.branch.clone(), ack.clone());
    let index_done: crate::git::IndexDoneFn = Box::new(move |res| match res {
        Ok(()) => hub_idx.send_mesh(&MeshMsg::Index {
            repo: repo_n,
            branch: branch_n,
            sha: idx_sha,
            ms: started.elapsed().as_millis() as u64,
        }),
        Err(e) => hub_idx.send_mesh(&MeshMsg::Err {
            repo: repo_n,
            branch: branch_n,
            sha: idx_sha,
            reason: "index_failed".into(),
            detail: e,
        }),
    });
    let st = state.clone();
    let resp2 = resp.clone();
    let changed = resp.before != resp.after;
    let _ = tokio::task::spawn_blocking(move || {
        peer_hook::after_peer_apply(&st, &resp2, &[], None, if changed { Some(index_done) } else { None });
    })
    .await;

    if live || changed {
        if ack.len() == 40 {
            hub.send_mesh(&MeshMsg::Ack {
                repo: job.repo.clone(),
                branch: job.branch.clone(),
                sha: ack,
                ms: started.elapsed().as_millis() as u64,
            });
        }
    }
    info!(repo=%job.repo, branch=%job.branch, tip=%after, "irc_mesh: applied");
}

// ---------------------------------------------------------------------------------------------
// connection task
// ---------------------------------------------------------------------------------------------

/// Start the IRC mesh (call once from `main` after the router is built). Returns `false` when mesh
/// mode is off or credentials are missing.
pub fn spawn(state: AppState) -> bool {
    if !mesh_mode_active() {
        return false;
    }
    let Some(cfg) = MeshConfig::from_env() else {
        warn!("irc_mesh: RELAY_IRC_MESH=1 but RELAY_IRC_ACCOUNT / RELAY_IRC_PASSWORD missing");
        return false;
    };
    let (hub, out_rx, pull_rx) = MeshHub::new(cfg);
    if HUB.set(hub.clone()).is_err() {
        return false;
    }
    info!(account=%hub.cfg.account, addr=%hub.cfg.addr, channel=%hub.cfg.channel, "irc_mesh: starting");
    tokio::spawn(pull_worker(state.clone(), hub.clone(), pull_rx));
    tokio::spawn(connection_loop(state, hub, out_rx));
    true
}

async fn connection_loop(state: AppState, hub: Arc<MeshHub>, mut out_rx: mpsc::UnboundedReceiver<String>) {
    let mut backoff = Duration::from_secs(2);
    loop {
        // Anything queued while disconnected is stale (ACKs for dead waiters).
        while out_rx.try_recv().is_ok() {}
        let started = Instant::now();
        let res = run_session(&state, &hub, &mut out_rx).await;
        hub.set_connected(false);
        match res {
            Ok(()) => info!("irc_mesh: session ended"),
            Err(e) => warn!(error=%e, "irc_mesh: session error"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

fn b64_plain(account: &str, password: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("\0{account}\0{password}"))
}

async fn run_session(
    state: &AppState,
    hub: &Arc<MeshHub>,
    out_rx: &mut mpsc::UnboundedReceiver<String>,
) -> anyhow::Result<()> {
    let cfg = hub.cfg.clone();
    info!(addr=%cfg.addr, tls=%cfg.tls, "irc_mesh: connecting");
    // Prefer IPv4: Ergo listens on 0.0.0.0:6697; dual-stack DNS can stall on IPv6.
    let tcp = tokio::time::timeout(Duration::from_secs(10), tcp_connect_prefer_ipv4(&cfg.addr))
        .await
        .map_err(|_| anyhow::anyhow!("TCP connect timeout to {}", cfg.addr))??;
    let _ = tcp.set_nodelay(true);

    // Plain or TLS (+ optional CertFP client cert). Keep a single stream for the
    // registration burst (avoids rustls split write/read stalls), then split for the loop.
    let mut stream: Box<dyn IrcIo> = if cfg.tls {
        let host = cfg
            .tls_server_name
            .clone()
            .or_else(|| {
                cfg.addr
                    .rsplit_once(':')
                    .map(|(h, _)| h.to_string())
                    .filter(|h| !h.parse::<std::net::IpAddr>().is_ok())
            })
            .unwrap_or_else(|| "pub1.relaygateway.net".into());
        let connector =
            load_irc_native_tls_connector(cfg.client_cert.as_deref(), cfg.client_key.as_deref())?;
        let tls = tokio::time::timeout(Duration::from_secs(15), connector.connect(&host, tcp))
            .await
            .map_err(|_| anyhow::anyhow!("TLS handshake timeout to {}", cfg.addr))??;
        info!(%host, "irc_mesh: TLS handshake ok");
        Box::new(tls)
    } else {
        Box::new(tcp)
    };

    async fn send_io(stream: &mut Box<dyn IrcIo>, line: &str) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        stream.write_all(line.as_bytes()).await?;
        stream.write_all(b"\r\n").await?;
        stream.flush().await?;
        Ok(())
    }

    send_io(&mut stream, "CAP LS 302").await?;
    send_io(&mut stream, &format!("NICK {}", cfg.account)).await?;
    send_io(
        &mut stream,
        &format!(
            "USER relaymesh 0 * :relay mesh {}",
            cfg.node_fqdn.clone().unwrap_or_default()
        ),
    )
    .await?;

    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = BufReader::new(rd).lines();

    async fn send<W: AsyncWriteExt + Unpin>(wr: &mut W, line: &str) -> anyhow::Result<()> {
        wr.write_all(line.as_bytes()).await?;
        wr.write_all(b"\r\n").await?;
        wr.flush().await?;
        Ok(())
    }

    let want = ["sasl", "account-tag", "server-time", "message-tags", "batch", "draft/chathistory", "chathistory"];
    let mut offered: HashSet<String> = HashSet::new();
    let mut acked_caps: HashSet<String> = HashSet::new();
    let mut joined = false;
    let mut batches: HashMap<String, Vec<Inbound>> = HashMap::new();
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval(Duration::from_secs(60));
    ping.tick().await;
    let mut manifest_tick = tokio::time::interval(Duration::from_secs(cfg.manifest_secs));
    manifest_tick.tick().await;

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { anyhow::bail!("connection closed") };
                last_rx = Instant::now();
                let Some(l) = parse_irc_line(&line) else { continue };
                match l.command.as_str() {
                    "PING" => { send(&mut wr, &format!("PONG :{}", l.params.first().cloned().unwrap_or_default())).await?; }
                    "CAP" => {
                        let sub = l.params.get(1).map(|s| s.to_ascii_uppercase()).unwrap_or_default();
                        let list = l.params.last().cloned().unwrap_or_default();
                        match sub.as_str() {
                            "LS" => {
                                for c in list.split_whitespace() {
                                    offered.insert(c.split('=').next().unwrap_or(c).to_string());
                                }
                                let more = l.params.get(2).map(|p| p == "*").unwrap_or(false);
                                if !more {
                                    let req: Vec<&str> = want.iter().copied().filter(|c| offered.contains(*c)).collect();
                                    if !offered.contains("sasl") { anyhow::bail!("server does not offer SASL"); }
                                    send(&mut wr, &format!("CAP REQ :{}", req.join(" "))).await?;
                                }
                            }
                            "ACK" => {
                                for c in list.split_whitespace() { acked_caps.insert(c.to_string()); }
                                if acked_caps.contains("sasl") { send(&mut wr, "AUTHENTICATE PLAIN").await?; }
                                else { anyhow::bail!("SASL capability not acknowledged"); }
                            }
                            "NAK" => anyhow::bail!("CAP REQ rejected: {list}"),
                            _ => {}
                        }
                    }
                    "AUTHENTICATE" => {
                        if l.params.first().map(|p| p == "+").unwrap_or(false) {
                            send(&mut wr, &format!("AUTHENTICATE {}", b64_plain(&cfg.account, &cfg.password))).await?;
                        }
                    }
                    "900" | "903" => {
                        if l.command == "903" { send(&mut wr, "CAP END").await?; }
                    }
                    "902" | "904" | "905" | "906" | "907" => anyhow::bail!("SASL authentication failed ({})", l.command),
                    "001" => {
                        send(&mut wr, &format!("OPER {} {}", cfg.account, cfg.password)).await?;
                        send(&mut wr, &format!("JOIN {}", cfg.channel)).await?;
                    }
                    "473" | "474" | "475" | "477" => anyhow::bail!("cannot join {}: {}", cfg.channel, l.command),
                    "433" | "432" => anyhow::bail!("nick rejected ({})", l.command),
                    "JOIN" => {
                        let me = l.nick().map(|n| n.eq_ignore_ascii_case(&cfg.account)).unwrap_or(false);
                        if me && !joined {
                            joined = true;
                            hub.set_connected(true);
                            info!(account=%cfg.account, channel=%cfg.channel, "irc_mesh: joined");
                            let role = if crate::git::bare_repo_names(&state.repo_path).iter().any(|n| {
                                crate::git::publish_origin_record(&state.repo_path.join(format!("{n}.git")), cfg.node_fqdn.as_deref()).is_some()
                            }) { "publisher" } else { "replica" };
                            hub.send_hello(Some(role));
                            if acked_caps.contains("draft/chathistory") || acked_caps.contains("chathistory") {
                                send(&mut wr, &format!("CHATHISTORY LATEST {} * 150", cfg.channel)).await?;
                            }
                            // Ask the publisher for its current manifest (catches anything missed while down).
                            hub.send_mesh(&MeshMsg::Resync { node: cfg.account.clone() });
                            if role == "publisher" { hub.request_manifest(); }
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
                                    for inb in collapse_replay(items, &cfg.account) {
                                        handle_inbound(hub, &inb);
                                    }
                                }
                            }
                        }
                    }
                    "PRIVMSG" => {
                        let target = l.params.first().map(String::as_str).unwrap_or("");
                        if !target.eq_ignore_ascii_case(&cfg.channel) { continue; }
                        let text = l.params.get(1).cloned().unwrap_or_default();
                        let account = l.tags.get("account").cloned().unwrap_or_default();
                        let batch = l.tags.get("batch").cloned();
                        match batch {
                            Some(b) => {
                                if let Some(v) = batches.get_mut(&b) {
                                    v.push(Inbound { account, text, replay: true });
                                }
                            }
                            None => handle_inbound(hub, &Inbound { account, text, replay: false }),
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
                send(&mut wr, "PING :relay-mesh").await?;
            }
            _ = manifest_tick.tick(), if joined => {
                publish_manifest(state, hub).await;
            }
            _ = hub.manifest_now.notified(), if joined => {
                publish_manifest(state, hub).await;
            }
        }
    }
}

/// Anti-entropy: publish this node's catalog tips as `MANIFEST` line(s) (no-op for pure replicas).
async fn publish_manifest(state: &AppState, hub: &Arc<MeshHub>) {
    let root = state.repo_path.clone();
    let fqdn = hub.cfg.node_fqdn.clone();
    let tips = tokio::task::spawn_blocking(move || build_manifest_tips(&root, fqdn.as_deref()))
        .await
        .unwrap_or_default();
    if tips.is_empty() {
        return;
    }
    if let Ok(mut g) = hub.inner.lock() {
        g.last_manifest = Some(Instant::now());
    }
    let origin = hub.cfg.node_fqdn.clone().unwrap_or_default();
    if origin.is_empty() {
        debug!("irc_mesh: no node FQDN; skipping manifest");
        return;
    }
    let seq = hub.next_seq();
    for m in chunk_manifest(&origin, seq, &tips) {
        hub.send_mesh(&m);
    }
}

// ---------------------------------------------------------------------------------------------
// loopback HTTP API (hooks → gateway)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize)]
pub struct SyncRequest {
    pub repo: String,
    pub branch: String,
    pub sha: String,
    #[serde(default)]
    pub prev: Option<String>,
    /// Seconds to wait for replica ACKs (0 = announce only).
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

fn json_err(status: StatusCode, msg: &str) -> axum::response::Response {
    (status, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response()
}

/// `POST /internal/irc/sync` — loopback only. Publishes `SYNC` and (optionally) waits for ACKs.
pub async fn post_internal_irc_sync(
    State(state): State<AppState>,
    connect: Option<ConnectInfo<std::net::SocketAddr>>,
    headers: HeaderMap,
    Json(req): Json<SyncRequest>,
) -> axum::response::Response {
    if !peer_hook::is_internal_request(connect.map(|c| c.0), &headers) {
        return json_err(StatusCode::FORBIDDEN, "loopback only");
    }
    let Some(hub) = hub() else {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, "irc mesh not running");
    };
    let repo = match peer_hook::validate_repo_slug(&req.repo) {
        Ok(r) => r,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e),
    };
    if !valid_branch(&req.branch) || !is_hex(&req.sha, 40, 40) {
        return json_err(StatusCode::BAD_REQUEST, "invalid branch or sha");
    }
    let Some(origin) = hub.cfg.node_fqdn.clone().or_else(|| state.node_fqdn.clone()) else {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, "node FQDN not configured");
    };
    let wait = Duration::from_secs(
        req.wait_secs
            .unwrap_or_else(crate::post_push_sync::mesh_sync_wait_secs)
            .min(300),
    );
    let expected = if wait.is_zero() { Vec::new() } else { expected_replica_accounts() };
    let out = hub
        .announce_and_wait(&repo, &req.branch, &req.sha, req.prev.as_deref(), &origin, &expected, wait)
        .await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": out.status == "success",
            "status": out.status,
            "connected": out.connected,
            "timed_out": out.timed_out,
            "acked": out.acked,
            "indexed": out.indexed,
            "pending": out.pending,
            "errors": out.errors,
            "expected": expected,
        })),
    )
        .into_response()
}

/// `GET /internal/irc/status` — loopback only. Connection state, known nodes, recent mesh events.
pub async fn get_internal_irc_status(
    connect: Option<ConnectInfo<std::net::SocketAddr>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !peer_hook::is_internal_request(connect.map(|c| c.0), &headers) {
        return json_err(StatusCode::FORBIDDEN, "loopback only");
    }
    let Some(hub) = hub() else {
        return Json(serde_json::json!({ "ok": true, "enabled": mesh_mode_active(), "running": false }))
            .into_response();
    };
    Json(serde_json::json!({
        "ok": true,
        "enabled": true,
        "running": true,
        "connected": hub.is_connected(),
        "account": hub.cfg.account,
        "channel": hub.cfg.channel,
        "nodes": hub.known_nodes(),
        "events": hub.recent_events(100),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------------------------
// client used by relay-hook-handler (separate process)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct AnnounceResponse {
    pub status: String,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub acked: Vec<String>,
    #[serde(default)]
    pub pending: Vec<String>,
    #[serde(default)]
    pub errors: Vec<AnnounceErr>,
    #[serde(default)]
    pub expected: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AnnounceErr {
    pub node: String,
    pub reason: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug)]
pub enum AnnounceError {
    /// Gateway loopback API not reachable (down / not listening) — caller may fall back to HTTP fan-out.
    Unreachable(String),
    /// Gateway answered but refused / failed.
    Failed(String),
}

fn internal_base() -> String {
    env_trim("RELAY_INTERNAL_URL").unwrap_or_else(|| {
        let port = env_trim("RELAY_HTTP_PORT").unwrap_or_else(|| "80".into());
        format!("http://127.0.0.1:{port}")
    })
}

/// Blocking client for hook processes: announce `SYNC` via the local gateway and wait for ACKs.
pub fn announce_blocking(
    repo: &str,
    branch: &str,
    sha: &str,
    prev: Option<&str>,
    wait_secs: u64,
) -> Result<AnnounceResponse, AnnounceError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(wait_secs + 15))
        .connect_timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| AnnounceError::Failed(e.to_string()))?;
    let url = format!("{}/internal/irc/sync", internal_base());
    let body = SyncRequest {
        repo: repo.to_string(),
        branch: branch.to_string(),
        sha: sha.to_string(),
        prev: prev.map(str::to_string),
        wait_secs: Some(wait_secs),
    };
    let resp = client.post(&url).json(&body).send().map_err(|e| {
        if e.is_connect() {
            AnnounceError::Unreachable(e.to_string())
        } else {
            AnnounceError::Failed(e.to_string())
        }
    })?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(AnnounceError::Failed(format!("HTTP {status}: {text}")));
    }
    serde_json::from_str::<AnnounceResponse>(&text)
        .map_err(|e| AnnounceError::Failed(format!("bad response: {e}: {text}")))
}

/// Convert an [`AnnounceResponse`] into the legacy hook-handler wait result.
pub fn to_wait_result(resp: &AnnounceResponse) -> crate::post_push_sync::MeshSyncWaitResult {
    use crate::post_push_sync::{MeshSyncStatus, MeshSyncWaitResult, PeerTipRow};
    let mut peers: Vec<PeerTipRow> = Vec::new();
    for n in &resp.acked {
        peers.push(PeerTipRow { host: n.clone(), sha: None, match_publisher: true, error: None });
    }
    for e in &resp.errors {
        peers.push(PeerTipRow {
            host: e.node.clone(),
            sha: None,
            match_publisher: false,
            error: Some(format!("{}: {}", e.reason, e.detail)),
        });
    }
    for n in &resp.pending {
        peers.push(PeerTipRow {
            host: n.clone(),
            sha: None,
            match_publisher: false,
            error: Some("no ACK on #relay".into()),
        });
    }
    let status = match resp.status.as_str() {
        "success" => MeshSyncStatus::Success,
        "partial" => MeshSyncStatus::Partial,
        _ => MeshSyncStatus::Fail,
    };
    MeshSyncWaitResult { status, peers, timed_out: resp.timed_out }
}

// ---------------------------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{Repository, Signature};

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn test_cfg(account: &str) -> MeshConfig {
        MeshConfig {
            addr: "127.0.0.1:0".into(),
            account: account.into(),
            password: "x".into(),
            channel: "#relay".into(),
            manifest_secs: 300,
            control_accounts: vec!["relay-ops".into()],
            node_fqdn: Some(format!("{account}.relaygateway.net")),
            tls: false,
            tls_server_name: None,
            client_cert: None,
            client_key: None,
        }
    }

    #[test]
    fn irc_line_with_tags_prefix_and_trailing() {
        let l = parse_irc_line(
            "@account=pub1;time=2026-01-01T00:00:00.000Z :pub1!~u@h PRIVMSG #relay :SYNC repo=a branch=main",
        )
        .unwrap();
        assert_eq!(l.tags.get("account").map(String::as_str), Some("pub1"));
        assert_eq!(l.nick(), Some("pub1"));
        assert_eq!(l.command, "PRIVMSG");
        assert_eq!(l.params, vec!["#relay", "SYNC repo=a branch=main"]);
        let p = parse_irc_line("PING :abc").unwrap();
        assert_eq!(p.command, "PING");
        assert_eq!(p.params, vec!["abc"]);
        assert!(parse_irc_line("").is_none());
    }

    #[test]
    fn mesh_messages_roundtrip() {
        let msgs = vec![
            MeshMsg::Sync {
                repo: "clevertree-site".into(),
                branch: "release".into(),
                sha: SHA_A.into(),
                prev: Some(SHA_B.into()),
                origin: "pub1.relaygateway.net".into(),
                seq: 7,
            },
            MeshMsg::Sync {
                repo: "r".into(),
                branch: "main".into(),
                sha: SHA_A.into(),
                prev: None,
                origin: "pub1.relaygateway.net".into(),
                seq: 1,
            },
            MeshMsg::Ack { repo: "r".into(), branch: "main".into(), sha: SHA_A.into(), ms: 412 },
            MeshMsg::Index { repo: "r".into(), branch: "main".into(), sha: SHA_A.into(), ms: 1830 },
            MeshMsg::Err {
                repo: "r".into(),
                branch: "main".into(),
                sha: SHA_A.into(),
                reason: "non_ff_replica_ahead".into(),
                detail: "local_abc_vs_peer_def".into(),
            },
            MeshMsg::Hello { role: "replica".into(), ver: "0.3.15".into() },
            MeshMsg::Resync { node: "*".into() },
            MeshMsg::SiCacheWarm {
                template_id: "os.demo.custom".into(),
                schema: "1".into(),
            },
            MeshMsg::SiCacheInvalidate {
                template_id: "os.demo.custom".into(),
            },
        ];
        for m in msgs {
            let t = m.to_text();
            assert!(t.len() <= MAX_LINE);
            assert_eq!(parse_mesh_text(&t).as_ref(), Some(&m), "{t}");
        }
    }

    #[test]
    fn err_detail_keeps_spaces_and_bad_input_is_rejected() {
        let t = format!("ERR repo=r branch=main sha={SHA_A} reason=fetch_failed detail=could not reach peer");
        match parse_mesh_text(&t).unwrap() {
            MeshMsg::Err { detail, reason, .. } => {
                assert_eq!(reason, "fetch_failed");
                assert_eq!(detail, "could not reach peer");
            }
            other => panic!("{other:?}"),
        }
        // Injection / malformed fields never parse.
        assert!(parse_mesh_text("SYNC repo=../x branch=main sha=aa origin=pub1.x").is_none());
        assert!(parse_mesh_text(&format!("SYNC repo=r branch=a/b sha={SHA_A} origin=pub1.x")).is_none());
        assert!(parse_mesh_text(&format!("SYNC repo=r branch=main sha={SHA_A} origin=evil.com:22")).is_none());
        assert!(parse_mesh_text("pub1 | info | caddy | {\"level\":\"error\"}").is_none());
    }

    #[test]
    fn manifest_chunks_fit_irc_line_and_roundtrip() {
        let tips: Vec<ManifestTip> = (0..40)
            .map(|i| ManifestTip {
                repo: format!("some-long-repository-name-{i}"),
                branch: "release".into(),
                sha12: "0123456789ab".into(),
            })
            .collect();
        let chunks = chunk_manifest("pub1.relaygateway.net", 9, &tips);
        assert!(chunks.len() > 1);
        let mut total = 0;
        for c in &chunks {
            let t = c.to_text();
            assert!(t.len() <= MAX_LINE, "{}", t.len());
            match parse_mesh_text(&t).unwrap() {
                MeshMsg::Manifest { tips, parts, .. } => {
                    assert_eq!(parts as usize, chunks.len());
                    total += tips.len();
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(total, tips.len());
    }

    #[test]
    fn trust_requires_account_matching_origin() {
        assert!(trusted_origin("pub1", "pub1.relaygateway.net", "mesh1"));
        assert!(!trusted_origin("mesh2", "pub1.relaygateway.net", "mesh1"), "spoofed origin");
        assert!(!trusted_origin("", "pub1.relaygateway.net", "mesh1"), "no account tag");
        assert!(!trusted_origin("mesh1", "mesh1.relaygateway.net", "mesh1"), "own echo");
        assert_eq!(short_name("PUB1.relaygateway.net."), "pub1");
    }

    #[test]
    fn inbound_sync_routes_only_trusted_senders() {
        let (hub, _out, mut pulls) = MeshHub::new(test_cfg("mesh1"));
        let text = format!(
            "SYNC repo=clevertree-site branch=release sha={SHA_A} prev=- origin=pub1.relaygateway.net seq=1"
        );
        handle_inbound(&hub, &Inbound { account: "mesh2".into(), text: text.clone(), replay: false });
        assert!(pulls.try_recv().is_err(), "mesh2 must not be able to trigger pulls from pub1");
        handle_inbound(&hub, &Inbound { account: String::new(), text: text.clone(), replay: false });
        assert!(pulls.try_recv().is_err(), "untagged message ignored");
        handle_inbound(&hub, &Inbound { account: "pub1".into(), text, replay: false });
        let job = pulls.try_recv().expect("pub1 SYNC accepted");
        assert_eq!(job.repo, "clevertree-site");
        assert_eq!(job.source, PullSource::Live);
    }

    #[test]
    fn resync_from_late_joiner_is_answered_with_hello() {
        let (hub, mut out, _pulls) = MeshHub::new(test_cfg("node-a"));
        let resync = |account: &str, replay: bool| Inbound {
            account: account.into(),
            text: "RESYNC node=node-b".into(),
            replay,
        };
        handle_inbound(&hub, &resync("node-b", false));
        assert!(out.try_recv().is_err(), "no HELLO before we have joined with a role");

        hub.send_hello(Some("replica"));
        assert!(out.try_recv().unwrap().contains("HELLO role=replica"));
        hub.inner.lock().unwrap().last_hello = None;

        handle_inbound(&hub, &resync("node-b", true));
        handle_inbound(&hub, &resync("node-a", false));
        assert!(out.try_recv().is_err(), "replayed and own RESYNC are ignored");

        handle_inbound(&hub, &resync("node-b", false));
        let line = out.try_recv().expect("HELLO answer");
        assert!(line.starts_with("PRIVMSG #relay :HELLO role=replica ver="), "{line}");
        handle_inbound(&hub, &resync("node-c", false));
        assert!(out.try_recv().is_err(), "HELLO answers are rate limited");
    }

    #[test]
    fn replay_collapses_to_latest_sync_per_branch() {
        let mk = |sha: &str| Inbound {
            account: "pub1".into(),
            text: format!("SYNC repo=r branch=main sha={sha} prev=- origin=pub1.relaygateway.net seq=1"),
            replay: true,
        };
        let out = collapse_replay(vec![mk(SHA_A), mk(SHA_B)], "mesh1");
        assert_eq!(out.len(), 1);
        assert!(out[0].text.contains(SHA_B));
    }

    #[tokio::test]
    async fn announce_waits_for_every_replica_ack() {
        let (hub, mut out, _pulls) = MeshHub::new(test_cfg("pub1"));
        hub.set_connected(true);
        let hub2 = hub.clone();
        let task = tokio::spawn(async move {
            hub2.announce_and_wait(
                "r",
                "main",
                SHA_A,
                None,
                "pub1.relaygateway.net",
                &["mesh1".into(), "mesh2".into()],
                Duration::from_secs(5),
            )
            .await
        });
        let line = out.recv().await.unwrap();
        assert!(line.starts_with("PRIVMSG #relay :SYNC repo=r branch=main"), "{line}");
        let ack = |ms| MeshMsg::Ack { repo: "r".into(), branch: "main".into(), sha: SHA_A.into(), ms };
        hub.record_response("mesh1", &ack(10));
        hub.record_response("mallory", &ack(1)); // not an expected node: cannot satisfy the wait
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished());
        hub.record_response("mesh2", &ack(20));
        let o = task.await.unwrap();
        assert_eq!(o.status, "success");
        assert_eq!(o.acked, vec!["mallory", "mesh1", "mesh2"]);
        assert!(o.pending.is_empty() && !o.timed_out);
    }

    #[tokio::test]
    async fn announce_reports_non_ff_error_and_timeout() {
        let (hub, _out, _pulls) = MeshHub::new(test_cfg("pub1"));
        hub.set_connected(true);
        let hub2 = hub.clone();
        let task = tokio::spawn(async move {
            hub2.announce_and_wait(
                "r",
                "main",
                SHA_A,
                None,
                "pub1.relaygateway.net",
                &["mesh1".into(), "mesh2".into()],
                Duration::from_millis(600),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        hub.record_response(
            "mesh1",
            &MeshMsg::Err {
                repo: "r".into(),
                branch: "main".into(),
                sha: SHA_A.into(),
                reason: "non_ff_replica_ahead".into(),
                detail: "x".into(),
            },
        );
        let o = task.await.unwrap();
        assert_eq!(o.status, "fail");
        assert!(o.timed_out);
        assert_eq!(o.errors.len(), 1);
        assert_eq!(o.errors[0].reason, "non_ff_replica_ahead");
        assert_eq!(o.pending, vec!["mesh2"]);
        let wr = to_wait_result(&AnnounceResponse {
            status: o.status.clone(),
            connected: true,
            timed_out: o.timed_out,
            acked: o.acked.clone(),
            pending: o.pending.clone(),
            errors: o
                .errors
                .iter()
                .map(|e| AnnounceErr { node: e.node.clone(), reason: e.reason.clone(), detail: e.detail.clone() })
                .collect(),
            expected: vec![],
        });
        assert_eq!(wr.status, crate::post_push_sync::MeshSyncStatus::Fail);
        assert_eq!(wr.peers.len(), 2);
    }

    #[tokio::test]
    async fn announce_fails_fast_when_disconnected() {
        let (hub, _out, _pulls) = MeshHub::new(test_cfg("pub1"));
        let o = hub
            .announce_and_wait("r", "main", SHA_A, None, "pub1.x", &["mesh1".into()], Duration::from_secs(5))
            .await;
        assert_eq!(o.status, "fail");
        assert!(!o.connected);
        assert_eq!(o.errors[0].reason, "irc_disconnected");
    }

    fn commit(repo: &Repository, parent: Option<git2::Oid>, msg: &str) -> git2::Oid {
        let sig = Signature::now("a", "a@a").unwrap();
        let tree = repo.find_tree(repo.treebuilder(None).unwrap().write().unwrap()).unwrap();
        let parents: Vec<git2::Commit> = parent.map(|p| repo.find_commit(p).unwrap()).into_iter().collect();
        let refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(None, &sig, &sig, msg, &tree, &refs).unwrap()
    }

    #[test]
    fn classify_local_detects_up_to_date_ahead_and_behind() {
        let td = tempfile::tempdir().unwrap();
        let bare = td.path().join("r.git");
        let repo = Repository::init_bare(&bare).unwrap();
        let c1 = commit(&repo, None, "1");
        let c2 = commit(&repo, Some(c1), "2");
        repo.reference("refs/heads/main", c2, true, "t").unwrap();

        assert_eq!(classify_local(&bare, "main", &c2.to_string()), LocalState::UpToDate);
        assert_eq!(classify_local(&bare, "main", &c2.to_string()[..12]), LocalState::UpToDate);
        assert_eq!(classify_local(&bare, "main", &c1.to_string()), LocalState::Ahead);
        assert_eq!(classify_local(&bare, "main", &c1.to_string()[..12]), LocalState::Ahead);
        let unknown = "c".repeat(40);
        assert_eq!(classify_local(&bare, "main", &unknown), LocalState::NeedFetch);
        assert_eq!(classify_local(&bare, "other", &c1.to_string()), LocalState::NeedFetch);
    }

    #[test]
    fn fetch_failure_reasons_are_stable() {
        let o = |s: &str| err_reason(&PeerFetchError::Other(s.into())).0;
        assert_eq!(o("non-fast-forward (replica_ahead): local a vs peer b"), "non_ff_replica_ahead");
        assert_eq!(o("non-fast-forward (diverged): local a vs peer b"), "diverged");
        assert_eq!(o("bare repository x.git not found"), "no_bare");
        assert_eq!(o("fetch: connection refused"), "fetch_failed");
        assert_eq!(o("peer fetch timed out after 60s"), "fetch_timeout");
    }
}
