//! Service status for Fleet: Ergo IRC, relay-ops `#relay` client, chat API, MCP,
//! relay-gateway per node, inbound MX :25. Published in `/api/snapshot` as `services[]`
//! (public read) and summarized for the tray as offline / ok / error.

use crate::probe::NodeProbe;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub name: String,
    pub kind: String,
    pub target: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const TIMEOUT: Duration = Duration::from_secs(5);

fn chat_api_base() -> String {
    std::env::var("RELAY_OPS_CHAT_API")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.clevertree.chat".into())
}

async fn tcp_probe(name: &str, kind: &str, host: &str, port: u16) -> ServiceStatus {
    let target = format!("{host}:{port}");
    let t0 = Instant::now();
    let res = tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(&target)).await;
    let (ok, error) = match res {
        Ok(Ok(_)) => (true, None),
        Ok(Err(e)) => (false, Some(e.to_string())),
        Err(_) => (false, Some("timeout".into())),
    };
    ServiceStatus {
        name: name.into(),
        kind: kind.into(),
        target,
        ok,
        latency_ms: ok.then(|| t0.elapsed().as_millis() as u64),
        error,
    }
}

async fn http_probe(
    name: &str,
    kind: &str,
    req: reqwest::RequestBuilder,
    target: String,
) -> ServiceStatus {
    let t0 = Instant::now();
    let (ok, error) = match req.send().await {
        Ok(r) if r.status().is_success() => (true, None),
        Ok(r) => (false, Some(format!("HTTP {}", r.status().as_u16()))),
        Err(e) => (false, Some(e.to_string().chars().take(160).collect())),
    };
    ServiceStatus {
        name: name.into(),
        kind: kind.into(),
        target,
        ok,
        latency_ms: ok.then(|| t0.elapsed().as_millis() as u64),
        error,
    }
}

/// Probe external services in parallel; per-node relay-gateway rows come from the fleet probe.
pub async fn collect(
    irc: (String, u16),
    mesh: &crate::mesh_log::MeshLogSnapshot,
    mail_host: &str,
    nodes: &[NodeProbe],
) -> Vec<ServiceStatus> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let api = chat_api_base();
    // Same readiness path as infra/deploy-chat-host.sh (the host has no /health route).
    let health_url = format!("{api}/chat");
    let mcp_url = format!("{api}/mcp");
    let (ergo, chat, mcp, mx) = tokio::join!(
        tcp_probe("Ergo IRC", "irc", &irc.0, irc.1),
        http_probe("Chat API", "http", client.get(&health_url), health_url.clone()),
        http_probe(
            "MCP",
            "mcp",
            client
                .post(&mcp_url)
                .json(&serde_json::json!({"tool": "list_fleet_tasks", "arguments": {}})),
            mcp_url.clone(),
        ),
        tcp_probe("Inbound mail (MX)", "smtp", mail_host, 25),
    );
    let mut out = vec![ergo];
    out.push(ServiceStatus {
        name: format!("relay-ops {}", mesh.channel),
        kind: "irc-client".into(),
        target: if mesh.account.is_empty() {
            mesh.channel.clone()
        } else {
            format!("{} as {}", mesh.channel, mesh.account)
        },
        ok: mesh.enabled && mesh.connected,
        latency_ms: None,
        error: if mesh.connected {
            None
        } else {
            Some(
                mesh.last_error
                    .clone()
                    .unwrap_or_else(|| if mesh.enabled { "disconnected".into() } else { "disabled".into() }),
            )
        },
    });
    out.push(chat);
    out.push(mcp);
    for n in nodes {
        out.push(ServiceStatus {
            name: "relay-gateway".into(),
            kind: "relay-gateway".into(),
            target: n.fqdn.clone(),
            ok: n.healthy,
            latency_ms: None,
            error: if n.healthy {
                None
            } else if !n.tcp443 {
                Some("HTTPS :443 unreachable".into())
            } else {
                Some("unhealthy".into())
            },
        });
    }
    out.push(mx_or_unknown(mx).await);
    out
}

/// Many ISPs block outbound :25, which would show a healthy MX as down. When the MX probe
/// fails, try a public MX canary; if that also fails, report "not checkable" instead of an error.
async fn mx_or_unknown(mx: ServiceStatus) -> ServiceStatus {
    if mx.ok {
        return mx;
    }
    let canary = std::env::var("RELAY_OPS_PORT25_CANARY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "gmail-smtp-in.l.google.com:25".into());
    let reachable = matches!(
        tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(canary.trim())).await,
        Ok(Ok(_))
    );
    if reachable {
        return mx;
    }
    ServiceStatus {
        ok: true,
        error: Some("not checkable from here (outbound :25 blocked)".into()),
        ..mx
    }
}

/// `offline` is reserved for the client (relay-ops unreachable); here: `ok` or `error`.
pub fn overall(services: &[ServiceStatus]) -> &'static str {
    if services.iter().all(|s| s.ok) {
        "ok"
    } else {
        "error"
    }
}
