//! ClevOS Shared Authentication & SSO core (WebAuthn/Passkeys + TOTP + IRC DM approval).
//!
//! Used by both `relay-gateway` and `relay-ops` to:
//! - Bind canonical Ergo IRC SASL accounts (`irc_account`) to Passkeys, TOTP, and recovery codes.
//! - Issue shared parent-domain `HttpOnly; Secure; SameSite=Lax` session cookies (`clevos_session`).
//! - Mint short-lived Bearer access tokens and handle OAuth2 Authorization Code + PKCE for
//!   desktop, Android, and localhost apps.

use axum::http::HeaderMap;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SESSION_COOKIE_NAME: &str = "clevos_session";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebAuthnCredential {
    pub credential_id: String,
    /// SubjectPublicKeyInfo DER (base64url) from `AuthenticatorAttestationResponse.getPublicKey()`.
    pub public_key_b64: String,
    /// COSE algorithm; only ES256 (-7) is accepted.
    #[serde(default)]
    pub alg: i64,
    /// Relying-party id (page host) the credential was created for.
    #[serde(default)]
    pub rp_id: String,
    pub sign_count: u32,
    #[serde(default)]
    pub transports: Vec<String>,
    #[serde(default)]
    pub label: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountRecord {
    pub irc_account: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub webauthn_credentials: Vec<WebAuthnCredential>,
    #[serde(default)]
    pub totp_secret_b32: Option<String>,
    #[serde(default)]
    pub recovery_codes_sha256: Vec<String>,
    /// Time step of the last accepted authenticator code, so a code works once.
    #[serde(default)]
    pub totp_last_step: Option<u64>,
    /// When recent wrong codes were entered. Saved, so a restart doesn't reset the limit.
    #[serde(default)]
    pub code_failures: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub irc_account: String,
    pub roles: Vec<String>,
    pub issued_at: u64,
    pub expires_at: u64,
    /// When the person last used a passkey. Renewed tokens keep the original time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passkey_at: Option<u64>,
}

/// Wrong codes allowed per window: 5 in 15 minutes, 20 in a day.
const CODE_LIMITS: [(u64, usize); 2] = [(15 * 60, 5), (24 * 60 * 60, 20)];
/// How recent a passkey sign-in must be to change how the account signs in.
const FRESH_SIGN_IN_S: u64 = 5 * 60;
const FIRST_STEP_TTL_S: u64 = 5 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeCheck {
    Accepted,
    Rejected,
    /// Too many wrong codes recently. Passkeys still work.
    Limited,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcChallenge {
    pub code: String,
    pub irc_account: String,
    pub approved: bool,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebAuthnChallenge {
    pub challenge_b64: String,
    pub irc_account: String,
    pub kind: String, // "register" | "login"
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkceAuthCode {
    pub code: String,
    pub irc_account: String,
    pub code_challenge: String,
    pub redirect_uri: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthStateFile {
    #[serde(default)]
    pub accounts: HashMap<String, AccountRecord>,
}

pub struct AuthStore {
    state_path: PathBuf,
    signing_secret: Vec<u8>,
    state: AuthStateFile,
    irc_challenges: HashMap<String, IrcChallenge>,
    webauthn_challenges: HashMap<String, WebAuthnChallenge>,
    pkce_codes: HashMap<String, PkceAuthCode>,
    /// Sign-ins that passed a first step and still need a code: token -> (account, expiry).
    first_steps: HashMap<String, (String, u64)>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Outcome of `!auth approve <code>` — `Unknown` lets a second relay-ops on the same
/// IRC account stay quiet about challenges it never issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrcApproval {
    Approved,
    Rejected,
    Unknown,
}

/// Browser origins allowed to run WebAuthn ceremonies and credentialed CORS against relay-ops:
/// `clevos.app`, `*.clevos.app`, loopback, plus comma-separated `RELAY_OPS_CORS_ORIGINS`.
pub fn origin_allowed(origin: &str) -> bool {
    let o = origin.trim().trim_end_matches('/');
    let extra = std::env::var("RELAY_OPS_CORS_ORIGINS").unwrap_or_default();
    if extra
        .split(',')
        .map(|e| e.trim().trim_end_matches('/'))
        .any(|e| !e.is_empty() && e == o)
    {
        return true;
    }
    let host = origin_host(o);
    host == "clevos.app" || host.ends_with(".clevos.app") || host == "127.0.0.1" || host == "localhost"
}

fn origin_host(origin: &str) -> &str {
    origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or("")
        .split(['/', ':'])
        .next()
        .unwrap_or("")
}

fn b64_decode_any(s: &str) -> Option<Vec<u8>> {
    let norm: String = s
        .trim()
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(norm).ok()
}

/// Uncompressed P-256 point from an ES256 SubjectPublicKeyInfo (91-byte DER).
fn p256_point_from_spki(spki: &[u8]) -> Option<&[u8]> {
    const PREFIX: [u8; 26] = [
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
    ];
    if spki.len() != 91 || spki[..26] != PREFIX || spki[26] != 0x04 {
        return None;
    }
    Some(&spki[26..])
}

/// Parsed + checked `clientDataJSON` (type, challenge, origin). Returns the origin.
fn check_client_data(raw: &[u8], want_type: &str, challenge_b64: &str) -> Result<String, &'static str> {
    let v: serde_json::Value = serde_json::from_slice(raw).map_err(|_| "bad_client_data")?;
    if v.get("type").and_then(|t| t.as_str()) != Some(want_type) {
        return Err("bad_client_data_type");
    }
    let ch = v.get("challenge").and_then(|t| t.as_str()).unwrap_or("");
    if ch.trim_end_matches('=') != challenge_b64 {
        return Err("challenge_mismatch");
    }
    let origin = v.get("origin").and_then(|t| t.as_str()).unwrap_or("").to_string();
    if !origin_allowed(&origin) {
        return Err("origin_not_allowed");
    }
    Ok(origin)
}

pub(crate) fn default_state_path() -> PathBuf {
    let system = PathBuf::from("/opt/relay/state");
    if system.is_dir() {
        return system.join("clevos-auth.json");
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("relay-ops/clevos-auth.json")
}

/// `CLEVOS_AUTH_SECRET`, else a random secret persisted (0600) beside the state file.
fn load_or_create_secret(state_path: &std::path::Path) -> Vec<u8> {
    if let Ok(s) = std::env::var("CLEVOS_AUTH_SECRET") {
        if s.trim().len() >= 16 {
            return s.trim().as_bytes().to_vec();
        }
    }
    let path = state_path.with_file_name("clevos-auth.secret");
    if let Ok(s) = std::fs::read_to_string(&path) {
        if s.trim().len() >= 32 {
            return s.trim().as_bytes().to_vec();
        }
    }
    let secret = hex::encode(random_bytes(32));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    write_private(&path, secret.as_bytes());
    secret.into_bytes()
}

pub(crate) fn write_private(path: &std::path::Path, data: &[u8]) {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
        {
            let _ = f.write_all(data);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(path, data);
    }
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

pub(crate) fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    // Fallback deterministic-free mix using time + pid
    let mut h = Sha256::new();
    h.update(now_secs().to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    let d = h.finalize();
    for (i, b) in buf.iter_mut().enumerate() {
        *b = d[i % 32];
    }
    buf
}

fn base32_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        acc = (acc << 8) | (b as u32);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for ch in s.chars() {
        if ch == '=' || ch.is_whitespace() || ch == '-' {
            continue;
        }
        let v = match ch.to_ascii_uppercase() {
            'A'..='Z' => (ch.to_ascii_uppercase() as u32) - ('A' as u32),
            '2'..='7' => (ch as u32) - ('2' as u32) + 26,
            _ => return None,
        };
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// RFC 6238 TOTP (6 digits, 30s step, HMAC-SHA1 — what authenticator apps actually compute)
/// with +/-1 step clock skew tolerance. Returns the matching step, which must be newer than
/// `last_step` so that a code can't be used twice.
fn matching_totp_step(secret_b32: &str, code: &str, last_step: Option<u64>, now: u64) -> Option<u64> {
    let clean = code.trim();
    if clean.len() != 6 || !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let key = base32_decode(secret_b32)?;
    let step = now / 30;
    (step.saturating_sub(1)..=step + 1)
        .filter(|ctr| last_step.is_none_or(|last| *ctr > last))
        .find(|ctr| totp_code(&key, *ctr) == clean)
}

fn totp_code(key: &[u8], counter: u64) -> String {
    let hkey = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let tag = ring::hmac::sign(&hkey, &counter.to_be_bytes());
    let mac = tag.as_ref();
    let offset = (mac[19] & 0x0f) as usize;
    let bin = ((mac[offset] as u32 & 0x7f) << 24)
        | ((mac[offset + 1] as u32) << 16)
        | ((mac[offset + 2] as u32) << 8)
        | (mac[offset + 3] as u32);
    format!("{:06}", bin % 1_000_000)
}

impl AuthStore {
    pub fn global() -> &'static Mutex<AuthStore> {
        static STORE: OnceLock<Mutex<AuthStore>> = OnceLock::new();
        STORE.get_or_init(|| Mutex::new(Self::load_default()))
    }

    pub fn load_default() -> Self {
        let state_path = std::env::var("CLEVOS_AUTH_STATE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| default_state_path());
        let signing_secret = load_or_create_secret(&state_path);
        Self::open(state_path, signing_secret)
    }

    fn open(state_path: PathBuf, signing_secret: Vec<u8>) -> Self {
        let state = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str::<AuthStateFile>(&s).ok())
            .unwrap_or_default();
        Self {
            state_path,
            signing_secret,
            state,
            irc_challenges: HashMap::new(),
            webauthn_challenges: HashMap::new(),
            pkce_codes: HashMap::new(),
            first_steps: HashMap::new(),
        }
    }

    fn save(&self) {
        if let Some(parent) = self.state_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.state) {
            write_private(&self.state_path, json.as_bytes());
        }
    }

    pub fn ensure_account(&mut self, irc_account: &str) -> &mut AccountRecord {
        let key = irc_account.trim().to_ascii_lowercase();
        self.state
            .accounts
            .entry(key.clone())
            .or_insert_with(|| AccountRecord {
                irc_account: key,
                roles: vec!["user".to_string()],
                ..Default::default()
            })
    }

    pub fn sign_session(&self, irc_account: &str, ttl_secs: u64) -> String {
        self.sign_session_with(irc_account, ttl_secs, None)
    }

    pub fn sign_session_with(&self, irc_account: &str, ttl_secs: u64, passkey_at: Option<u64>) -> String {
        let key = irc_account.trim().to_ascii_lowercase();
        let roles = self
            .state
            .accounts
            .get(&key)
            .map(|a| a.roles.clone())
            .unwrap_or_else(|| vec!["user".to_string()]);
        let now = now_secs();
        let info = SessionInfo {
            irc_account: key,
            roles,
            issued_at: now,
            expires_at: now + ttl_secs,
            passkey_at,
        };
        let payload = serde_json::to_vec(&info).unwrap_or_default();
        let p_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload);
        let sig = hmac_sha256(&self.signing_secret, p_b64.as_bytes());
        let s_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
        format!("{p_b64}.{s_b64}")
    }

    pub fn verify_session(&self, token: &str) -> Option<SessionInfo> {
        let (p_b64, s_b64) = token.trim().split_once('.')?;
        let expected = hmac_sha256(&self.signing_secret, p_b64.as_bytes());
        let got = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s_b64)
            .ok()?;
        if got.len() != expected.len()
            || got.iter().zip(expected.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0
        {
            return None;
        }
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(p_b64)
            .ok()?;
        let info: SessionInfo = serde_json::from_slice(&payload).ok()?;
        if info.expires_at < now_secs() {
            return None;
        }
        Some(info)
    }

    pub fn start_webauthn(&mut self, irc_account: &str, kind: &str) -> WebAuthnChallenge {
        let ch = WebAuthnChallenge {
            challenge_b64: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(random_bytes(32)),
            irc_account: irc_account.trim().to_ascii_lowercase(),
            kind: kind.to_string(),
            expires_at: now_secs() + 300,
        };
        self.webauthn_challenges
            .insert(ch.challenge_b64.clone(), ch.clone());
        ch
    }

    /// Credential ids for `allowCredentials` on login.
    pub fn credential_ids(&self, irc_account: &str) -> Vec<String> {
        let key = irc_account.trim().to_ascii_lowercase();
        self.state
            .accounts
            .get(&key)
            .map(|a| a.webauthn_credentials.iter().map(|c| c.credential_id.clone()).collect())
            .unwrap_or_default()
    }

    /// Register a passkey for the signed-in account (`session_account` must own the challenge).
    #[allow(clippy::too_many_arguments)]
    pub fn finish_webauthn_register(
        &mut self,
        session_account: &str,
        challenge_b64: &str,
        credential_id: String,
        public_key_b64: &str,
        alg: i64,
        client_data_b64: &str,
        transports: Vec<String>,
        label: String,
    ) -> Result<String, &'static str> {
        let ch = self
            .webauthn_challenges
            .remove(challenge_b64)
            .ok_or("unknown_challenge")?;
        if ch.kind != "register" || ch.expires_at < now_secs() {
            return Err("expired_challenge");
        }
        if ch.irc_account != session_account.trim().to_ascii_lowercase() {
            return Err("account_mismatch");
        }
        if alg != -7 {
            return Err("unsupported_algorithm");
        }
        let spki = b64_decode_any(public_key_b64).ok_or("bad_public_key")?;
        p256_point_from_spki(&spki).ok_or("bad_public_key")?;
        let cdj = b64_decode_any(client_data_b64).ok_or("bad_client_data")?;
        let origin = check_client_data(&cdj, "webauthn.create", challenge_b64)?;
        let rp_id = origin_host(&origin).to_string();
        let cred_id = credential_id.trim().trim_end_matches('=').to_string();
        if cred_id.is_empty() {
            return Err("bad_credential_id");
        }
        let acct = self.ensure_account(&ch.irc_account);
        acct.webauthn_credentials.retain(|c| c.credential_id != cred_id);
        acct.webauthn_credentials.push(WebAuthnCredential {
            credential_id: cred_id,
            public_key_b64: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&spki),
            alg,
            rp_id,
            sign_count: 0,
            transports,
            label,
            created_at: now_secs(),
        });
        let irc_account = ch.irc_account.clone();
        self.save();
        Ok(irc_account)
    }

    /// Verify a WebAuthn assertion (ES256 signature over authenticatorData || SHA-256(clientDataJSON)).
    pub fn finish_webauthn_login(
        &mut self,
        challenge_b64: &str,
        credential_id: &str,
        client_data_b64: &str,
        authenticator_data_b64: &str,
        signature_b64: &str,
    ) -> Result<String, &'static str> {
        let ch = self
            .webauthn_challenges
            .remove(challenge_b64)
            .ok_or("unknown_challenge")?;
        if ch.kind != "login" || ch.expires_at < now_secs() {
            return Err("expired_challenge");
        }
        let cdj = b64_decode_any(client_data_b64).ok_or("bad_client_data")?;
        check_client_data(&cdj, "webauthn.get", challenge_b64)?;
        let auth_data = b64_decode_any(authenticator_data_b64).ok_or("bad_authenticator_data")?;
        let sig = b64_decode_any(signature_b64).ok_or("bad_signature")?;
        if auth_data.len() < 37 {
            return Err("bad_authenticator_data");
        }
        let want_id = credential_id.trim().trim_end_matches('=');
        let acct = self
            .state
            .accounts
            .get_mut(&ch.irc_account)
            .ok_or("unknown_account")?;
        let cred = acct
            .webauthn_credentials
            .iter_mut()
            .find(|c| c.credential_id == want_id)
            .ok_or("unknown_credential")?;
        if cred.alg != -7 || cred.rp_id.is_empty() {
            return Err("credential_needs_reregistration");
        }
        if auth_data[..32] != Sha256::digest(cred.rp_id.as_bytes())[..] {
            return Err("rp_id_mismatch");
        }
        if auth_data[32] & 0x01 == 0 {
            return Err("user_not_present");
        }
        let spki = b64_decode_any(&cred.public_key_b64).ok_or("bad_public_key")?;
        let point = p256_point_from_spki(&spki).ok_or("bad_public_key")?;
        let mut signed = auth_data.clone();
        signed.extend_from_slice(&Sha256::digest(&cdj));
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, point)
            .verify(&signed, &sig)
            .map_err(|_| "bad_signature")?;
        let count = u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        if count != 0 && count <= cred.sign_count {
            return Err("sign_count_regressed");
        }
        cred.sign_count = count;
        let irc_account = ch.irc_account.clone();
        self.save();
        Ok(irc_account)
    }

    pub fn has_totp(&self, irc_account: &str) -> bool {
        let key = irc_account.trim().to_ascii_lowercase();
        self.state.accounts.get(&key).is_some_and(|a| a.totp_secret_b32.is_some())
    }

    /// Changing how an account signs in needs more than a session: a passkey sign-in from the
    /// last few minutes, or the current code. The first setup on a new account needs neither.
    pub fn check_fresh(&mut self, sess: &SessionInfo, code: Option<&str>) -> Result<(), &'static str> {
        if sess.passkey_at.is_some_and(|at| now_secs().saturating_sub(at) <= FRESH_SIGN_IN_S) {
            return Ok(());
        }
        let has_totp = self.has_totp(&sess.irc_account);
        if !has_totp && self.credential_ids(&sess.irc_account).is_empty() {
            return Ok(());
        }
        match code.map(str::trim).filter(|c| has_totp && !c.is_empty()) {
            Some(code) => match self.verify_totp_or_recovery(&sess.irc_account, code) {
                CodeCheck::Accepted => Ok(()),
                CodeCheck::Rejected => Err("invalid_totp_code"),
                CodeCheck::Limited => Err("too_many_codes"),
            },
            None => Err("fresh_check_required"),
        }
    }

    /// Remember that `irc_account` passed a first step. The token only unlocks the code step.
    pub fn begin_code_step(&mut self, irc_account: &str) -> String {
        let now = now_secs();
        self.first_steps.retain(|_, (_, expires)| *expires >= now);
        let token = hex::encode(&random_bytes(32));
        self.first_steps
            .insert(token.clone(), (irc_account.trim().to_ascii_lowercase(), now + FIRST_STEP_TTL_S));
        token
    }

    /// Finish a sign-in that already passed a first step. A code is never enough by itself.
    pub fn finish_code_step(&mut self, step_token: &str, code: &str) -> Result<String, &'static str> {
        let account = match self.first_steps.get(step_token.trim()) {
            Some((account, expires)) if *expires >= now_secs() => account.clone(),
            _ => return Err("first_step_required"),
        };
        match self.verify_totp_or_recovery(&account, code) {
            CodeCheck::Accepted => {
                self.first_steps.remove(step_token.trim());
                Ok(account)
            }
            CodeCheck::Rejected => Err("invalid_totp_code"),
            CodeCheck::Limited => Err("too_many_codes"),
        }
    }

    pub fn enroll_totp(&mut self, irc_account: &str) -> (String, Vec<String>) {
        let secret_b32 = base32_encode(&random_bytes(20));
        let mut recovery_plain = Vec::new();
        let mut recovery_hashed = Vec::new();
        for _ in 0..8 {
            let code = hex::encode(&random_bytes(5));
            let hash = hex::encode(Sha256::digest(code.as_bytes()));
            recovery_plain.push(code);
            recovery_hashed.push(hash);
        }
        let acct = self.ensure_account(irc_account);
        acct.totp_secret_b32 = Some(secret_b32.clone());
        acct.recovery_codes_sha256 = recovery_hashed;
        acct.totp_last_step = None;
        acct.code_failures.clear();
        self.save();
        (secret_b32, recovery_plain)
    }

    pub fn verify_totp_or_recovery(&mut self, irc_account: &str, code: &str) -> CodeCheck {
        self.verify_code_at(irc_account, code, now_secs())
    }

    fn verify_code_at(&mut self, irc_account: &str, code: &str, now: u64) -> CodeCheck {
        let key = irc_account.trim().to_ascii_lowercase();
        let Some(acct) = self.state.accounts.get_mut(&key) else {
            return CodeCheck::Rejected;
        };
        acct.code_failures.retain(|at| now.saturating_sub(*at) < CODE_LIMITS[1].0);
        let recent = |window| acct.code_failures.iter().filter(|at| now.saturating_sub(**at) < window).count();
        if CODE_LIMITS.iter().any(|(window, max)| recent(*window) >= *max) {
            return CodeCheck::Limited;
        }
        let step = acct
            .totp_secret_b32
            .as_deref()
            .and_then(|secret| matching_totp_step(secret, code, acct.totp_last_step, now));
        let hash = hex::encode(Sha256::digest(code.trim().as_bytes()));
        let result = if let Some(step) = step {
            acct.totp_last_step = Some(step);
            CodeCheck::Accepted
        } else if let Some(pos) = acct.recovery_codes_sha256.iter().position(|h| h == &hash) {
            acct.recovery_codes_sha256.remove(pos);
            CodeCheck::Accepted
        } else {
            acct.code_failures.push(now);
            CodeCheck::Rejected
        };
        if result == CodeCheck::Accepted {
            acct.code_failures.clear();
        }
        self.save();
        result
    }

    pub fn start_irc_challenge(&mut self, irc_account: &str) -> IrcChallenge {
        let code = hex::encode(&random_bytes(4)).to_ascii_uppercase();
        let ch = IrcChallenge {
            code: code.clone(),
            irc_account: irc_account.trim().to_ascii_lowercase(),
            approved: false,
            expires_at: now_secs() + 300,
        };
        self.irc_challenges.insert(code, ch.clone());
        ch
    }

    pub fn approve_irc_challenge(&mut self, code: &str, sasl_account: &str) -> IrcApproval {
        let c = code.trim().to_ascii_uppercase();
        let acct = sasl_account.trim().to_ascii_lowercase();
        match self.irc_challenges.get_mut(&c) {
            Some(ch) if ch.expires_at >= now_secs() && ch.irc_account == acct => {
                ch.approved = true;
                IrcApproval::Approved
            }
            Some(_) => IrcApproval::Rejected,
            None => IrcApproval::Unknown,
        }
    }

    pub fn consume_approved_irc_challenge(&mut self, code: &str) -> Option<String> {
        let c = code.trim().to_ascii_uppercase();
        let ok = self
            .irc_challenges
            .get(&c)
            .map(|ch| ch.approved && ch.expires_at >= now_secs())
            .unwrap_or(false);
        if ok {
            self.irc_challenges.remove(&c).map(|ch| ch.irc_account)
        } else {
            None
        }
    }

    pub fn issue_pkce_code(
        &mut self,
        irc_account: &str,
        code_challenge: String,
        redirect_uri: String,
    ) -> String {
        let code = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(24));
        self.pkce_codes.insert(
            code.clone(),
            PkceAuthCode {
                code: code.clone(),
                irc_account: irc_account.trim().to_ascii_lowercase(),
                code_challenge,
                redirect_uri,
                expires_at: now_secs() + 180,
            },
        );
        code
    }

    pub fn exchange_pkce_code(
        &mut self,
        code: &str,
        code_verifier: &str,
    ) -> Result<String, &'static str> {
        let entry = self.pkce_codes.remove(code).ok_or("invalid_code")?;
        if entry.expires_at < now_secs() {
            return Err("expired_code");
        }
        let digest = Sha256::digest(code_verifier.as_bytes());
        let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        if computed != entry.code_challenge {
            return Err("invalid_verifier");
        }
        Ok(entry.irc_account)
    }
}

/// Extract a verified `SessionInfo` from `Authorization: Bearer ...` or `Cookie: clevos_session=...`.
pub fn session_from_headers(headers: &HeaderMap) -> Option<SessionInfo> {
    let store = AuthStore::global().lock().ok()?;
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(tok) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
            if let Some(info) = store.verify_session(tok) {
                return Some(info);
            }
        }
    }
    if let Some(cookie_hdr) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME {
                    if let Some(info) = store.verify_session(v.trim()) {
                        return Some(info);
                    }
                }
            }
        }
    }
    None
}

/// Build a `Set-Cookie` header value scoped to the configured SSO parent domain (if any).
pub fn build_session_cookie(token: &str, max_age_secs: u64) -> String {
    let domain_attr = std::env::var("CLEVOS_SSO_COOKIE_DOMAIN")
        .ok()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .map(|d| format!("; Domain={d}"))
        .unwrap_or_default();
    let secure_attr = if std::env::var("CLEVOS_SSO_COOKIE_INSECURE").ok().as_deref() == Some("1") {
        ""
    } else {
        "; Secure"
    };
    format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; Max-Age={max_age_secs}; HttpOnly; SameSite=Lax{secure_attr}{domain_attr}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

    fn b64(d: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(d)
    }

    fn temp_store(name: &str) -> AuthStore {
        let p = std::env::temp_dir().join(format!("clevos-auth-test-{name}-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        AuthStore::open(p, b"test-secret-0123456789abcdef".to_vec())
    }

    #[test]
    fn totp_matches_rfc6238_sha1_vector() {
        // RFC 6238 Appendix B, T=59s → 94287082 (8 digits) → last 6.
        assert_eq!(totp_code(b"12345678901234567890", 59 / 30), "287082");
    }

    struct Authenticator {
        key: EcdsaKeyPair,
        rng: SystemRandom,
    }

    impl Authenticator {
        fn new() -> Self {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let key =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
            Self { key, rng }
        }
        fn spki(&self) -> Vec<u8> {
            let mut v = vec![
                0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
                0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
            ];
            v.extend_from_slice(self.key.public_key().as_ref());
            v
        }
        fn assert(&self, challenge: &str, origin: &str, rp_id: &str, count: u32) -> (String, String, String) {
            let cdj = format!(r#"{{"type":"webauthn.get","challenge":"{challenge}","origin":"{origin}"}}"#);
            let mut auth = Sha256::digest(rp_id.as_bytes()).to_vec();
            auth.push(0x05);
            auth.extend_from_slice(&count.to_be_bytes());
            let mut signed = auth.clone();
            signed.extend_from_slice(&Sha256::digest(cdj.as_bytes()));
            let sig = self.key.sign(&self.rng, &signed).unwrap();
            (b64(cdj.as_bytes()), b64(&auth), b64(sig.as_ref()))
        }
    }

    fn register(store: &mut AuthStore, a: &Authenticator, origin: &str) {
        let ch = store.start_webauthn("clevertree", "register");
        let cdj = format!(
            r#"{{"type":"webauthn.create","challenge":"{}","origin":"{origin}"}}"#,
            ch.challenge_b64
        );
        store
            .finish_webauthn_register(
                "clevertree",
                &ch.challenge_b64,
                "cred-1".into(),
                &b64(&a.spki()),
                -7,
                &b64(cdj.as_bytes()),
                vec![],
                "test".into(),
            )
            .unwrap();
    }

    #[test]
    fn passkey_register_then_login_verifies_signature() {
        let mut store = temp_store("ok");
        let a = Authenticator::new();
        register(&mut store, &a, "https://clevos.app");
        let ch = store.start_webauthn("clevertree", "login");
        let (cdj, auth, sig) = a.assert(&ch.challenge_b64, "https://clevos.app", "clevos.app", 1);
        assert_eq!(
            store.finish_webauthn_login(&ch.challenge_b64, "cred-1", &cdj, &auth, &sig),
            Ok("clevertree".into())
        );
    }

    #[test]
    fn passkey_login_rejects_wrong_key_and_foreign_origin() {
        let mut store = temp_store("bad");
        let a = Authenticator::new();
        register(&mut store, &a, "https://clevos.app");
        let other = Authenticator::new();
        let ch = store.start_webauthn("clevertree", "login");
        let (cdj, auth, sig) = other.assert(&ch.challenge_b64, "https://clevos.app", "clevos.app", 1);
        assert_eq!(
            store.finish_webauthn_login(&ch.challenge_b64, "cred-1", &cdj, &auth, &sig),
            Err("bad_signature")
        );
        let ch = store.start_webauthn("clevertree", "login");
        let (cdj, auth, sig) = a.assert(&ch.challenge_b64, "https://evil.example", "clevos.app", 2);
        assert_eq!(
            store.finish_webauthn_login(&ch.challenge_b64, "cred-1", &cdj, &auth, &sig),
            Err("origin_not_allowed")
        );
    }

    #[test]
    fn passkey_register_requires_matching_session_account() {
        let mut store = temp_store("acct");
        let a = Authenticator::new();
        let ch = store.start_webauthn("clevertree", "register");
        let cdj = format!(
            r#"{{"type":"webauthn.create","challenge":"{}","origin":"https://clevos.app"}}"#,
            ch.challenge_b64
        );
        let r = store.finish_webauthn_register(
            "mallory",
            &ch.challenge_b64,
            "cred-x".into(),
            &b64(&a.spki()),
            -7,
            &b64(cdj.as_bytes()),
            vec![],
            String::new(),
        );
        assert_eq!(r, Err("account_mismatch"));
    }

    #[test]
    fn irc_approval_outcomes() {
        let mut store = temp_store("irc");
        let ch = store.start_irc_challenge("clevertree");
        assert_eq!(store.approve_irc_challenge("NOPE", "clevertree"), IrcApproval::Unknown);
        assert_eq!(store.approve_irc_challenge(&ch.code, "mallory"), IrcApproval::Rejected);
        assert_eq!(store.approve_irc_challenge(&ch.code, "clevertree"), IrcApproval::Approved);
        assert_eq!(store.consume_approved_irc_challenge(&ch.code), Some("clevertree".into()));
    }

    #[test]
    fn forged_session_signature_rejected() {
        let store = temp_store("sess");
        let tok = store.sign_session("clevertree", 60);
        assert!(store.verify_session(&tok).is_some());
        let (p, _) = tok.split_once('.').unwrap();
        assert!(store.verify_session(&format!("{p}.AAAA")).is_none());
    }

    fn code_for(store: &AuthStore, account: &str, now: u64) -> String {
        let secret = store.state.accounts[account].totp_secret_b32.clone().unwrap();
        totp_code(&base32_decode(&secret).unwrap(), now / 30)
    }

    #[test]
    fn authenticator_code_works_once() {
        let mut store = temp_store("totp-once");
        store.enroll_totp("ari");
        let now = now_secs();
        let code = code_for(&store, "ari", now);
        assert_eq!(store.verify_code_at("ari", &code, now), CodeCheck::Accepted);
        assert_eq!(store.verify_code_at("ari", &code, now), CodeCheck::Rejected);
        let next = code_for(&store, "ari", now + 30);
        assert_eq!(store.verify_code_at("ari", &next, now + 30), CodeCheck::Accepted);
    }

    #[test]
    fn wrong_codes_are_limited_across_restarts() {
        let mut store = temp_store("totp-limit");
        let (_, recovery) = store.enroll_totp("ari");
        let now = now_secs();
        for _ in 0..CODE_LIMITS[0].1 {
            assert_eq!(store.verify_code_at("ari", "not-a-code", now), CodeCheck::Rejected);
        }
        let mut store = AuthStore::open(store.state_path.clone(), store.signing_secret.clone());
        let code = code_for(&store, "ari", now);
        assert_eq!(store.verify_code_at("ari", &code, now), CodeCheck::Limited);
        assert_eq!(store.verify_code_at("ari", &recovery[0], now), CodeCheck::Limited);
        for window in 1..4 {
            for _ in 0..CODE_LIMITS[0].1 {
                let at = now + window * CODE_LIMITS[0].0;
                assert_eq!(store.verify_code_at("ari", "not-a-code", at), CodeCheck::Rejected);
            }
        }
        let at = now + 4 * CODE_LIMITS[0].0;
        let code = code_for(&store, "ari", at);
        assert_eq!(store.verify_code_at("ari", &code, at), CodeCheck::Limited, "daily limit");
        let at = now + CODE_LIMITS[1].0 + 4 * CODE_LIMITS[0].0;
        let code = code_for(&store, "ari", at);
        assert_eq!(store.verify_code_at("ari", &code, at), CodeCheck::Accepted);
    }

    #[test]
    fn code_needs_a_first_step() {
        let mut store = temp_store("totp-first-step");
        let (_, recovery) = store.enroll_totp("ari");
        assert_eq!(store.finish_code_step("", &recovery[0]), Err("first_step_required"));
        assert_eq!(store.finish_code_step("made-up", &recovery[0]), Err("first_step_required"));
        let step = store.begin_code_step("Ari");
        assert!(store.verify_session(&step).is_none(), "the step token must not work as a session");
        assert_eq!(store.finish_code_step(&step, "wrong"), Err("invalid_totp_code"));
        assert_eq!(store.finish_code_step(&step, &recovery[0]), Ok("ari".to_string()));
        assert_eq!(store.finish_code_step(&step, &recovery[1]), Err("first_step_required"));
    }

    #[test]
    fn a_session_alone_cannot_replace_sign_in_methods() {
        let mut store = temp_store("fresh-check");
        let session = |store: &AuthStore, passkey_at| {
            store.verify_session(&store.sign_session_with("ari", 3600, passkey_at)).unwrap()
        };
        let plain = session(&store, None);
        assert_eq!(store.check_fresh(&plain, None), Ok(()), "first setup");
        let (_, recovery) = store.enroll_totp("ari");
        assert_eq!(store.check_fresh(&plain, None), Err("fresh_check_required"));
        assert_eq!(store.check_fresh(&plain, Some("wrong")), Err("invalid_totp_code"));
        assert_eq!(store.check_fresh(&plain, Some(&recovery[0])), Ok(()));
        let passkey = session(&store, Some(now_secs()));
        assert_eq!(store.check_fresh(&passkey, None), Ok(()));
        let old = session(&store, Some(now_secs() - FRESH_SIGN_IN_S - 1));
        assert_eq!(store.check_fresh(&old, None), Err("fresh_check_required"));
    }
}
