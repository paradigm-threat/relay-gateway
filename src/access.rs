//! Who may do what in a repo, from the `access` block of its catalog row
//! (`relay-master/catalog/repos/<repo>.json`). One place for identity -> authority:
//!
//! ```json
//! "access": { "read": "public", "owners": ["clevertree"], "writers": [] }
//! ```
//!
//! Identity is the Ergo SASL account (same keys as `catalog/permissions.json`). Roles:
//! `owner` (control: playback control of paired devices, device list/revoke, IRC ops),
//! `write` (catalog edits, IRC voice), `read` (everyone when `read` is `public`).
//! `fleet.manage` in permissions.json is admin: it implies owner everywhere. IRC channel ops and voice are
//! derived from this block ([`AccessSpec::irc_ops`], [`AccessSpec::irc_voice`]); nothing else lists them.

use serde::{Deserialize, Serialize};

use crate::permissions::{Permissions, GRANT_FLEET_MANAGE};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRead {
    /// Anyone, signed in or not.
    #[default]
    Public,
    /// Any signed-in account.
    Accounts,
    /// Owners and writers only.
    Writers,
}

/// What an account can do in one repo. Ordered: each role includes the ones below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoRole {
    None,
    Read,
    Write,
    Owner,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccessSpec {
    pub read: AccessRead,
    pub owners: Vec<String>,
    pub writers: Vec<String>,
}

fn norm(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

fn valid_account(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']' | '\\' | '^' | '{' | '}' | '|' | '`'))
}

/// The `access` block of a repo's catalog row (`None` when the catalog or the row is not available; callers
/// then fall back to "no owners", which leaves only `fleet.manage` admins with authority).
pub fn spec_for_repo(repo: &str) -> Option<AccessSpec> {
    let master = crate::catalog_policy::catalog_path_from_env().or_else(|| {
        crate::permissions::default_permissions_path().and_then(|p| p.parent().and_then(|c| c.parent()).map(|m| m.to_path_buf()))
    })?;
    let index = crate::catalog_policy::try_load_catalog_index(&master)?;
    index.repos.get(repo).and_then(|r| r.access.clone())
}

/// Role of an authenticated account in `repo` (anonymous = `None` account).
pub fn repo_role(repo: &str, account: Option<&str>) -> RepoRole {
    let perms = Permissions::load_default();
    spec_for_repo(repo).unwrap_or_default().role_for(account, &perms)
}

impl AccessSpec {
    /// The account's role. `account` is the authenticated SASL account (`None`/empty = anonymous).
    pub fn role_for(&self, account: Option<&str>, perms: &Permissions) -> RepoRole {
        let acct = account.map(norm).unwrap_or_default();
        if !acct.is_empty() {
            if perms.has_grant(&acct, GRANT_FLEET_MANAGE) || self.owners.iter().any(|o| norm(o) == acct) {
                return RepoRole::Owner;
            }
            if self.writers.iter().any(|w| norm(w) == acct) {
                return RepoRole::Write;
            }
        }
        match self.read {
            AccessRead::Public => RepoRole::Read,
            AccessRead::Accounts if !acct.is_empty() => RepoRole::Read,
            _ => RepoRole::None,
        }
    }

    /// Accounts that get channel operator status in the repo's IRC channel.
    pub fn irc_ops(&self) -> Vec<String> {
        let mut v: Vec<String> = self.owners.iter().map(|s| norm(s)).filter(|s| !s.is_empty()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Accounts that get voice (owners are ops, so not repeated here).
    pub fn irc_voice(&self) -> Vec<String> {
        let ops = self.irc_ops();
        let mut v: Vec<String> = self.writers.iter().map(|s| norm(s)).filter(|s| !s.is_empty() && !ops.contains(s)).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Problems with the block, for catalog validation (CI and `relay-ops`). Empty = fine.
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if self.owners.is_empty() {
            errs.push("access.owners must list at least one account".to_string());
        }
        for (list, name) in [(&self.owners, "owners"), (&self.writers, "writers")] {
            for a in list.iter() {
                if !valid_account(a.trim()) {
                    errs.push(format!("access.{name}: '{a}' is not a valid account name"));
                }
            }
        }
        errs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> AccessSpec {
        AccessSpec { read: AccessRead::Public, owners: vec!["Clevertree".into()], writers: vec!["alice".into(), "clevertree".into()] }
    }

    #[test]
    fn roles_follow_the_block() {
        let p = Permissions::default();
        let a = spec();
        assert_eq!(a.role_for(Some("clevertree"), &p), RepoRole::Owner, "case-insensitive owner");
        assert_eq!(a.role_for(Some("ALICE"), &p), RepoRole::Write);
        assert_eq!(a.role_for(Some("bob"), &p), RepoRole::Read);
        assert_eq!(a.role_for(None, &p), RepoRole::Read);
        let private = AccessSpec { read: AccessRead::Writers, ..spec() };
        assert_eq!(private.role_for(Some("bob"), &p), RepoRole::None);
        assert_eq!(private.role_for(None, &p), RepoRole::None);
        let accounts = AccessSpec { read: AccessRead::Accounts, ..spec() };
        assert_eq!(accounts.role_for(Some("bob"), &p), RepoRole::Read);
        assert_eq!(accounts.role_for(None, &p), RepoRole::None);
        assert!(RepoRole::Owner > RepoRole::Write && RepoRole::Write > RepoRole::Read);
    }

    #[test]
    fn irc_ops_and_voice_come_from_owners_and_writers() {
        let a = spec();
        assert_eq!(a.irc_ops(), vec!["clevertree"]);
        assert_eq!(a.irc_voice(), vec!["alice"], "an owner is an op, not also voiced");
    }

    #[test]
    fn validation_catches_empty_owners_and_bad_names() {
        assert!(spec().validate().is_empty());
        assert_eq!(AccessSpec::default().validate().len(), 1);
        let bad = AccessSpec { owners: vec!["ok".into(), "has space".into()], ..Default::default() };
        assert_eq!(bad.validate().len(), 1);
    }

    #[test]
    fn parses_from_a_catalog_row() {
        let a: AccessSpec = serde_json::from_str(r#"{"read":"accounts","owners":["a"],"writers":["b"]}"#).unwrap();
        assert_eq!(a.read, AccessRead::Accounts);
        let d: AccessSpec = serde_json::from_str(r#"{"owners":["a"]}"#).unwrap();
        assert_eq!(d.read, AccessRead::Public, "public unless said otherwise");
    }
}
