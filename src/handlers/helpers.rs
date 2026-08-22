use axum::http::{HeaderMap, StatusCode};
use git2::Repository;
use percent_encoding::percent_decode_str;

/// Default Host-label delimiter between repo name and branch slug (`DEPLOY_WEB_AND_CI.md` §8).
pub const REPO_BRANCH_HOST_DELIM: &str = "--";

/// Repo (and optional Host-derived Git branch) for an HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRoute {
    pub repo: String,
    /// Git branch name resolved from `{repo}{D}{slug}` when the delimiter is present.
    pub host_branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRouteError {
    /// `--` present with an empty repo or branch slug.
    BadRequest,
    /// Node subdomain that does not match a bare repo, or a Host branch slug with no ref.
    NotFound,
}

impl HostRouteError {
    pub fn status(self) -> StatusCode {
        match self {
            Self::BadRequest => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::BadRequest => "Malformed Host repo/branch delimiter",
            Self::NotFound => {
                "Repository not resolved from Host (use {repo}.{RELAY_PUBLIC_HOSTNAME})"
            }
        }
    }
}

/// First DNS label under the node FQDN, before repo/branch matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeHostLabel {
    /// Apex, other Host, or multi-label prefix — not `{label}.{node}`.
    NotSubdomain,
    /// `{repo}` or `{repo}--{branch}` with both sides non-empty when delimited.
    Label {
        repo: String,
        host_branch: Option<String>,
    },
    /// Delimiter present but repo or branch slug is empty.
    Malformed,
}

fn normalize_fqdn(s: &str) -> String {
    s.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Hostname from `Host` without port (`example:8080`, `[::1]:8080`).
pub fn host_without_port(host_header: &str) -> String {
    let h = host_header.trim();
    if let Some(rest) = h.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return normalize_fqdn(&rest[..end]);
        }
    }
    if let Some((host, port)) = h.rsplit_once(':') {
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return normalize_fqdn(host);
        }
    }
    normalize_fqdn(h)
}

fn host_is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// True when this `Host` may call node operator `/api/*` (apex FQDN or loopback).
pub fn host_is_node_ops_api(node_fqdn: Option<&str>, headers: &HeaderMap) -> bool {
    match headers.get("host").and_then(|v| v.to_str().ok()) {
        Some(h) => {
            let host = host_without_port(h);
            if host_is_loopback(&host) {
                return true;
            }
            let node = match node_fqdn.map(normalize_fqdn).filter(|s| !s.is_empty()) {
                Some(n) => n,
                None => return true,
            };
            host == node
        }
        None => true,
    }
}

/// Parse `{label}.{node_fqdn}` into repo / optional branch slug. Split on the **last** `--`.
pub fn parse_node_host_label(host_header: &str, node_fqdn: &str) -> NodeHostLabel {
    let host = host_without_port(host_header);
    let node = normalize_fqdn(node_fqdn);
    if node.is_empty() {
        return NodeHostLabel::NotSubdomain;
    }
    if host == node {
        return NodeHostLabel::NotSubdomain;
    }
    let suffix = format!(".{}", node);
    if !host.ends_with(&suffix) {
        return NodeHostLabel::NotSubdomain;
    }
    let slug = &host[..host.len() - suffix.len()];
    if slug.is_empty() || slug.contains('.') {
        return NodeHostLabel::NotSubdomain;
    }
    match slug.rfind(REPO_BRANCH_HOST_DELIM) {
        Some(idx) => {
            let repo = &slug[..idx];
            let branch = &slug[idx + REPO_BRANCH_HOST_DELIM.len()..];
            if repo.is_empty() || branch.is_empty() {
                NodeHostLabel::Malformed
            } else {
                NodeHostLabel::Label {
                    repo: repo.to_string(),
                    host_branch: Some(branch.to_string()),
                }
            }
        }
        None => NodeHostLabel::Label {
            repo: slug.to_string(),
            host_branch: None,
        },
    }
}

/// Extract repo slug from `Host` when it matches `{repo}.{node_fqdn}` (optional `--` branch).
/// `repo` must be a single DNS label (no dots). Returns `None` if `host == node_fqdn` (no repo prefix),
/// if the delimiter is malformed, or if the repo side is not in `bare_names`.
pub fn repo_slug_from_host(
    host_header: &str,
    node_fqdn: &str,
    bare_names: &[String],
) -> Option<String> {
    match parse_node_host_label(host_header, node_fqdn) {
        NodeHostLabel::Label { repo, .. } if bare_names.iter().any(|n| n == &repo) => Some(repo),
        _ => None,
    }
}

fn canonical_branch_slug(name: &str) -> String {
    let mut s = name.to_ascii_lowercase().replace('/', "-");
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    s.trim_matches('-').to_string()
}

fn resolve_host_branch_slug(
    state: &crate::types::AppState,
    repo_name: &str,
    slug: &str,
) -> Option<String> {
    if slug.is_empty() || slug.contains("..") || slug.contains('/') {
        return None;
    }
    let repo = crate::git::open_repo_for_state(state, repo_name)?;
    if crate::git::repo::branch_ref_exists(&repo, slug) {
        return Some(slug.to_string());
    }
    let want = canonical_branch_slug(slug);
    if want.is_empty() {
        return None;
    }
    let mut hits = Vec::new();
    for name in list_branches(&repo) {
        if canonical_branch_slug(&name) == want {
            hits.push(name);
        }
    }
    match hits.len() {
        1 => Some(hits.remove(0)),
        _ => None,
    }
}

/// `{label}.{node}` only: matched repo (+ resolved Host branch), or 400/404. `Ok(None)` = not a node subdomain.
pub fn node_subdomain_route(
    state: &crate::types::AppState,
    node_fqdn: Option<&str>,
    headers: &HeaderMap,
) -> Result<Option<HostRoute>, HostRouteError> {
    let names = crate::git::repo_names_for_state(state);
    let Some(node) = node_fqdn.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(h) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return Ok(None);
    };
    match parse_node_host_label(h, node) {
        NodeHostLabel::NotSubdomain => Ok(None),
        NodeHostLabel::Malformed => Err(HostRouteError::BadRequest),
        NodeHostLabel::Label { repo, host_branch } => {
            if names.is_empty() || !names.iter().any(|n| n == &repo) {
                return Err(HostRouteError::NotFound);
            }
            let host_branch = match host_branch {
                Some(slug) => Some(
                    resolve_host_branch_slug(state, &repo, &slug)
                        .ok_or(HostRouteError::NotFound)?,
                ),
                None => None,
            };
            Ok(Some(HostRoute { repo, host_branch }))
        }
    }
}

/// Resolve bare repo name from request `Host` and configured node FQDN.
pub fn repo_from_host(
    state: &crate::types::AppState,
    node_fqdn: Option<&str>,
    headers: &HeaderMap,
) -> Option<String> {
    match node_subdomain_route(state, node_fqdn, headers) {
        Ok(Some(route)) => Some(route.repo),
        _ => None,
    }
}

/// Bare name from **`RELAY_DEFAULT_REPO`** (default **`relay-master`**) if that repo exists.
/// Documented as the apex site when **`Host`** is the node FQDN only (no `{repo}.` prefix).
fn default_repo_name_for_apex() -> String {
    std::env::var("RELAY_DEFAULT_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "relay-master".to_string())
}

/// When **`Host`** is the node apex (no repo subdomain), serve this bare if present.
pub fn default_http_repo_from_apex(state: &crate::types::AppState) -> Option<String> {
    let name = default_repo_name_for_apex();
    let names = crate::git::repo_names_for_state(state);
    names.iter().find(|n| *n == &name).map(|_| name)
}

/// Resolve a parked domain (`Host` matches a catalog `domains[]` entry) to its repo slug.
pub fn repo_from_parked_domain(
    state: &crate::types::AppState,
    headers: &HeaderMap,
) -> Option<String> {
    let map = state.parked_domains.as_ref()?;
    let host = headers.get("host")?.to_str().ok()?;
    crate::catalog_policy::repo_for_parked_host(map, host)
}

/// True when the request `Host` is the node's own apex FQDN (or when either is absent).
pub fn host_is_node_apex(node_fqdn: Option<&str>, headers: &HeaderMap) -> bool {
    let node = match node_fqdn.map(normalize_fqdn).filter(|s| !s.is_empty()) {
        Some(n) => n,
        None => return true,
    };
    match headers.get("host").and_then(|v| v.to_str().ok()) {
        Some(h) => {
            let host = normalize_fqdn(h.split(':').next().unwrap_or(h));
            host == node
        }
        None => true,
    }
}

/// Repo for a request `Host`: `{repo}.{node}` subdomain (optional `--` branch), else a parked
/// domain, else the apex default (**`RELAY_DEFAULT_REPO`** / **`relay-master`**).
///
/// An unmatched or malformed **node subdomain** (`{label}.{node}`) returns `Err` and must not
/// fall through to the apex default. When parked domains are configured, an unknown Host
/// (neither a known subdomain, parked domain, nor the node apex) is `NotFound`.
pub fn resolve_host_route(
    state: &crate::types::AppState,
    node_fqdn: Option<&str>,
    headers: &HeaderMap,
) -> Result<HostRoute, HostRouteError> {
    match node_subdomain_route(state, node_fqdn, headers) {
        Ok(Some(route)) => return Ok(route),
        Err(e) => return Err(e),
        Ok(None) => {}
    }
    if let Some(repo) = repo_from_parked_domain(state, headers) {
        return Ok(HostRoute {
            repo,
            host_branch: None,
        });
    }
    let has_parked = state
        .parked_domains
        .as_ref()
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    if has_parked && !host_is_node_apex(node_fqdn, headers) {
        return Err(HostRouteError::NotFound);
    }
    match default_http_repo_from_apex(state) {
        Some(repo) => Ok(HostRoute {
            repo,
            host_branch: None,
        }),
        None => Err(HostRouteError::NotFound),
    }
}

/// Repo for a request `Host`: `{repo}.{node}` subdomain, else a parked domain, else the apex
/// default (**`RELAY_DEFAULT_REPO`** / **`relay-master`**).
///
/// Unmatched/malformed node subdomains return `None` (fail-closed). Prefer [`resolve_host_route`]
/// when the caller must distinguish HTTP 400 from 404.
pub fn repo_from_host_or_default(
    state: &crate::types::AppState,
    node_fqdn: Option<&str>,
    headers: &HeaderMap,
) -> Option<String> {
    resolve_host_route(state, node_fqdn, headers)
        .ok()
        .map(|r| r.repo)
}

/// Resolve the branch name from `X-Relay-Branch` header only, defaults to **main**.
/// For HTTP handlers that know the repo, prefer [`branch_for_request`] so the bare repo's `HEAD` is used.
pub fn branch_from(headers: &HeaderMap) -> String {
    if let Some(h) = headers
        .get(crate::types::HEADER_BRANCH)
        .and_then(|v| v.to_str().ok())
    {
        if !h.is_empty() {
            return h.to_string();
        }
    }
    crate::types::DEFAULT_BRANCH.to_string()
}

/// Branch for a request: Host `{repo}--{slug}` when present (wins over `X-Relay-Branch`),
/// else optional `X-Relay-Branch`, else repo default branch, else **`main`**.
pub fn branch_for_request(
    headers: &HeaderMap,
    state: &crate::types::AppState,
    repo_name: Option<&str>,
) -> String {
    branch_for_request_with_host(headers, state, repo_name, None)
}

/// Same as [`branch_for_request`], using a resolved [`HostRoute`].
pub fn branch_for_route(
    headers: &HeaderMap,
    state: &crate::types::AppState,
    route: &HostRoute,
) -> String {
    branch_for_request_with_host(
        headers,
        state,
        Some(route.repo.as_str()),
        route.host_branch.as_deref(),
    )
}

fn branch_for_request_with_host(
    headers: &HeaderMap,
    state: &crate::types::AppState,
    repo_name: Option<&str>,
    host_branch: Option<&str>,
) -> String {
    if let Some(b) = host_branch.map(str::trim).filter(|s| !s.is_empty()) {
        return b.to_string();
    }
    if let Some(h) = headers
        .get(crate::types::HEADER_BRANCH)
        .and_then(|v| v.to_str().ok())
    {
        if !h.is_empty() {
            return h.to_string();
        }
    }
    if let Some(name) = repo_name {
        if let Some(b) = default_branch_for_repo(state, name) {
            return b;
        }
    }
    crate::types::DEFAULT_BRANCH.to_string()
}

fn default_branch_for_repo(state: &crate::types::AppState, name: &str) -> Option<String> {
    if let crate::types::ServeContext::LocalWorktree {
        checked_out_branch,
        repo_name,
        ..
    } = &state.serve_context
    {
        if repo_name == name {
            return Some(checked_out_branch.clone());
        }
    }
    crate::git::default_branch_from_bare_head(&state.repo_path, name)
}

/// Minimal URL percent-decoder wrapper used by handlers.
/// Returns a percent-decoder so callers can choose utf8 lossless decoding.
pub fn url_decode(input: &str) -> percent_encoding::PercentDecode<'_> {
    percent_decode_str(input)
}

/// List branch names from a repository
pub fn list_branches(repo: &Repository) -> Vec<String> {
    let mut out = vec![];
    if let Ok(mut iter) = repo.branches(None) {
        while let Some(Ok((b, _))) = iter.next() {
            if let Ok(name) = b.name() {
                if let Some(s) = name {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    fn host(h: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert("host", HeaderValue::from_str(h).unwrap());
        m
    }

    #[test]
    fn host_without_port_strips_ipv4_and_bracket_v6() {
        assert_eq!(
            host_without_port("dfw1.relaygateway.net:8080"),
            "dfw1.relaygateway.net"
        );
        assert_eq!(host_without_port("127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(host_without_port("[::1]:8080"), "::1");
        assert_eq!(host_without_port("localhost"), "localhost");
    }

    #[test]
    fn node_ops_api_allows_apex_and_loopback() {
        let node = Some("dfw1.relaygateway.net");
        assert!(host_is_node_ops_api(node, &host("dfw1.relaygateway.net")));
        assert!(host_is_node_ops_api(
            node,
            &host("dfw1.relaygateway.net:8080")
        ));
        assert!(host_is_node_ops_api(node, &host("127.0.0.1:8080")));
        assert!(host_is_node_ops_api(node, &host("localhost")));
        assert!(host_is_node_ops_api(node, &host("[::1]:8080")));
        assert!(host_is_node_ops_api(None, &host("anything.example")));
    }

    #[test]
    fn node_ops_api_rejects_parked_and_repo_subdomain() {
        let node = Some("dfw1.relaygateway.net");
        assert!(!host_is_node_ops_api(node, &host("clevertree.net")));
        assert!(!host_is_node_ops_api(
            node,
            &host("clevertree-site.dfw1.relaygateway.net")
        ));
    }

    #[test]
    fn parse_node_host_label_splits_on_last_delimiter() {
        assert_eq!(
            parse_node_host_label("node1.node-a.local", "node-a.local"),
            NodeHostLabel::Label {
                repo: "node1".into(),
                host_branch: None,
            }
        );
        assert_eq!(
            parse_node_host_label("node1--master.node-a.local", "node-a.local"),
            NodeHostLabel::Label {
                repo: "node1".into(),
                host_branch: Some("master".into()),
            }
        );
        assert_eq!(
            parse_node_host_label("my--app--feature-auth.node-a.local", "node-a.local"),
            NodeHostLabel::Label {
                repo: "my--app".into(),
                host_branch: Some("feature-auth".into()),
            }
        );
        assert_eq!(
            parse_node_host_label("node-a.local", "node-a.local"),
            NodeHostLabel::NotSubdomain
        );
        assert_eq!(
            parse_node_host_label("--master.node-a.local", "node-a.local"),
            NodeHostLabel::Malformed
        );
        assert_eq!(
            parse_node_host_label("node1--.node-a.local", "node-a.local"),
            NodeHostLabel::Malformed
        );
    }
}
