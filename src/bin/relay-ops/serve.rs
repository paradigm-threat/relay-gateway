use crate::config::OpsConfig;
use crate::inventory::Inventory;
use crate::jobs::Jobs;
use crate::probe::{
    dead_ingress_ips, healthy_fleet_ingress_ips, probe_fleet, IngressProbe, NodeProbe,
};
use crate::topology::FleetFile;
use crate::vercel::Vercel;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct App {
    pub mesh_log: Arc<crate::mesh_log::MeshLog>,
    pub cfg: OpsConfig,
    pub gitlab_url: String,
    pub inner: Arc<Mutex<Inner>>,
    pub jobs: Jobs,
    #[cfg(unix)]
    pub tray_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::tray::TrayView>>,
}

pub struct Inner {
    pub fleet: FleetFile,
    pub topology_source: String,
    pub nodes: Vec<NodeProbe>,
    pub ingress: Option<IngressProbe>,
    pub live_peers: Vec<String>,
    pub last_error: Option<String>,
    /// Last tray snapshot (so mail-only polls can refresh the blue inbox dot).
    #[cfg(unix)]
    pub last_tray: Option<crate::tray::TrayView>,
    pub inbox_unread: usize,
    pub services: Vec<crate::services::ServiceStatus>,
}

#[derive(Serialize)]
struct Snapshot {
    gitlab_url: String,
    topology_source: String,
    git_port: u16,
    inventory: Inventory,
    nodes: Vec<NodeJson>,
    ingress: Option<IngressProbe>,
    live_peers: Vec<String>,
    catalog_repos: Vec<String>,
    /// Most recent job (compat). Prefer `jobs` when present.
    job: Option<crate::jobs::JobState>,
    /// All recent jobs, newest first — per-target sync can run concurrently.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    jobs: Vec<crate::jobs::JobState>,
    last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit: Option<crate::credit::CreditSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// Unified `#relay` fleet log + derived per-repo mesh state.
    mesh_log: crate::mesh_log::MeshLogSnapshot,
    /// Ergo IRC, chat API, MCP, relay-gateway per node, MX :25.
    services: Vec<crate::services::ServiceStatus>,
    /// `ok` | `error` — clients that cannot reach relay-ops show `offline`.
    fleet_status: &'static str,
}

#[derive(Serialize)]
struct NodeJson {
    fqdn: String,
    dns: Vec<String>,
    tcp22: bool,
    tcp443: bool,
    tcp_git: bool,
    https_config: Option<crate::probe::ConfigProbe>,
    git_tips: Vec<crate::probe::GitTip>,
    healthy: bool,
    missing_repos: Vec<String>,
    drift: Vec<crate::probe::RepoDrift>,
    sync_anomalies: Vec<crate::probe::SyncAnomaly>,
    sync_ok: bool,
    index_ok: bool,
    index_stale_repos: Vec<crate::probe::IndexStaleRepo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    index_pending_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    index_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    configured_peers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unreachable_peers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ownership_bad_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http: Option<crate::probe::HttpTrafficProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rum: Option<crate::probe::RumProbe>,
    ssh_ok: Option<bool>,
    host_key_changed: bool,
    install_present: Option<bool>,
    recommendation: Option<crate::recommend::Recommendation>,
    visible_actions: crate::recommend::VisibleActions,
    role: Option<String>,
    fleet_dns: bool,
    deploy_target: Option<String>,
}

pub async fn refresh_inner(app: &App) {
    let gitlab = app.gitlab_url.clone();
    let cfg = app.cfg.clone();
    match crate::gitlab::load_topology(&cfg, &gitlab).await {
        Ok((mut fleet, source)) => {
            let (mut nodes, ingress, live_peers) =
                probe_fleet(&fleet, Some(gitlab.as_str())).await;
            if Inventory::collect(&cfg).admin_ready {
                attach_ssh_diags(&cfg, &fleet, &mut nodes).await;
            }
            fleet.union_peers(&live_peers);
            if cfg.auto_drop() {
                if let (Some(ing), Some(tok)) = (ingress.as_ref(), cfg.vercel_token.as_deref()) {
                    // Publisher-only: never push mesh node IPs into fleet A.
                    let keep = healthy_fleet_ingress_ips(&nodes, &fleet);
                    let stale = dead_ingress_ips(ing, &keep);
                    let missing = keep
                        .iter()
                        .filter(|ip| !ing.dns.iter().any(|d| d == *ip))
                        .cloned()
                        .collect::<Vec<_>>();
                    let needs_reconcile = !keep.is_empty() && (!stale.is_empty() || !missing.is_empty());
                    if needs_reconcile {
                        if let Ok(v) = Vercel::new(tok, cfg.vercel_team_id.as_deref()) {
                            match v.reconcile_fleet_a(&ing.fqdn, &keep).await {
                                Ok(msg) => {
                                    tracing::info!("{msg}");
                                    if !stale.is_empty() {
                                        crate::notify::notify(
                                            cfg.slack_webhook.as_deref(),
                                            &format!(
                                                "relay-ops fleet ingress sync: dropped stale A {stale:?}"
                                            ),
                                        )
                                        .await;
                                    }
                                    if !missing.is_empty() {
                                        crate::notify::notify(
                                            cfg.slack_webhook.as_deref(),
                                            &format!(
                                                "relay-ops fleet ingress sync: added missing A {missing:?}"
                                            ),
                                        )
                                        .await;
                                    }
                                }
                                Err(e) => tracing::warn!("auto fleet-dns: {e:#}"),
                            }
                        }
                    }
                }
            }
            let mail_host = crate::mail::MailTarget::resolve(&cfg, &fleet).host;
            let services = crate::services::collect(
                crate::mesh_log::ops_irc_endpoint(app),
                &app.mesh_log.snapshot(0),
                &mail_host,
                &nodes,
            )
            .await;
            let services_down = services.iter().filter(|s| !s.ok).count();
            let unhealthy = crate::probe::attention_nodes(&nodes);
            let nlen = nodes.len();
            let down = crate::probe::down_nodes(&nodes);
            let sync = crate::probe::sync_issue_nodes(&nodes);
            let index_stale = crate::probe::index_stale_nodes(&nodes);
            let summary = nodes
                .iter()
                .map(|n| {
                    let st = if !n.healthy {
                        "down"
                    } else if !n.sync_ok {
                        "sync"
                    } else if !n.index_ok {
                        "index"
                    } else {
                        "up"
                    };
                    format!("{} {st}", n.fqdn)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let (inbox_total, inbox_unread, inbox_boxes) =
                if let Some(items) = load_inbox_list_opt(&cfg, &fleet).await {
                    crate::mail_irc::on_inbox_poll(app, &items);
                    crate::mail::summarize_inbox(&items)
                } else {
                    (0, 0, Vec::new())
                };
            #[cfg(unix)]
            let tray_view = {
                let inv = crate::inventory::Inventory::collect(&cfg);
                let mut summary = summary.clone();
                if inbox_unread > 0 {
                    summary = format!("{summary}\n{inbox_unread} unread in Inbox");
                }
                crate::tray::TrayView {
                    services_down,
                    unhealthy,
                    inbox_unread,
                    inbox_total,
                    inbox_boxes: inbox_boxes.clone(),
                    down,
                    sync,
                    index_stale,
                    nodes: nlen,
                    summary,
                    mode: if inv.admin_ready {
                        "Admin".into()
                    } else {
                        "Observer".into()
                    },
                    lines: crate::tray::menu_lines(&nodes, &fleet, ingress.as_ref()),
                }
            };
            let mut g = app.inner.lock().await;
            g.fleet = fleet;
            g.topology_source = source;
            g.nodes = nodes;
            g.ingress = ingress;
            g.live_peers = live_peers;
            g.inbox_unread = inbox_unread;
            g.services = services;
            #[cfg(unix)]
            {
                g.last_tray = Some(tray_view.clone());
            }
            g.last_error = None;
            drop(g);
            #[cfg(unix)]
            if let Some(tx) = &app.tray_tx {
                let _ = tx.send(tray_view);
            }
            let _ = (inbox_total, inbox_boxes);
        }
        Err(e) => {
            app.inner.lock().await.last_error = Some(format!("{e:#}"));
        }
    }
}

async fn attach_ssh_diags(cfg: &OpsConfig, fleet: &FleetFile, nodes: &mut [NodeProbe]) {
    crate::ssh::attach_diags(cfg, fleet, nodes).await;
    crate::ssh::attach_repo_ownership(cfg, fleet, nodes).await;
}

/// Full Maildir list. `None` on failure so callers can keep the previous badge.
async fn load_inbox_list_opt(
    cfg: &OpsConfig,
    fleet: &FleetFile,
) -> Option<Vec<crate::mail::MailListItem>> {
    let cfg = cfg.clone();
    let fleet = fleet.clone();
    match tokio::task::spawn_blocking(move || crate::mail::list_messages(&cfg, &fleet)).await {
        Ok(Ok(items)) => Some(items),
        Ok(Err(e)) => {
            tracing::debug!("inbox poll: {e:#}");
            None
        }
        Err(e) => {
            tracing::debug!("inbox poll join: {e:#}");
            None
        }
    }
}

#[cfg(unix)]
fn apply_inbox_to_tray_view(
    view: &mut crate::tray::TrayView,
    total: usize,
    unread: usize,
    boxes: Vec<crate::mail::InboxBox>,
) {
    view.inbox_total = total;
    view.inbox_unread = unread;
    view.inbox_boxes = boxes;
    view.summary = view
        .summary
        .lines()
        .filter(|l| !l.contains("unread in Inbox"))
        .collect::<Vec<_>>()
        .join("\n");
    if unread > 0 {
        view.summary = format!("{}\n{unread} unread in Inbox", view.summary.trim_end());
    }
}

/// Refresh tray inbox section (blue dot + per-box menu), reusing last fleet tray view.
/// Also drives IRC DM “new mail” notifies when `RELAY_OPS_MAIL_IRC=1`.
async fn refresh_inbox_badge(app: &App) {
    let (cfg, fleet, prev_unread, prev_boxes) = {
        let g = app.inner.lock().await;
        #[cfg(unix)]
        let boxes = g
            .last_tray
            .as_ref()
            .map(|v| v.inbox_boxes.clone())
            .unwrap_or_default();
        #[cfg(not(unix))]
        let boxes: Vec<crate::mail::InboxBox> = Vec::new();
        (app.cfg.clone(), g.fleet.clone(), g.inbox_unread, boxes)
    };
    let Some(items) = load_inbox_list_opt(&cfg, &fleet).await else {
        return;
    };
    // IRC notify uses the full id list (dedup via local seen set) even when counts unchanged.
    crate::mail_irc::on_inbox_poll(app, &items);

    let (total, unread, boxes) = crate::mail::summarize_inbox(&items);
    let same = unread == prev_unread
        && boxes.len() == prev_boxes.len()
        && boxes.iter().zip(prev_boxes.iter()).all(|(a, b)| {
            a.domain == b.domain && a.total == b.total && a.unread == b.unread
        });
    if same {
        return;
    }
    let mut g = app.inner.lock().await;
    g.inbox_unread = unread;
    #[cfg(unix)]
    if let Some(mut view) = g.last_tray.clone() {
        apply_inbox_to_tray_view(&mut view, total, unread, boxes);
        g.last_tray = Some(view.clone());
        if let Some(tx) = &app.tray_tx {
            let _ = tx.send(view);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (total, boxes);
    }
}

fn push_tray_inbox(app: &App, _inbox_unread: usize) {
    // Re-list so per-domain tray rows stay accurate after mark-read / mark-all.
    let app = app.clone();
    tokio::spawn(async move {
        refresh_inbox_badge(&app).await;
    });
}

/// Public alias for mail_irc mark/read paths (same tray refresh).
pub fn push_tray_inbox_public(app: &App) {
    push_tray_inbox(app, 0);
}

pub async fn serve(app: App, bind: &str) -> anyhow::Result<()> {
    refresh_inner(&app).await;
    let bg = app.clone();
    tokio::spawn(async move {
        loop {
            let secs = {
                let g = bg.inner.lock().await;
                crate::probe::next_probe_secs(
                    &g.nodes,
                    bg.cfg.probe_interval(),
                    bg.cfg.probe_interval_down(),
                )
            };
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            refresh_inner(&bg).await;
        }
    });
    // Inbox blue-dot + IRC mail notify poll — lighter than full fleet probe.
    // When MAIL_IRC is on, poll faster so tray/badge catch up even if a push path misses.
    let mail_bg = app.clone();
    tokio::spawn(async move {
        refresh_inbox_badge(&mail_bg).await;
        let secs = if crate::mail_irc::enabled() { 20u64 } else { 60u64 };
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            refresh_inbox_badge(&mail_bg).await;
        }
    });
    let fleet_write = Router::new()
        .route("/api/refresh", post(refresh))
        .route("/api/irc/resync", post(irc_resync))
        .route("/api/irc/log", post(irc_log))
        .route("/api/fleet-dns-drop", post(fleet_dns_drop))
        .route("/api/point-dns", post(point_dns))
        .route("/api/repair", post(repair_job))
        .route("/api/job", post(job))
        .route("/api/known-hosts-reset", post(known_hosts))
        .route_layer(axum::middleware::from_fn(require_fleet_manage));
    let router = Router::new()
        .route("/", get(ui_retired))
        .route("/chat-embed.html", get(chat_embed_retired))
        .route("/icon.png", get(icon_png))
        .route("/favicon.png", get(favicon_png))
        .route("/favicon.ico", get(favicon_png))
        .route("/api/snapshot", get(snapshot))
        .merge(fleet_write)
        .route("/api/git/refs", get(git_refs))
        .route("/api/git/tree", get(git_tree))
        .route("/api/git/file", get(git_file))
        .route("/api/mail/list", get(mail_list))
        .route("/api/mail/message", get(mail_message))
        .route("/api/mail/mark-read", post(mail_mark_read))
        .route("/api/mail/mark-read-all", post(mail_mark_read_all))
        .route("/api/auth/me", get(auth_me))
        .route("/api/auth/token", post(auth_token))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/auth/webauthn/register/start", post(auth_webauthn_register_start))
        .route("/api/auth/webauthn/register/finish", post(auth_webauthn_register_finish))
        .route("/api/auth/webauthn/login/start", post(auth_webauthn_login_start))
        .route("/api/auth/webauthn/login/finish", post(auth_webauthn_login_finish))
        .route("/api/auth/totp/enroll", post(auth_totp_enroll))
        .route("/api/auth/totp/verify", post(auth_totp_verify))
        .route("/api/auth/irc-challenge/start", post(auth_irc_challenge_start))
        .route("/api/auth/irc-challenge/poll", post(auth_irc_challenge_poll))
        .route("/api/auth/oauth/authorize", post(auth_oauth_authorize))
        .route("/api/auth/oauth/token", post(auth_oauth_token))
        .route("/api/mcp-tools", get(mcp_tools))
        .route("/api/mcp-auth", get(mcp_auth_proxy))
        .layer(clevos_cors())
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("relay-ops API http://{bind} (Fleet HTML retired — use ClevOS + IRC #relay)");
    axum::serve(listener, router).await?;
    Ok(())
}

/// Credentialed CORS for ClevOS shells (SSO cookie + Fleet writes from the browser).
/// Origins: `clevos.app`, `*.clevos.app`, loopback, plus `RELAY_OPS_CORS_ORIGINS` (comma list).
fn clevos_cors() -> tower_http::cors::CorsLayer {
    use axum::http::{header, HeaderValue, Method};
    use tower_http::cors::{AllowOrigin, CorsLayer};
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            origin
                .to_str()
                .map(relay_server::clevos_auth::origin_allowed)
                .unwrap_or(false)
        }))
        .allow_credentials(true)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION, header::ACCEPT])
}

/// Fleet mutation requires a ClevOS session whose account holds `fleet.manage` in
/// `catalog/permissions.json`, or the chat-host MCP service token (`X-Relay-Ops-Service`),
/// which forwards only after its own `fleet.manage` check.
async fn require_fleet_manage(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let headers = req.headers();
    let service_ok = std::env::var("RELAY_OPS_SERVICE_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .zip(headers.get("x-relay-ops-service").and_then(|v| v.to_str().ok()))
        .map(|(want, got)| want == got.trim())
        .unwrap_or(false);
    if service_ok {
        return next.run(req).await;
    }
    let Some(sess) = relay_server::clevos_auth::session_from_headers(headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "authentication_required",
                "hint": "Sign in with a ClevOS account granted fleet.manage",
            })),
        )
            .into_response();
    };
    let perms = relay_server::permissions::Permissions::load_default();
    if !perms.has_grant(&sess.irc_account, relay_server::permissions::GRANT_FLEET_MANAGE) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "fleet_manage_required",
                "irc_account": sess.irc_account,
                "hint": "Grant fleet.manage in relay-master/catalog/permissions.json",
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Fleet HTML UI retired — ClevOS desktop + IRC `#relay` are the operator surfaces.
async fn ui_retired() -> impl IntoResponse {
    (
        StatusCode::GONE,
        [("content-type", "text/html; charset=utf-8")],
        concat!(
            "<!doctype html><meta charset=utf-8><title>Fleet UI retired</title>",
            "<body style=\"font:16px system-ui;max-width:40rem;margin:2rem auto;padding:0 1rem\">",
            "<h1>Fleet UI retired</h1>",
            "<p>Operator UI is <strong>ClevOS</strong>. Real-time mesh log is IRC ",
            "<code>#relay</code> (all pub/mesh nodes). Mutate APIs remain under ",
            "<code>/api/*</code> for MCP.</p>",
            "<p>Open <a href=\"https://clevos.app/\">clevos.app</a> · join ",
            "<code>#relay</code> in Chat.</p></body>"
        ),
    )
}

async fn chat_embed_retired() -> impl IntoResponse {
    (
        StatusCode::GONE,
        [("content-type", "text/html; charset=utf-8")],
        concat!(
            "<!doctype html><meta charset=utf-8><title>Embed retired</title>",
            "<body style=\"font:14px system-ui;padding:1rem\">",
            "<p>Chat embed retired. Mount Clevertree room on <code>#relay</code> in ClevOS.</p>",
            "</body>"
        ),
    )
}

async fn icon_png() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            ("content-type", "image/png"),
            ("cache-control", "public, max-age=86400"),
        ],
        include_bytes!("icon.png").as_slice(),
    )
}

async fn favicon_png() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            ("content-type", "image/png"),
            ("cache-control", "public, max-age=86400"),
        ],
        include_bytes!("favicon.png").as_slice(),
    )
}

async fn mcp_tools() -> impl IntoResponse {
    match std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ops/mcp-tools.json"),
    ) {
        Ok(s) => (StatusCode::OK, [("content-type", "application/json")], s).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            format!("ops/mcp-tools.json: {e}"),
        )
            .into_response(),
    }
}

/// Proxy Clevertree chat-host MCP auth fleet snapshot (pending challenges + codes).
async fn mcp_auth_proxy() -> impl IntoResponse {
    // Prefer explicit URL. Default to public chat-host path when a fleet secret is
    // configured (operator laptop); otherwise loopback for colocated pub1.
    let base = std::env::var("RELAY_CLEVERTREE_MCP_AUTH_URL").unwrap_or_else(|_| {
        if std::env::var("CLEVERTREE_MCP_AUTH_FLEET_SECRET")
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            "https://api.clevertree.chat/api/mcp-auth/fleet".to_string()
        } else {
            "http://127.0.0.1:8790/api/mcp-auth/fleet".to_string()
        }
    });
    let url = base.trim().to_string();
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                [("content-type", "application/json")],
                format!(r#"{{"ok":false,"error":"client:{e}"}}"#),
            )
                .into_response();
        }
    };
    let mut req = client.get(&url);
    if let Ok(secret) = std::env::var("CLEVERTREE_MCP_AUTH_FLEET_SECRET") {
        let s = secret.trim();
        if !s.is_empty() {
            req = req.header("X-Clevertree-Fleet-Auth", s);
        }
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_else(|_| "{}".into());
            let code = if status.is_success() {
                StatusCode::OK
            } else {
                StatusCode::BAD_GATEWAY
            };
            (code, [("content-type", "application/json")], body).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            [("content-type", "application/json")],
            format!(r#"{{"ok":false,"error":"unreachable","detail":"{e}","url":"{url}"}}"#),
        )
            .into_response(),
    }
}

async fn snapshot(State(app): State<App>) -> Json<Snapshot> {
    let g = app.inner.lock().await;
    let inv = Inventory::collect(&app.cfg);
    let nodes = g
        .nodes
        .iter()
        .map(|n| {
            let meta = g.fleet.node(&n.fqdn);
            let node_ip = n.dns.first().map(|s| s.as_str());
            let fleet_dns = meta.map(|m| m.participates_in_fleet_dns()).unwrap_or(true);
            // Direction awareness: a replica that reported `non_ff_replica_ahead` on #relay is
            // AHEAD of its publisher — never offer to sync it down.
            let mut n = n.clone();
            for d in n.drift.iter_mut() {
                if d.kind == crate::probe::DriftKind::ReplicaBehind
                    && app.mesh_log.node_reports_ahead(&n.fqdn, &d.repo, &d.branch)
                {
                    d.kind = crate::probe::DriftKind::ReplicaAhead;
                }
            }
            let n = &n;
            let (rec, vis) = crate::recommend::for_node(n, node_ip, fleet_dns);
            NodeJson {
                fqdn: n.fqdn.clone(),
                dns: n.dns.clone(),
                tcp22: n.tcp22,
                tcp443: n.tcp443,
                tcp_git: n.tcp_git,
                https_config: n.https_config.clone(),
                git_tips: n.git_tips.clone(),
                healthy: n.healthy,
                missing_repos: n.missing_repos.clone(),
                drift: n.drift.clone(),
                sync_anomalies: n.sync_anomalies.clone(),
                sync_ok: n.sync_ok,
                index_ok: n.index_ok,
                index_stale_repos: n.index_stale_repos.clone(),
                index_pending_repos: n.index_pending_repos.clone(),
                index_errors: n.index_errors.clone(),
                configured_peers: n.configured_peers.clone(),
                unreachable_peers: n.unreachable_peers.clone(),
                ownership_bad_repos: n.ownership_bad_repos.clone(),
                http: n.http.clone(),
                rum: n.rum.clone(),
                ssh_ok: n.ssh_ok,
                host_key_changed: n.host_key_changed,
                install_present: n.install_present,
                recommendation: rec,
                visible_actions: vis,
                role: meta.and_then(|m| m.role.clone()),
                fleet_dns,
                deploy_target: meta.and_then(|m| m.deploy_target.clone()),
            }
        })
        .collect();
    let credit = crate::credit::load_default().and_then(|f| crate::credit::snapshot_now(&f));
    let mut warnings = crate::probe::fleet_operator_warnings(&g.nodes, &g.fleet);
    if let Some(c) = credit.as_ref() {
        if c.scale_down_due {
            warnings.insert(
                0,
                format!(
                    "Credit scale-down due (~{:.0}d left on full fleet). Shrink peer list before destroying meshes. See ops/CREDIT_BURN.md",
                    c.days_to_scale_down_target.max(0.0)
                ),
            );
        }
    }
    Json(Snapshot {
        gitlab_url: app.gitlab_url.clone(),
        topology_source: g.topology_source.clone(),
        git_port: g.fleet.git_port(),
        inventory: inv,
        nodes,
        ingress: g.ingress.clone(),
        live_peers: g.live_peers.clone(),
        catalog_repos: crate::probe::expected_catalog_repos(&g.nodes, &g.fleet.git_repos),
        job: app.jobs.snapshot().await,
        jobs: app.jobs.snapshot_all().await,
        last_error: g.last_error.clone(),
        credit,
        warnings,
        mesh_log: app.mesh_log.snapshot(400),
        fleet_status: if g.last_error.is_none()
            && crate::probe::attention_nodes(&g.nodes) == 0
            && crate::services::overall(&g.services) == "ok"
        {
            "ok"
        } else {
            "error"
        },
        services: g.services.clone(),
    })
}

#[derive(Deserialize, Default)]
struct IrcResyncBody {
    #[serde(default)]
    node: String,
}

/// `POST /api/irc/resync` — ask #relay to re-announce manifests (`RESYNC node=…`). Replicas pull
/// over git:// themselves; relay-ops never executes anything on the nodes for this.
async fn irc_resync(State(app): State<App>, body: Option<Json<IrcResyncBody>>) -> Response {
    let node = body.map(|b| b.0.node).unwrap_or_default();
    match app.mesh_log.resync(&node) {
        Ok(()) => {
            let bg = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                refresh_inner(&bg).await;
            });
            (StatusCode::ACCEPTED, "RESYNC sent to #relay").into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    }
}

#[derive(Deserialize)]
struct IrcLogBody {
    text: String,
}

/// `POST /api/irc/log` — append an operator/UI line to the shared `#relay` log.
async fn irc_log(State(app): State<App>, Json(body): Json<IrcLogBody>) -> Response {
    let text: String = body.text.chars().take(300).collect();
    match app.mesh_log.send_text(&format!("ops-ui {text}")) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    }
}

async fn refresh(State(app): State<App>) -> impl IntoResponse {
    refresh_inner(&app).await;
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct FqdnIp {
    #[serde(default)]
    fqdn: String,
    ip: Option<String>,
    #[serde(default)]
    ips: Vec<String>,
}

async fn fleet_dns_drop(State(app): State<App>) -> impl IntoResponse {
    let inv = Inventory::collect(&app.cfg);
    if !inv.vercel_token {
        return (StatusCode::BAD_REQUEST, "needs Vercel token".to_string());
    }
    let g = app.inner.lock().await;
    let Some(ing) = g.ingress.clone() else {
        return (
            StatusCode::BAD_REQUEST,
            "no fleetIngress in topology".into(),
        );
    };
    let keep = healthy_fleet_ingress_ips(&g.nodes, &g.fleet);
    drop(g);
    if keep.is_empty() {
        return (
            StatusCode::CONFLICT,
            "no healthy publisher fleetDns nodes; refusing to empty fleet A set".into(),
        );
    }
    match Vercel::new(
        app.cfg.vercel_token.as_deref().unwrap(),
        app.cfg.vercel_team_id.as_deref(),
    ) {
        Ok(v) => match v.reconcile_fleet_a(&ing.fqdn, &keep).await {
            Ok(msg) => (StatusCode::OK, msg),
            Err(e) => (StatusCode::BAD_GATEWAY, format!("{e:#}")),
        },
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn point_dns(State(app): State<App>, Json(body): Json<FqdnIp>) -> impl IntoResponse {
    if !Inventory::collect(&app.cfg).vercel_token {
        return (StatusCode::BAD_REQUEST, "needs Vercel token".to_string());
    }
    let Some(ip) = body.ip.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "ip required".into());
    };
    match Vercel::new(
        app.cfg.vercel_token.as_deref().unwrap(),
        app.cfg.vercel_team_id.as_deref(),
    ) {
        Ok(v) => match v.point_a(&body.fqdn, &ip).await {
            Ok(msg) => (StatusCode::OK, msg),
            Err(e) => (StatusCode::BAD_GATEWAY, format!("{e:#}")),
        },
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn repair_job(State(app): State<App>, Json(body): Json<FqdnIp>) -> impl IntoResponse {
    if !ssh_ops_allowed() {
        return (
            StatusCode::FORBIDDEN,
            "SSH ops disabled — set RELAY_OPS_ALLOW_SSH=1 (dev) or use IRC irc_resync".to_string(),
        );
    }
    // Repair = Linode seed redeploy (`update` job).
    if !Inventory::collect(&app.cfg).admin_ready {
        return (StatusCode::BAD_REQUEST, "needs ssh + identity".to_string());
    }
    let fleet = match app.inner.lock().await.fleet.filtered(Some(body.fqdn.as_str())) {
        Ok(f) => f,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let cfg = app.cfg.clone();
    let target = body.fqdn.clone();
    match app
        .jobs
        .start_blocking("update", &target, {
            let cfg = cfg.clone();
            let fleet = fleet.clone();
            move || crate::fleet_cmd::update(&cfg, &fleet, true, true, false)
        })
        .await
    {
        Ok(id) => (StatusCode::ACCEPTED, format!("job {id} started")),
        Err(e) => (StatusCode::CONFLICT, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct JobReq {
    kind: String,
    fqdn: Option<String>,
    ip: Option<String>,
    repo: Option<String>,
    peer: Option<String>,
    mcp: Option<bool>,
    piper: Option<String>,
    npm_pkgs: Option<String>,
    translation: Option<String>,
    translation_pkgs: Option<String>,
    libretranslate: Option<String>,
    inbound_mail: Option<String>,
    mail_domains: Option<String>,
    mail_user: Option<String>,
    mail_hostname: Option<String>,
    drop_unhealthy: Option<bool>,
    dry_run: Option<bool>,
}

/// SSH-backed job kinds — development-only unless `RELAY_OPS_ALLOW_SSH=1`.
fn ssh_job_kind(kind: &str) -> bool {
    matches!(
        kind,
        "ssh-check"
            | "sync"
            | "ensure-bare"
            | "repair"
            | "update"
            | "fix-repo-ownership"
            | "known-hosts-reset"
            | "install-deploy-key"
            | "peer-fetch"
    )
}

fn ssh_ops_allowed() -> bool {
    matches!(
        std::env::var("RELAY_OPS_ALLOW_SSH")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

async fn job(State(app): State<App>, Json(body): Json<JobReq>) -> impl IntoResponse {
    let inv = Inventory::collect(&app.cfg);
    let kind = body.kind.as_str();
    if ssh_job_kind(kind) && !ssh_ops_allowed() {
        return (
            StatusCode::FORBIDDEN,
            "SSH ops disabled in production — use IRC irc_resync / #relay (set RELAY_OPS_ALLOW_SSH=1 for development)".to_string(),
        );
    }
    let needs_admin = !matches!(kind, "health" | "ssl" | "hosts");
    if needs_admin && !inv.admin_ready {
        return (StatusCode::BAD_REQUEST, "needs ssh + identity".to_string());
    }
    if matches!(kind, "fleet-dns" | "fleet-dns-drop") && !inv.vercel_token {
        return (StatusCode::BAD_REQUEST, "needs Vercel token".to_string());
    }
    let (fleet_all, source) = {
        let g = app.inner.lock().await;
        (g.fleet.clone(), g.topology_source.clone())
    };
    let fleet = match fleet_all.filtered(body.fqdn.as_deref()) {
        Ok(f) => f,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let cfg = app.cfg.clone();
    let target = body.fqdn.clone().unwrap_or_else(|| {
        fleet
            .nodes
            .iter()
            .map(|n| n.fqdn.clone())
            .collect::<Vec<_>>()
            .join(",")
    });
    let started = match kind {
        "hosts" => {
            app.jobs
                .start_blocking("hosts", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    let source = source.clone();
                    move || Ok(crate::fleet_cmd::hosts_text(&cfg, &fleet, &source))
                })
                .await
        }
        "health" => {
            let mcp = body.mcp.unwrap_or(false);
            app.jobs
                .start_async("health", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || async move { crate::fleet_cmd::health(&cfg, &fleet, mcp).await }
                })
                .await
        }
        "ssl" => {
            app.jobs
                .start_async("ssl", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || async move { crate::fleet_cmd::ssl_check(&cfg, &fleet).await }
                })
                .await
        }
        "ssh-check" => {
            app.jobs
                .start_blocking("ssh-check", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::ssh_check(&cfg, &fleet, false)
                })
                .await
        }
        "drift" => {
            app.jobs
                .start_blocking("drift", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::drift(&cfg, &fleet, false)
                })
                .await
        }
        "sync" => {
            // Default peer-fetch source to the fleet publisher when the UI omits `peer`.
            // (Empty argv cannot cross OpenSSH reliably — see SYNC_REMOTE sentinel.)
            let peer = body
                .peer
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty() && *p != "-")
                .map(|s| s.to_string())
                .or_else(|| fleet_all.publisher_fqdn().map(|s| s.to_string()));
            app.jobs
                .start_blocking("sync", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::sync_node(&cfg, &fleet, false, peer.as_deref())
                })
                .await
        }
        "repair" => {
            app.jobs
                .start_blocking("repair", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::remote_install(&cfg, &fleet, false, "repair", None)
                })
                .await
        }
        "update" | "deploy-all" => {
            app.jobs
                .start_blocking("update", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::update(&cfg, &fleet, false, true, false)
                })
                .await
        }
        "features-set" => {
            let env_body = crate::fleet_cmd::features_env(
                body.piper.as_deref(),
                body.npm_pkgs.as_deref(),
                body.translation.as_deref(),
                body.translation_pkgs.as_deref(),
                body.libretranslate.as_deref(),
                body.inbound_mail.as_deref(),
                body.mail_domains.as_deref(),
                body.mail_user.as_deref(),
                body.mail_hostname.as_deref(),
            );
            app.jobs
                .start_blocking("features-set", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || {
                        crate::fleet_cmd::remote_install(
                            &cfg,
                            &fleet,
                            false,
                            "reconfigure-features",
                            Some(&env_body),
                        )
                    }
                })
                .await
        }
        "reclone-repo" => {
            let Some(repo) = body.repo.clone() else {
                return (StatusCode::BAD_REQUEST, "repo required".into());
            };
            let peer = body.peer.clone();
            app.jobs
                .start_blocking("reclone-repo", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || {
                        crate::fleet_cmd::reclone_repo(&cfg, &fleet, false, &repo, peer.as_deref())
                    }
                })
                .await
        }
        "fix-bare-head" => {
            app.jobs
                .start_blocking("fix-bare-head", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || crate::fleet_cmd::fix_bare_head(&cfg, &fleet, false)
                })
                .await
        }
        "index-warm" => {
            let fqdn = body.fqdn.clone();
            let repo = body.repo.clone();
            let app2 = app.clone();
            app.jobs
                .start_async("index-warm", &target, {
                    let fleet = fleet.clone();
                    move || async move {
                        let result = crate::fleet_cmd::warm_stale_indexes(
                            &fleet,
                            fqdn.as_deref(),
                            repo.as_deref(),
                        )
                        .await;
                        refresh_inner(&app2).await;
                        result
                    }
                })
                .await
        }
        "fix-repo-ownership" => {
            let app2 = app.clone();
            app.jobs
                .start_async("fix-repo-ownership", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || async move {
                        let result = tokio::task::spawn_blocking({
                            let cfg = cfg.clone();
                            let fleet = fleet.clone();
                            move || crate::fleet_cmd::fix_repo_ownership(&cfg, &fleet, false)
                        })
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("job join: {e}")));
                        refresh_inner(&app2).await;
                        result
                    }
                })
                .await
        }
        "fleet-dns" => {
            let drop = body.drop_unhealthy.unwrap_or(false);
            let dry = body.dry_run.unwrap_or(true);
            app.jobs
                .start_async("fleet-dns", &target, {
                    let cfg = cfg.clone();
                    let fleet = fleet.clone();
                    move || async move {
                        crate::fleet_cmd::fleet_dns(&cfg, &fleet, drop, dry, None).await
                    }
                })
                .await
        }
        other => return (StatusCode::BAD_REQUEST, format!("unknown job kind {other}")),
    };
    match started {
        Ok(id) => (StatusCode::ACCEPTED, format!("job {id} started")),
        Err(e) => (StatusCode::CONFLICT, format!("{e:#}")),
    }
}

async fn known_hosts(State(app): State<App>, Json(body): Json<FqdnIp>) -> impl IntoResponse {
    if !ssh_ops_allowed() {
        return (
            StatusCode::FORBIDDEN,
            "SSH ops disabled — set RELAY_OPS_ALLOW_SSH=1 (dev) or use IRC #relay".to_string(),
        );
    }
    if !Inventory::collect(&app.cfg).admin_ready {
        return (StatusCode::BAD_REQUEST, "needs ssh + identity".to_string());
    }
    let (target, nodes) = {
        let g = app.inner.lock().await;
        if body.fqdn.trim().is_empty() {
            (
                "fleet".to_string(),
                fleet_known_hosts_targets(&g.nodes, &g.fleet),
            )
        } else {
            let mut ips = Vec::new();
            if let Some(ip) = body.ip.filter(|s| !s.trim().is_empty()) {
                ips.push(ip);
            }
            ips.extend(body.ips.into_iter().filter(|s| !s.trim().is_empty()));
            if let Some(n) = g.nodes.iter().find(|n| n.fqdn == body.fqdn) {
                ips.extend(n.dns.iter().cloned());
            }
            (body.fqdn.clone(), vec![(body.fqdn.clone(), ips)])
        }
    };
    let result =
        tokio::task::spawn_blocking(move || crate::jobs::reset_known_hosts_many(&nodes)).await;
    let recorded = match result {
        Ok(inner) => inner,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("join: {e}")),
    };
    let ok = recorded.is_ok();
    let msg = match &recorded {
        Ok(m) => m.clone(),
        Err(e) => format!("{e:#}"),
    };
    let _ = app
        .jobs
        .record_finished("known-hosts-reset", &target, recorded)
        .await;
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        msg,
    )
}

fn fleet_known_hosts_targets(
    nodes: &[crate::probe::NodeProbe],
    _fleet: &crate::topology::FleetFile,
) -> Vec<(String, Vec<String>)> {
    nodes
        .iter()
        .map(|n| (n.fqdn.clone(), n.dns.clone()))
        .collect()
}

#[derive(Deserialize)]
struct BrowseQ {
    fqdn: String,
    repo: String,
    #[serde(default)]
    git_ref: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

async fn browse_port(app: &App, fqdn: &str) -> Result<u16, String> {
    let g = app.inner.lock().await;
    if !g
        .fleet
        .nodes
        .iter()
        .any(|n| n.fqdn.eq_ignore_ascii_case(fqdn))
    {
        return Err("unknown fleet host".into());
    }
    Ok(g.fleet.git_port())
}

async fn git_refs(State(app): State<App>, Query(q): Query<BrowseQ>) -> Response {
    let port = match browse_port(&app, &q.fqdn).await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e})),
            )
                .into_response()
        }
    };
    match crate::browse::list_heads(&q.fqdn, port, &q.repo).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

async fn git_tree(State(app): State<App>, Query(q): Query<BrowseQ>) -> Response {
    let port = match browse_port(&app, &q.fqdn).await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e})),
            )
                .into_response()
        }
    };
    let git_ref = q.git_ref.as_deref().unwrap_or("main");
    let prefix = q.prefix.as_deref().unwrap_or("");
    match crate::browse::list_tree(&q.fqdn, port, &q.repo, git_ref, prefix).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

async fn git_file(State(app): State<App>, Query(q): Query<BrowseQ>) -> Response {
    let port = match browse_port(&app, &q.fqdn).await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e})),
            )
                .into_response()
        }
    };
    let git_ref = q.git_ref.as_deref().unwrap_or("main");
    let Some(path) = q.path.filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "path required"})),
        )
            .into_response();
    };
    match crate::browse::show_file(&q.fqdn, port, &q.repo, git_ref, &path).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct MailIdQ {
    id: String,
}

fn resolve_mail_account(headers: &axum::http::HeaderMap) -> Result<String, Response> {
    if let Some(sess) = relay_server::clevos_auth::session_from_headers(headers) {
        return Ok(sess.irc_account);
    }
    // Browsers always send Origin on CORS requests: web pages must sign in. Local tools
    // (tray hook, colocated chat host) send none and keep the loopback fallback.
    let from_browser = headers.contains_key(axum::http::header::ORIGIN);
    let require_auth = from_browser
        || std::env::var("RELAY_OPS_MAIL_REQUIRE_AUTH")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
    if require_auth {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "authentication_required"})),
        )
            .into_response());
    }
    // Local loopback convenience fallback (still strictly scoped by permissions.json).
    let fallback = std::env::var("RELAY_OPS_MAIL_IRC_ACCOUNT")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clevertree".to_string());
    Ok(fallback)
}

async fn mail_list(State(app): State<App>, headers: axum::http::HeaderMap) -> Response {
    let irc_account = match resolve_mail_account(&headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let inbox_reg = relay_server::permissions::Permissions::load_default();
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    let target = crate::mail::MailTarget::resolve(&cfg, &fleet);
    match tokio::task::spawn_blocking(move || crate::mail::list_messages(&cfg, &fleet)).await {
        Ok(Ok(items)) => {
            let filtered: Vec<_> = items
                .into_iter()
                .filter(|m| inbox_reg.message_visible_to(&irc_account, &m.to, ""))
                .collect();
            Json(serde_json::json!({
                "host": target.host,
                "maildir": target.maildir,
                "mx": target.host,
                "irc_account": irc_account,
                "messages": filtered,
            }))
            .into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

async fn mail_message(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Query(q): Query<MailIdQ>,
) -> Response {
    let irc_account = match resolve_mail_account(&headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let inbox_reg = relay_server::permissions::Permissions::load_default();
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    let id = q.id;
    match tokio::task::spawn_blocking(move || crate::mail::get_message(&cfg, &fleet, &id)).await {
        Ok(Ok(msg)) => {
            if !inbox_reg.message_visible_to(&irc_account, &msg.to, "") {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"error": "inbox_access_denied"})),
                )
                    .into_response();
            }
            // Opening marks unread → cur/; refresh tray blue dot.
            let app2 = app.clone();
            tokio::spawn(async move {
                refresh_inbox_badge(&app2).await;
            });
            Json(msg).into_response()
        }
        Ok(Err(e)) => {
            let code = if e.to_string().contains("invalid mail id") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::BAD_GATEWAY
            };
            (code, Json(serde_json::json!({"error": format!("{e:#}")}))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

async fn mail_mark_read(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Json(body): Json<MailIdQ>,
) -> Response {
    let irc_account = match resolve_mail_account(&headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let inbox_reg = relay_server::permissions::Permissions::load_default();
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    let id = body.id;
    match tokio::task::spawn_blocking(move || crate::mail::mark_read(&cfg, &fleet, &id)).await {
        Ok(Ok(item)) => {
            if !inbox_reg.can_mutate(&irc_account, &item.to, "") {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"error": "inbox_access_denied"})),
                )
                    .into_response();
            }
            // Re-count so the tray blue dot clears when the last unread is opened.
            let app2 = app.clone();
            tokio::spawn(async move {
                refresh_inbox_badge(&app2).await;
            });
            Json(item).into_response()
        }
        Ok(Err(e)) => {
            let code = if e.to_string().contains("invalid mail id") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::BAD_GATEWAY
            };
            (code, Json(serde_json::json!({"error": format!("{e:#}")}))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

async fn mail_mark_read_all(State(app): State<App>, headers: axum::http::HeaderMap) -> Response {
    let irc_account = match resolve_mail_account(&headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let inbox_reg = relay_server::permissions::Permissions::load_default();
    if !inbox_reg.has_account(&irc_account) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "no_assigned_inboxes"})),
        )
            .into_response();
    }
    let (cfg, fleet) = {
        let g = app.inner.lock().await;
        (app.cfg.clone(), g.fleet.clone())
    };
    match tokio::task::spawn_blocking(move || crate::mail::mark_read_all(&cfg, &fleet)).await {
        Ok(Ok(out)) => {
            push_tray_inbox(&app, 0);
            Json(out).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{e:#}")})),
        )
            .into_response(),
    }
}

// --- ClevOS Shared Auth & SSO Endpoints ---

#[derive(Deserialize)]
struct AuthAccountBody {
    irc_account: String,
}

#[derive(Deserialize)]
struct WebAuthnRegisterFinishBody {
    challenge: String,
    credential_id: String,
    public_key_b64: String,
    alg: i64,
    client_data_json: String,
    #[serde(default)]
    transports: Vec<String>,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct WebAuthnLoginFinishBody {
    challenge: String,
    credential_id: String,
    client_data_json: String,
    authenticator_data: String,
    signature: String,
}

#[derive(Deserialize)]
struct TotpVerifyBody {
    /// From the first sign-in step. A code by itself never signs anyone in.
    #[serde(default)]
    step_token: String,
    code: String,
}

/// Current code, for changes that a session alone can't make.
#[derive(Deserialize, Default)]
struct FreshCheckBody {
    #[serde(default)]
    code: Option<String>,
}

fn code_error(error: &str) -> Response {
    let (status, hint) = match error {
        "too_many_codes" => (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many wrong codes. Wait 15 minutes, or use a passkey.",
        ),
        "first_step_required" => (
            StatusCode::UNAUTHORIZED,
            "Sign in with a passkey or IRC approval first, then enter the code.",
        ),
        "fresh_check_required" => (
            StatusCode::FORBIDDEN,
            "Enter your current authenticator code, or sign in again with a passkey.",
        ),
        _ => (StatusCode::UNAUTHORIZED, "That code was not accepted. Each code works once."),
    };
    (status, Json(serde_json::json!({"error": error, "hint": hint}))).into_response()
}

#[derive(Deserialize)]
struct IrcChallengePollBody {
    code: String,
}

#[derive(Deserialize)]
struct OAuthAuthorizeBody {
    code_challenge: String,
    redirect_uri: String,
}

#[derive(Deserialize)]
struct OAuthTokenBody {
    code: String,
    code_verifier: String,
}

fn respond_with_session(irc_account: &str, token: &str) -> Response {
    let cookie = relay_server::clevos_auth::build_session_cookie(token, 60 * 60 * 24 * 30);
    let mut resp = Json(serde_json::json!({
        "ok": true,
        "irc_account": irc_account,
        "access_token": token,
    }))
    .into_response();
    if let Ok(hv) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, hv);
    }
    resp
}

async fn auth_me(headers: axum::http::HeaderMap) -> Response {
    let perms = relay_server::permissions::Permissions::load_default();
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "authenticated": false,
                "grants": perms.grants_for(""),
            })),
        )
            .into_response();
    };
    let inboxes: Vec<_> = perms
        .rules_for_account(&sess.irc_account)
        .into_iter()
        .cloned()
        .collect();
    Json(serde_json::json!({
        "authenticated": true,
        "irc_account": sess.irc_account,
        "roles": sess.roles,
        "grants": perms.grants_for(&sess.irc_account),
        "inboxes": inboxes,
        "expires_at": sess.expires_at,
    }))
    .into_response()
}

async fn auth_token(headers: axum::http::HeaderMap) -> Response {
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthenticated"})),
        )
            .into_response();
    };
    let Ok(store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let access_token = store.sign_session_with(&sess.irc_account, 900, sess.passkey_at);
    Json(serde_json::json!({
        "ok": true,
        "irc_account": sess.irc_account,
        "access_token": access_token,
        "expires_in": 900,
    }))
    .into_response()
}

async fn auth_logout() -> Response {
    let cookie = relay_server::clevos_auth::build_session_cookie("", 0);
    let mut resp = Json(serde_json::json!({"ok": true})).into_response();
    if let Ok(hv) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, hv);
    }
    resp
}

fn auth_required() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"error": "unauthenticated", "hint": "Sign in first (IRC approval)"})),
    )
        .into_response()
}

/// Adding a passkey requires an existing session and a fresh check; the account comes from that session.
async fn auth_webauthn_register_start(
    headers: axum::http::HeaderMap,
    body: Option<Json<FreshCheckBody>>,
) -> Response {
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return auth_required();
    };
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let code = body.and_then(|Json(b)| b.code);
    if let Err(e) = store.check_fresh(&sess, code.as_deref()) {
        return code_error(e);
    }
    let ch = store.start_webauthn(&sess.irc_account, "register");
    Json(serde_json::json!({
        "challenge": ch.challenge_b64,
        "irc_account": ch.irc_account,
        "exclude_credentials": store.credential_ids(&sess.irc_account),
        "expires_at": ch.expires_at,
    }))
    .into_response()
}

async fn auth_webauthn_register_finish(
    headers: axum::http::HeaderMap,
    Json(body): Json<WebAuthnRegisterFinishBody>,
) -> Response {
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return auth_required();
    };
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match store.finish_webauthn_register(
        &sess.irc_account,
        &body.challenge,
        body.credential_id,
        &body.public_key_b64,
        body.alg,
        &body.client_data_json,
        body.transports,
        body.label,
    ) {
        Ok(acct) => Json(serde_json::json!({"ok": true, "irc_account": acct})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": e}))).into_response(),
    }
}

async fn auth_webauthn_login_start(Json(body): Json<AuthAccountBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let ids = store.credential_ids(&body.irc_account);
    if ids.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "no_passkeys", "hint": "Sign in with IRC approval, then add a passkey"})),
        )
            .into_response();
    }
    let ch = store.start_webauthn(&body.irc_account, "login");
    Json(serde_json::json!({
        "challenge": ch.challenge_b64,
        "irc_account": ch.irc_account,
        "allow_credentials": ids,
        "expires_at": ch.expires_at,
    }))
    .into_response()
}

async fn auth_webauthn_login_finish(Json(body): Json<WebAuthnLoginFinishBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match store.finish_webauthn_login(
        &body.challenge,
        &body.credential_id,
        &body.client_data_json,
        &body.authenticator_data,
        &body.signature,
    ) {
        Ok(acct) => {
            let now = relay_server::clevos_auth::now_secs();
            let tok = store.sign_session_with(&acct, 60 * 60 * 24 * 30, Some(now));
            respond_with_session(&acct, &tok)
        }
        Err(e) => (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": e}))).into_response(),
    }
}

/// (Re)enrolling TOTP requires an existing session; the account comes from that session.
/// Replacing one also needs a fresh passkey sign-in or the current code.
async fn auth_totp_enroll(
    headers: axum::http::HeaderMap,
    body: Option<Json<FreshCheckBody>>,
) -> Response {
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return auth_required();
    };
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let code = body.and_then(|Json(b)| b.code);
    if let Err(e) = store.check_fresh(&sess, code.as_deref()) {
        return code_error(e);
    }
    let acct = sess.irc_account.clone();
    let (secret_b32, recovery_codes) = store.enroll_totp(&acct);
    let otpauth_uri = format!(
        "otpauth://totp/ClevOS:{acct}?secret={secret_b32}&issuer=ClevOS&algorithm=SHA1&digits=6&period=30"
    );
    Json(serde_json::json!({
        "ok": true,
        "irc_account": acct,
        "secret_b32": secret_b32,
        "otpauth_uri": otpauth_uri,
        "recovery_codes": recovery_codes,
    }))
    .into_response()
}

async fn auth_totp_verify(Json(body): Json<TotpVerifyBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match store.finish_code_step(&body.step_token, &body.code) {
        Ok(acct) => {
            let tok = store.sign_session(&acct, 60 * 60 * 24 * 30);
            respond_with_session(&acct, &tok)
        }
        Err(e) => code_error(e),
    }
}

async fn auth_irc_challenge_start(Json(body): Json<AuthAccountBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let ch = store.start_irc_challenge(&body.irc_account);
    Json(serde_json::json!({
        "ok": true,
        "code": ch.code,
        "irc_account": ch.irc_account,
        "instruction": format!("DM relay-ops on IRC: !auth approve {}", ch.code),
        "expires_at": ch.expires_at,
    }))
    .into_response()
}

async fn auth_irc_challenge_poll(Json(body): Json<IrcChallengePollBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Some(acct) = store.consume_approved_irc_challenge(&body.code) {
        if store.has_totp(&acct) {
            let step_token = store.begin_code_step(&acct);
            return Json(serde_json::json!({
                "approved": true,
                "code_required": true,
                "step_token": step_token,
            }))
            .into_response();
        }
        let tok = store.sign_session(&acct, 60 * 60 * 24 * 30);
        respond_with_session(&acct, &tok)
    } else {
        (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"approved": false})),
        )
            .into_response()
    }
}

async fn auth_oauth_authorize(
    headers: axum::http::HeaderMap,
    Json(body): Json<OAuthAuthorizeBody>,
) -> Response {
    let Some(sess) = relay_server::clevos_auth::session_from_headers(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthenticated"})),
        )
            .into_response();
    };
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let code = store.issue_pkce_code(&sess.irc_account, body.code_challenge, body.redirect_uri);
    Json(serde_json::json!({
        "ok": true,
        "code": code,
    }))
    .into_response()
}

async fn auth_oauth_token(Json(body): Json<OAuthTokenBody>) -> Response {
    let Ok(mut store) = relay_server::clevos_auth::AuthStore::global().lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match store.exchange_pkce_code(&body.code, &body.code_verifier) {
        Ok(acct) => {
            let access_token = store.sign_session(&acct, 900);
            let refresh_token = store.sign_session(&acct, 60 * 60 * 24 * 30);
            Json(serde_json::json!({
                "ok": true,
                "irc_account": acct,
                "access_token": access_token,
                "refresh_token": refresh_token,
                "expires_in": 900,
            }))
            .into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": e}))).into_response(),
    }
}
