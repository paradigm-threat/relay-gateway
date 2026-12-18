//! User permissions from `relay-master/catalog/permissions.json` (single source of truth).
//!
//! Holds per-account grants (e.g. `fleet.manage`) and inbox assignments. Read by
//! `relay-gateway` and `relay-ops`; the chat-host MCP reads the same file.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub const GRANT_FLEET_READ: &str = "fleet.read";
pub const GRANT_FLEET_MANAGE: &str = "fleet.manage";

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct InboxSpec {
    /// When true, matches all mail for `domains` (`"*"` = every domain).
    #[serde(default)]
    pub catch_all: bool,
    /// Empty defaults to every parked domain in `catalog/repos/*.json`.
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default = "default_true")]
    pub notify_irc_dm: bool,
    #[serde(default)]
    pub readonly: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Default)]
struct UserEntry {
    #[serde(default)]
    grants: Vec<String>,
    #[serde(default)]
    mcp_role: Option<String>,
    #[serde(default)]
    inboxes: Vec<InboxSpec>,
}

#[derive(Debug, Deserialize, Default)]
struct PermissionsFile {
    #[serde(default)]
    users: HashMap<String, UserEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedInboxRule {
    pub irc_account: String,
    pub catch_all: bool,
    pub domains: Vec<String>,
    pub addresses: Vec<String>,
    pub notify_irc_dm: bool,
    pub readonly: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Permissions {
    grants: HashMap<String, BTreeSet<String>>,
    roles: HashMap<String, String>,
    pub rules: Vec<ResolvedInboxRule>,
}

/// Extract normalized lowercase email addresses from a `To:` header.
pub fn extract_recipient_addresses(to_header: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in to_header.split(',') {
        let trimmed = part.trim();
        let addr = match (trimmed.find('<'), trimmed.rfind('>')) {
            (Some(lt), Some(gt)) if gt > lt => &trimmed[lt + 1..gt],
            _ => trimmed,
        };
        let clean = addr.trim().trim_matches('"').to_ascii_lowercase();
        if clean.contains('@') {
            out.push(clean);
        }
    }
    out
}

pub fn recipient_domain(to_header: &str, box_hint: &str) -> String {
    for addr in extract_recipient_addresses(to_header) {
        if let Some((_, dom)) = addr.rsplit_once('@') {
            let d = dom.trim().to_ascii_lowercase();
            if !d.is_empty() {
                return d;
            }
        }
    }
    box_hint.trim().to_ascii_lowercase()
}

fn rule_matches(rule: &ResolvedInboxRule, to_header: &str, box_hint: &str) -> bool {
    let addrs = extract_recipient_addresses(to_header);
    for assigned in &rule.addresses {
        let a = assigned.trim().to_ascii_lowercase();
        if !a.is_empty() && addrs.iter().any(|r| r == &a) {
            return true;
        }
    }
    if rule.catch_all {
        let dom = recipient_domain(to_header, box_hint);
        for d in &rule.domains {
            let dl = d.trim().to_ascii_lowercase();
            if dl == "*" || (!dom.is_empty() && dl == dom) {
                return true;
            }
        }
    }
    false
}

fn relay_master_dir_candidates() -> Vec<PathBuf> {
    [
        std::env::var("RELAY_MASTER_DIR").ok().map(PathBuf::from),
        Some(PathBuf::from("/opt/relay/relay-master")),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("dev/relay/relay-master")),
        std::env::current_dir().ok().map(|p| p.join("../relay-master")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Resolve `catalog/permissions.json`: `RELAY_PERMISSIONS_PATH`, else `RELAY_MASTER_DIR/catalog/`.
pub fn default_permissions_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RELAY_PERMISSIONS_PATH") {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    relay_master_dir_candidates()
        .into_iter()
        .map(|d| d.join("catalog/permissions.json"))
        .find(|p| p.is_file())
}

/// Union of parked `domains` across `catalog/repos/*.json` next to the permissions file.
fn parked_domains(permissions_path: &Path) -> Vec<String> {
    let Some(repos_dir) = permissions_path.parent().map(|p| p.join("repos")) else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(&repos_dir) {
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            if let Some(arr) = v.get("domains").and_then(|d| d.as_array()) {
                for d in arr.iter().filter_map(|x| x.as_str()) {
                    out.insert(d.trim().to_ascii_lowercase());
                }
            }
        }
    }
    out.into_iter().collect()
}

impl Permissions {
    pub fn load_from_path(path: &Path) -> Self {
        let file: PermissionsFile = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut parked: Option<Vec<String>> = None;
        let mut out = Self::default();
        for (acct_raw, entry) in file.users {
            let acct = acct_raw.trim().to_ascii_lowercase();
            if acct.is_empty() {
                continue;
            }
            let grants: BTreeSet<String> = entry
                .grants
                .iter()
                .map(|g| g.trim().to_ascii_lowercase())
                .filter(|g| !g.is_empty())
                .collect();
            out.grants.insert(acct.clone(), grants);
            if let Some(role) = entry.mcp_role.filter(|r| !r.trim().is_empty()) {
                out.roles.insert(acct.clone(), role.trim().to_ascii_lowercase());
            }
            for spec in entry.inboxes {
                let domains = if !spec.domains.is_empty() {
                    spec.domains
                } else {
                    parked
                        .get_or_insert_with(|| parked_domains(path))
                        .clone()
                };
                out.rules.push(ResolvedInboxRule {
                    irc_account: acct.clone(),
                    catch_all: spec.catch_all,
                    domains,
                    addresses: spec.addresses,
                    notify_irc_dm: spec.notify_irc_dm,
                    readonly: spec.readonly,
                });
            }
        }
        out.rules.sort_by(|a, b| a.irc_account.cmp(&b.irc_account));
        out
    }

    pub fn load_default() -> Self {
        default_permissions_path()
            .map(|p| Self::load_from_path(&p))
            .unwrap_or_default()
    }

    /// `fleet.read` is implied for everyone (including anonymous).
    pub fn has_grant(&self, irc_account: &str, grant: &str) -> bool {
        let g = grant.trim().to_ascii_lowercase();
        if g == GRANT_FLEET_READ {
            return true;
        }
        let a = irc_account.trim().to_ascii_lowercase();
        self.grants.get(&a).map(|s| s.contains(&g)).unwrap_or(false)
    }

    pub fn grants_for(&self, irc_account: &str) -> Vec<String> {
        let a = irc_account.trim().to_ascii_lowercase();
        let mut set = self.grants.get(&a).cloned().unwrap_or_default();
        set.insert(GRANT_FLEET_READ.to_string());
        set.into_iter().collect()
    }

    pub fn role_for(&self, irc_account: &str) -> Option<String> {
        self.roles.get(&irc_account.trim().to_ascii_lowercase()).cloned()
    }

    pub fn rules_for_account(&self, irc_account: &str) -> Vec<&ResolvedInboxRule> {
        let a = irc_account.trim().to_ascii_lowercase();
        self.rules.iter().filter(|r| r.irc_account == a).collect()
    }

    pub fn has_account(&self, irc_account: &str) -> bool {
        !self.rules_for_account(irc_account).is_empty()
    }

    /// Accounts with at least one inbox assignment.
    pub fn all_accounts(&self) -> Vec<String> {
        let set: BTreeSet<String> = self.rules.iter().map(|r| r.irc_account.clone()).collect();
        set.into_iter().collect()
    }

    pub fn message_visible_to(&self, irc_account: &str, to_header: &str, box_hint: &str) -> bool {
        let a = irc_account.trim().to_ascii_lowercase();
        self.rules
            .iter()
            .filter(|r| r.irc_account == a)
            .any(|r| rule_matches(r, to_header, box_hint))
    }

    pub fn can_mutate(&self, irc_account: &str, to_header: &str, box_hint: &str) -> bool {
        let a = irc_account.trim().to_ascii_lowercase();
        self.rules
            .iter()
            .filter(|r| r.irc_account == a && !r.readonly)
            .any(|r| rule_matches(r, to_header, box_hint))
    }

    /// `(irc_account, notify_irc_dm)` for every account whose inbox matches a message.
    pub fn accounts_for_message(&self, to_header: &str, box_hint: &str) -> Vec<(String, bool)> {
        let mut by_acct: HashMap<String, bool> = HashMap::new();
        for r in &self.rules {
            if rule_matches(r, to_header, box_hint) {
                let entry = by_acct.entry(r.irc_account.clone()).or_insert(false);
                if r.notify_irc_dm {
                    *entry = true;
                }
            }
        }
        let mut out: Vec<(String, bool)> = by_acct.into_iter().collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_and_catch_all() {
        let dir = std::env::temp_dir().join(format!("relay-perms-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("repos")).unwrap();
        std::fs::write(
            dir.join("repos/a.json"),
            r#"{"repo":"a","domains":["example.com"]}"#,
        )
        .unwrap();
        let p = dir.join("permissions.json");
        std::fs::write(
            &p,
            r#"{"schema":"relay.permissions.v1","users":{
              "Clevertree":{"grants":["fleet.manage"],"inboxes":[{"catch_all":true,"domains":["*"]}]},
              "bob":{"inboxes":[{"catch_all":true}]}
            }}"#,
        )
        .unwrap();
        let perms = Permissions::load_from_path(&p);
        assert!(perms.has_grant("clevertree", GRANT_FLEET_MANAGE));
        assert!(!perms.has_grant("bob", GRANT_FLEET_MANAGE));
        assert!(perms.has_grant("", GRANT_FLEET_READ));
        assert!(perms.message_visible_to("clevertree", "x@other.net", ""));
        assert!(perms.message_visible_to("bob", "Bob <bob@example.com>", ""));
        assert!(!perms.message_visible_to("bob", "x@other.net", ""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
