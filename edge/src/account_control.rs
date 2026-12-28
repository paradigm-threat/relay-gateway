//! TLS-only transport for account-authorized LANcast commands. The issuer redeems
//! a single-use capability for the exact station, queue generation and playhead action.

use crate::lancast::Station;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const ISSUER: &str = "https://api.clevertree.chat/mcp";
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub owner: String,
    bind: SocketAddr,
    certificate: PathBuf,
    key: PathBuf,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Action {
    Next,
    Previous,
    Seek { position_ms: i64 },
}

#[derive(Deserialize, Serialize)]
struct Request {
    station: String,
    generation: i64,
    index: usize,
    ticket: String,
    #[serde(flatten)]
    action: Action,
}

pub(crate) fn start(config: &Config, station: Arc<Station>) -> io::Result<()> {
    if config.owner.is_empty() || config.bind.ip() == Ipv4Addr::UNSPECIFIED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "set a station owner and explicit TLS bind address",
        ));
    }
    let chain = rustls_pemfile::certs(&mut BufReader::new(File::open(&config.certificate)?))
        .collect::<io::Result<Vec<_>>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(&config.key)?))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing station TLS key"))?;
    let tls =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(io::Error::other)?;
    let tls = Arc::new(tls);
    let listener = TcpListener::bind(config.bind)?;
    let issuer = ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .redirects(0)
        .try_proxy_from_env(false)
        .build();
    let connections = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new()
        .name("lancast-account-control".into())
        .spawn(move || {
            for socket in listener.incoming().flatten() {
                if connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                    connections.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                let (tls, issuer, station, active) = (
                    tls.clone(),
                    issuer.clone(),
                    station.clone(),
                    connections.clone(),
                );
                if std::thread::Builder::new()
                    .name("lancast-account-request".into())
                    .spawn(move || {
                        let _ = handle(socket, tls, &issuer, &station);
                        active.fetch_sub(1, Ordering::Relaxed);
                    })
                    .is_err()
                {
                    connections.fetch_sub(1, Ordering::Relaxed);
                }
            }
        })?;
    Ok(())
}

fn handle(
    socket: TcpStream,
    tls: Arc<ServerConfig>,
    issuer: &ureq::Agent,
    station: &Station,
) -> io::Result<()> {
    let peer = socket.peer_addr()?.ip();
    if !ct_music_core::sync::is_lan_addr(peer) {
        return Ok(());
    }
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let connection = ServerConnection::new(tls).map_err(io::Error::other)?;
    let mut stream = BufReader::new(StreamOwned::new(connection, socket));
    let mut body = Vec::new();
    (&mut stream).take(2048).read_until(b'\n', &mut body)?;
    let status = match serde_json::from_slice::<Request>(&body) {
        Ok(request) if body.ends_with(b"\n") && request.station == station.station_id() => {
            match redeem(issuer, &request) {
                Ok(Some(account)) => station.account_control(
                    peer,
                    &account,
                    request.station,
                    request.generation,
                    request.index,
                    request.action,
                ),
                Ok(None) => 403,
                Err(_) => 503,
            }
        }
        _ => 400,
    };
    writeln!(stream.get_mut(), "{}", json!({"status":status}))?;
    stream.get_mut().flush()
}

fn redeem(issuer: &ureq::Agent, command: &Request) -> io::Result<Option<String>> {
    let response = issuer
        .post(ISSUER)
        .send_json(json!({
            "tool":"redeem_playback_command",
            "arguments":command
        }))
        .map_err(io::Error::other)?;
    let result: Value = serde_json::from_reader(response.into_reader().take(8192))?;
    if result["ok"] != true || result["active"] != true {
        return Ok(None);
    }
    let scope = serde_json::to_value(command)?;
    if scope.as_object().is_none_or(|scope| {
        scope
            .iter()
            .any(|(key, value)| key != "ticket" && &result[key] != value)
    }) {
        return Ok(None);
    }
    Ok(result["account"].as_str().map(str::to_owned))
}
