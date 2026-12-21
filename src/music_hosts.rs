//! Registry of music players that announced themselves, so the gateway can send them signed `/control`
//! commands. Kept in a small file beside `devices.json` (`CLEVOS_MUSIC_HOSTS_PATH`) so the gateway and relay-ops, which
//! both drive players, see the same list. A device re-announces about once a minute and a host that stops
//! announcing drops off after [`TTL_SECS`].
//!
//! The address is attacker-influenced (any paired device may register), so it is validated: a private
//! IPv4 literal and the music LAN port only. The gateway will therefore never be steered at a public
//! host or at another service port on the LAN (SSRF guard).

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Mutex;

pub const TTL_SECS: u64 = 180;
pub const CONTROL_PORT: u16 = 47871;
const MAX_HOSTS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub key_id: String,
    pub account: String,
    pub name: String,
    pub device_id: String,
    pub addr: Ipv4Addr,
    pub port: u16,
    pub seen: u64,
}

impl Host {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}:{}{path}", self.addr, self.port)
    }
}

/// True for the address ranges a LAN player can have (RFC 1918 and link-local).
pub fn is_lan_addr(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

static LOCK: Mutex<()> = Mutex::new(());

pub fn default_path() -> PathBuf {
    std::env::var("CLEVOS_MUSIC_HOSTS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::clevos_auth::default_state_path().with_file_name("music-hosts.json"))
}

fn load(path: &PathBuf) -> Vec<Host> {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Record (or refresh) the host announced by the device `key_id` of `account`.
pub fn register(key_id: &str, account: &str, name: &str, device_id: &str, addr: &str, port: u64, now: u64) -> Result<(), String> {
    register_at(&default_path(), key_id, account, name, device_id, addr, port, now)
}

#[allow(clippy::too_many_arguments)]
pub fn register_at(path: &PathBuf, key_id: &str, account: &str, name: &str, device_id: &str, addr: &str, port: u64, now: u64) -> Result<(), String> {
    let ip: Ipv4Addr = addr.trim().parse().map_err(|_| "addr must be an IPv4 address".to_string())?;
    if !is_lan_addr(ip) {
        return Err("addr must be a private LAN address".into());
    }
    if port != CONTROL_PORT as u64 {
        return Err(format!("port must be {CONTROL_PORT}"));
    }
    let clean = |s: &str, n: usize| s.chars().filter(|c| !c.is_control()).take(n).collect::<String>();
    let _g = LOCK.lock().map_err(|_| "registry busy".to_string())?;
    let mut hosts = load(path);
    hosts.retain(|h| now.saturating_sub(h.seen) <= TTL_SECS && h.key_id != key_id);
    if hosts.len() >= MAX_HOSTS {
        return Err("too many hosts".into());
    }
    hosts.push(Host { key_id: key_id.to_string(), account: account.to_ascii_lowercase(), name: clean(name, 60), device_id: clean(device_id, 80), addr: ip, port: CONTROL_PORT, seen: now });
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&hosts).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Live hosts. `account` limits the list to one account's devices (`None` = all, for admins).
pub fn list(account: Option<&str>, now: u64) -> Vec<Host> {
    list_at(&default_path(), account, now)
}

pub fn list_at(path: &PathBuf, account: Option<&str>, now: u64) -> Vec<Host> {
    let want = account.map(str::to_ascii_lowercase);
    let mut v: Vec<Host> = load(path).into_iter().filter(|h| now.saturating_sub(h.seen) <= TTL_SECS && want.as_ref().map_or(true, |w| &h.account == w)).collect();
    v.sort_by(|a, b| a.name.cmp(&b.name).then(a.key_id.cmp(&b.key_id)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lan_addresses_on_the_music_port_register() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("music-hosts.json");
        assert!(register_at(&p, "k1", "Ari", "Phone", "dev-1", "10.0.0.7", 47871, 100).is_ok());
        assert!(register_at(&p, "k2", "ari", "x", "d", "8.8.8.8", 47871, 100).is_err());
        assert!(register_at(&p, "k2", "ari", "x", "d", "127.0.0.1", 47871, 100).is_err());
        assert!(register_at(&p, "k2", "ari", "x", "d", "10.0.0.7", 22, 100).is_err());
        assert!(register_at(&p, "k2", "ari", "x", "d", "example.com", 47871, 100).is_err());
        let mine = list_at(&p, Some("ARI"), 120);
        assert!(mine.iter().any(|h| h.key_id == "k1" && h.url("/control") == "http://10.0.0.7:47871/control"));
        // Re-announcing replaces, it does not duplicate.
        assert!(register_at(&p, "k1", "ari", "Phone", "dev-1", "10.0.0.8", 47871, 130).is_ok());
        assert_eq!(list_at(&p, None, 140).len(), 1);
        assert!(list_at(&p, Some("ari"), 130 + TTL_SECS + 1).is_empty());
    }
}
