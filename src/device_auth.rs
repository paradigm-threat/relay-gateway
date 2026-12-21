//! Device keys, pairing and `Relay-Sig` request authentication.
//!
//! Identity is the Ergo SASL account; a device is an ed25519 key bound to one account by pairing. Pairing is
//! device-code style: the device generates its key, asks `POST /api/pair/start` for a one-time code (valid five
//! minutes), and the account owner approves it either by DMing `pair <code>` to relay-ops (the SASL account of
//! the DM is the identity) or from the signed-in web (`POST /api/pair/approve`). Nothing is shared in advance
//! and nothing secret crosses the wire: the server stores only public keys.
//!
//! Writes then carry `Authorization: Relay-Sig keyId, ts, nonce, sig` (spec and test vectors in
//! `clevertree-components` `ct-music-core/src/device.rs` and `fixtures/music/api/device.json`). The gateway
//! maps keyId -> account and applies the repo's `access` block ([`crate::access`]). The gateway also has its own
//! key: playback control of a device is a request signed by it, and a device pins that key when it pairs.
//!
//! State lives beside the auth state (`CLEVOS_DEVICES_STATE_PATH`, default `devices.json` next to
//! `clevos-auth.json`), never in git. Every call re-reads the file, so relay-ops (IRC approval) and the gateway
//! (verification) can run as separate processes on one host sharing it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine as _;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::clevos_auth::{default_state_path, now_secs, random_bytes, write_private};

pub const SCHEME: &str = "Relay-Sig";
pub const CANON_VERSION: &str = "RELAY-SIG-V1";
pub const MAX_SKEW_SECS: i64 = 300;
pub const PAIR_TTL_SECS: u64 = 300;
const MAX_PENDING: usize = 200;
const MAX_DEVICES_PER_ACCOUNT: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Device {
    pub key_id: String,
    pub public_key: String,
    pub account: String,
    pub name: String,
    pub created_at: u64,
    #[serde(default)]
    pub last_used: u64,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairReq {
    code: String,
    public_key: String,
    name: String,
    expires_at: u64,
    /// Set when approved; the device then claims it by polling.
    approved_by: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    devices: HashMap<String, Device>,
    #[serde(default)]
    pairs: HashMap<String, PairReq>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairApproval {
    Approved { key_id: String, name: String },
    /// Code never issued (another process may own it) or already used.
    Unknown,
    Expired,
    /// The account already has the maximum number of devices.
    TooMany,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairState {
    Pending,
    Approved { key_id: String, account: String },
    Expired,
}

/// Who a verified `Relay-Sig` request is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub account: String,
    pub key_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFail {
    /// No `Relay-Sig` authorization header at all.
    Absent,
    Malformed,
    UnknownKey,
    Revoked,
    Stale,
    Replay,
    BadSignature,
}

impl std::fmt::Display for AuthFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AuthFail::Absent => "no Relay-Sig authorization",
            AuthFail::Malformed => "malformed Relay-Sig header",
            AuthFail::UnknownKey => "unknown device key (pair this device first)",
            AuthFail::Revoked => "device key was revoked",
            AuthFail::Stale => "timestamp outside the allowed window",
            AuthFail::Replay => "nonce already used",
            AuthFail::BadSignature => "signature does not verify",
        })
    }
}

pub struct DeviceStore {
    path: PathBuf,
    seed_path: PathBuf,
    nonces: HashMap<(String, String), u64>,
}

fn key_id_of(public_key: &[u8]) -> String {
    hex::encode(Sha256::digest(public_key))[..16].to_string()
}

/// The exact text that is signed (mirrors `ct-music-core::device::canonical`).
pub fn canonical(method: &str, path: &str, body: &[u8], ts: i64, nonce: &str) -> String {
    format!("{CANON_VERSION}\n{}\n{path}\n{}\n{ts}\n{nonce}", method.to_ascii_uppercase(), hex::encode(Sha256::digest(body)))
}

struct Parsed {
    key_id: String,
    ts: i64,
    nonce: String,
    sig: Vec<u8>,
}

fn parse_header(h: &str) -> Option<Parsed> {
    let rest = h.trim().strip_prefix(SCHEME)?.trim_start();
    let (mut key, mut ts, mut nonce, mut sig) = (None, None, None, None);
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=')?;
        let v = v.trim().strip_prefix('"')?.strip_suffix('"')?;
        match k.trim() {
            "keyId" => key = Some(v.to_string()),
            "ts" => ts = v.parse::<i64>().ok(),
            "nonce" => nonce = Some(v.to_string()),
            "sig" => sig = B64.decode(v).ok(),
            _ => {}
        }
    }
    let nonce = nonce.filter(|n| !n.is_empty() && n.len() <= 64 && n.bytes().all(|b| b.is_ascii_alphanumeric()))?;
    Some(Parsed { key_id: key?, ts: ts?, nonce, sig: sig? })
}

impl DeviceStore {
    pub fn global() -> &'static Mutex<DeviceStore> {
        static STORE: OnceLock<Mutex<DeviceStore>> = OnceLock::new();
        STORE.get_or_init(|| Mutex::new(Self::load_default()))
    }

    pub fn load_default() -> Self {
        let path = std::env::var("CLEVOS_DEVICES_STATE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| default_state_path().with_file_name("devices.json"));
        Self::open(path)
    }

    pub fn open(path: PathBuf) -> Self {
        let seed_path = path.with_file_name("gateway-ed25519.seed");
        Self { path, seed_path, nonces: HashMap::new() }
    }

    fn load(&self) -> StateFile {
        std::fs::read_to_string(&self.path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self, st: &StateFile) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(st) {
            let tmp = self.path.with_extension("json.tmp");
            write_private(&tmp, json.as_bytes());
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    // ------------------------------------------------------------ pairing

    /// Start pairing for a device that holds `public_key_b64` (32-byte ed25519, base64url). Returns the code
    /// and its lifetime.
    pub fn start_pair(&mut self, public_key_b64: &str, name: &str) -> Result<(String, u64), &'static str> {
        let pk = B64.decode(public_key_b64.trim()).map_err(|_| "public_key must be base64url")?;
        if pk.len() != 32 {
            return Err("public_key must be a 32-byte ed25519 key");
        }
        let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
        let mut st = self.load();
        let now = now_secs();
        st.pairs.retain(|_, p| p.expires_at >= now);
        if st.pairs.len() >= MAX_PENDING {
            return Err("too many pending pairings; try again in a few minutes");
        }
        // One pending code per key: a retry replaces the old one.
        st.pairs.retain(|_, p| p.public_key != public_key_b64.trim());
        let code = hex::encode(random_bytes(4)).to_ascii_uppercase();
        st.pairs.insert(
            code.clone(),
            PairReq { code: code.clone(), public_key: public_key_b64.trim().to_string(), name, expires_at: now + PAIR_TTL_SECS, approved_by: None },
        );
        self.save(&st);
        Ok((code, PAIR_TTL_SECS))
    }

    /// `account` is the authenticated identity of whoever approves (IRC SASL account or web session).
    pub fn approve_pair(&mut self, code: &str, account: &str) -> PairApproval {
        let code = code.trim().to_ascii_uppercase();
        let account = account.trim().to_ascii_lowercase();
        let mut st = self.load();
        let now = now_secs();
        let Some(req) = st.pairs.get(&code).cloned() else { return PairApproval::Unknown };
        if req.approved_by.is_some() {
            return PairApproval::Unknown;
        }
        if req.expires_at < now {
            st.pairs.remove(&code);
            self.save(&st);
            return PairApproval::Expired;
        }
        let pk = B64.decode(&req.public_key).unwrap_or_default();
        let key_id = key_id_of(&pk);
        if st.devices.values().filter(|d| d.account == account && !d.revoked).count() >= MAX_DEVICES_PER_ACCOUNT {
            return PairApproval::TooMany;
        }
        st.devices.insert(
            key_id.clone(),
            Device { key_id: key_id.clone(), public_key: req.public_key.clone(), account: account.clone(), name: req.name.clone(), created_at: now, last_used: 0, revoked: false },
        );
        if let Some(p) = st.pairs.get_mut(&code) {
            p.approved_by = Some(account);
        }
        self.save(&st);
        PairApproval::Approved { key_id, name: req.name }
    }

    /// The device polls with its code and key. Approved pairings are consumed (single use).
    pub fn poll_pair(&mut self, code: &str, public_key_b64: &str) -> PairState {
        let code = code.trim().to_ascii_uppercase();
        let mut st = self.load();
        let now = now_secs();
        let Some(req) = st.pairs.get(&code).cloned() else { return PairState::Expired };
        if req.public_key != public_key_b64.trim() {
            return PairState::Expired;
        }
        if let Some(account) = req.approved_by {
            st.pairs.remove(&code);
            self.save(&st);
            let key_id = key_id_of(&B64.decode(&req.public_key).unwrap_or_default());
            return PairState::Approved { key_id, account };
        }
        if req.expires_at < now {
            st.pairs.remove(&code);
            self.save(&st);
            return PairState::Expired;
        }
        PairState::Pending
    }

    // ------------------------------------------------------------ devices

    pub fn list(&self, account: Option<&str>) -> Vec<Device> {
        let want = account.map(|a| a.trim().to_ascii_lowercase());
        let mut out: Vec<Device> = self.load().devices.into_values().filter(|d| !d.revoked && want.as_ref().map_or(true, |w| &d.account == w)).collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.key_id.cmp(&b.key_id)));
        out
    }

    /// Revoke one device. `by` must be the device's account, unless `admin`.
    pub fn revoke(&mut self, key_id: &str, by: &str, admin: bool) -> bool {
        let mut st = self.load();
        let by = by.trim().to_ascii_lowercase();
        match st.devices.get_mut(key_id.trim()) {
            Some(d) if !d.revoked && (admin || d.account == by) => {
                d.revoked = true;
                self.save(&st);
                true
            }
            _ => false,
        }
    }

    // ------------------------------------------------------------ request auth

    /// Verify `Authorization: Relay-Sig ...` for one request. `now` is unix seconds.
    pub fn authenticate(&mut self, auth_header: Option<&str>, method: &str, path: &str, body: &[u8], now: i64) -> Result<DeviceIdentity, AuthFail> {
        let h = auth_header.ok_or(AuthFail::Absent)?;
        if !h.trim_start().starts_with(SCHEME) {
            return Err(AuthFail::Absent);
        }
        let p = parse_header(h).ok_or(AuthFail::Malformed)?;
        let st = self.load();
        let dev = st.devices.get(&p.key_id).ok_or(AuthFail::UnknownKey)?.clone();
        if dev.revoked {
            return Err(AuthFail::Revoked);
        }
        if (now - p.ts).abs() > MAX_SKEW_SECS {
            return Err(AuthFail::Stale);
        }
        let pk = B64.decode(&dev.public_key).map_err(|_| AuthFail::Malformed)?;
        UnparsedPublicKey::new(&ED25519, &pk)
            .verify(canonical(method, path, body, p.ts, &p.nonce).as_bytes(), &p.sig)
            .map_err(|_| AuthFail::BadSignature)?;
        // Only a request that verified may burn a nonce, so garbage cannot fill the cache.
        let horizon = now.max(0) as u64;
        self.nonces.retain(|_, exp| *exp >= horizon);
        let k = (p.key_id.clone(), p.nonce.clone());
        if self.nonces.contains_key(&k) {
            return Err(AuthFail::Replay);
        }
        self.nonces.insert(k, horizon + 2 * MAX_SKEW_SECS as u64);
        Ok(DeviceIdentity { account: dev.account, key_id: dev.key_id, name: dev.name })
    }

    // ------------------------------------------------------------ the gateway's own key

    fn gateway_key(&self) -> Option<Ed25519KeyPair> {
        let seed = std::fs::read_to_string(&self.seed_path).ok().and_then(|s| hex::decode(s.trim()).ok()).filter(|b| b.len() == 32).unwrap_or_else(|| {
            let s = random_bytes(32);
            if let Some(parent) = self.seed_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            write_private(&self.seed_path, hex::encode(&s).as_bytes());
            s
        });
        Ed25519KeyPair::from_seed_unchecked(&seed).ok()
    }

    /// `(public_key_b64, key_id)` of this gateway; devices pin it when they pair.
    pub fn gateway_public(&self) -> Option<(String, String)> {
        let kp = self.gateway_key()?;
        let pk = kp.public_key().as_ref().to_vec();
        Some((B64.encode(&pk), key_id_of(&pk)))
    }

    /// `Authorization` value for a request the gateway sends to a device (`/control`).
    pub fn sign_as_gateway(&self, method: &str, path: &str, body: &[u8], ts: i64, nonce: &str) -> Option<String> {
        let kp = self.gateway_key()?;
        let sig = kp.sign(canonical(method, path, body, ts, nonce).as_bytes());
        Some(format!(r#"{SCHEME} keyId="{}", ts="{ts}", nonce="{nonce}", sig="{}""#, key_id_of(kp.public_key().as_ref()), B64.encode(sig.as_ref())))
    }
}

/// Fresh nonce for gateway-signed requests.
pub fn new_nonce() -> String {
    hex::encode(random_bytes(12))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> DeviceStore {
        let dir = std::env::temp_dir().join(format!("relay-device-auth-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        DeviceStore::open(dir.join("devices.json"))
    }

    // Vectors from clevertree-components fixtures/music/api/device.json (seed = 07 x32, signed by ct-music-core).
    const PK: &str = "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw";
    const BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"music_next"}}"#;
    const HDR: &str = r#"Relay-Sig keyId="fe812c12f3ab4ce6", ts="1700000000", nonce="abc123", sig="bltkPWWwkTT8UFzZsQpnQTZBjI8br5SvRwbAmWFwwZO33PKDRfu3h4dcKS2KbCTMdq-5sl9JWcqT-3KXKMgyDQ""#;

    fn paired(s: &mut DeviceStore, account: &str) {
        let (code, ttl) = s.start_pair(PK, "kitchen phone").unwrap();
        assert_eq!(ttl, 300);
        assert_eq!(s.poll_pair(&code, PK), PairState::Pending);
        assert!(matches!(s.approve_pair(&code, account), PairApproval::Approved { .. }));
    }

    #[test]
    fn a_device_paired_by_an_account_authenticates_as_that_account() {
        let mut s = store("ok");
        paired(&mut s, "Clevertree");
        let id = s.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), 1_700_000_050).expect("verifies against the core's signature");
        assert_eq!((id.account.as_str(), id.key_id.as_str(), id.name.as_str()), ("clevertree", "fe812c12f3ab4ce6", "kitchen phone"));
    }

    #[test]
    fn requests_are_bound_to_method_path_body_time_and_nonce() {
        let mut s = store("bind");
        paired(&mut s, "clevertree");
        let t = 1_700_000_050;
        assert_eq!(s.authenticate(Some(HDR), "POST", "/control", BODY.as_bytes(), t), Err(AuthFail::BadSignature));
        assert_eq!(s.authenticate(Some(HDR), "POST", "/mcp", b"{}", t), Err(AuthFail::BadSignature));
        assert_eq!(s.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), t + 3600), Err(AuthFail::Stale));
        assert!(s.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), t).is_ok());
        assert_eq!(s.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), t), Err(AuthFail::Replay), "same nonce twice");
        assert_eq!(s.authenticate(Some("Bearer x"), "POST", "/mcp", b"", t), Err(AuthFail::Absent));
        assert_eq!(s.authenticate(None, "POST", "/mcp", b"", t), Err(AuthFail::Absent));
        assert_eq!(s.authenticate(Some("Relay-Sig keyId=\"x\""), "POST", "/mcp", b"", t), Err(AuthFail::Malformed));
    }

    #[test]
    fn unpaired_and_revoked_keys_are_refused() {
        let mut s = store("rev");
        assert_eq!(s.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), 1_700_000_050), Err(AuthFail::UnknownKey));
        paired(&mut s, "clevertree");
        assert!(!s.revoke("fe812c12f3ab4ce6", "mallory", false), "not the owner");
        let mut s2 = store("rev2");
        paired(&mut s2, "clevertree");
        assert!(s2.revoke("fe812c12f3ab4ce6", "ClevERtree", false));
        assert_eq!(s2.authenticate(Some(HDR), "POST", "/mcp", BODY.as_bytes(), 1_700_000_050), Err(AuthFail::Revoked));
        assert!(s2.list(Some("clevertree")).is_empty());
    }

    #[test]
    fn pair_codes_are_single_use_and_expire() {
        let mut s = store("codes");
        let (code, _) = s.start_pair(PK, "phone").unwrap();
        assert_eq!(s.approve_pair("NOPE0000", "clevertree"), PairApproval::Unknown);
        assert!(matches!(s.approve_pair(&code.to_ascii_lowercase(), "clevertree"), PairApproval::Approved { .. }));
        assert_eq!(s.approve_pair(&code, "mallory"), PairApproval::Unknown, "second approval of the same code");
        assert_eq!(s.poll_pair(&code, "AAAA"), PairState::Expired, "wrong key cannot claim");
        assert!(matches!(s.poll_pair(&code, PK), PairState::Approved { ref account, .. } if account == "clevertree"));
        assert_eq!(s.poll_pair(&code, PK), PairState::Expired, "claimed once");

        let (code2, _) = s.start_pair("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "other").unwrap();
        let mut st = s.load();
        st.pairs.get_mut(&code2).unwrap().expires_at = 1;
        s.save(&st);
        assert_eq!(s.approve_pair(&code2, "clevertree"), PairApproval::Expired);
        assert!(s.start_pair("short", "x").is_err());
    }

    #[test]
    fn the_gateway_signs_for_devices_and_the_core_scheme_checks_out() {
        let s = store("gw");
        let (pk, kid) = s.gateway_public().unwrap();
        assert_eq!(kid.len(), 16);
        let h = s.sign_as_gateway("POST", "/control", b"{\"cmd\":\"next\"}", 1_700_000_000, "n0nce").unwrap();
        let p = parse_header(&h).unwrap();
        assert_eq!(p.key_id, kid);
        let pkb = B64.decode(pk).unwrap();
        UnparsedPublicKey::new(&ED25519, &pkb).verify(canonical("POST", "/control", b"{\"cmd\":\"next\"}", 1_700_000_000, "n0nce").as_bytes(), &p.sig).unwrap();
        assert_eq!(s.gateway_public().unwrap().1, kid, "key persists");
    }
}
