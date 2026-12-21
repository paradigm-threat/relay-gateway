//! `via: music_control` tools: drive a Clevertree Music player from MCP (`music_next`, `music_jump`,
//! `music_play`, ...) through the one control contract in `ct-music-core::control`.
//!
//! Authority: the caller needs the `owners` role in the repo's `access` block (`fleet.manage` implies it).
//! A paired account reaches its own players; `fleet.manage` and the legacy token reach every registered one.
//! The gateway signs `POST /control` with its own ed25519 key (`DeviceStore::sign_as_gateway`); a device
//! only obeys the gateway it was paired with, and only while paired. The call is acknowledged: the result
//! holds the device's reply, including the state the command left it in.
//!
//! The gateway must be able to reach the device's LAN address (see `crate::music_hosts`).

use crate::access::RepoRole;
use crate::clevos_auth::now_secs;
use crate::device_auth::{new_nonce, DeviceStore};
use crate::handlers::mcp_taste::{McpCaller, ToolFailure};
use crate::music_hosts::{self, Host};
use crate::permissions::{Permissions, GRANT_FLEET_MANAGE};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

type ToolResult = Result<Value, ToolFailure>;

fn fail(msg: impl Into<String>) -> ToolFailure {
    ToolFailure::Other(anyhow::anyhow!(msg.into()))
}

/// Ops served by this module (the `op` of a `via: music_control` tool, or its name).
pub const OPS: &[&str] = &[
    "music_hosts", "music_status", "music_next", "music_prev", "music_jump", "music_play", "music_pause", "music_resume", "music_seek",
    "music_availability", "music_fetch", "music_devices", "music_revoke_device",
];

/// Ops that change nothing on the device.
pub fn read_only(op: &str) -> bool {
    matches!(op, "music_hosts" | "music_status" | "music_availability" | "music_devices")
}

pub fn schema_for(op: &str) -> Value {
    let device = json!({ "type": "string", "description": "Player name, device id or key id from music_hosts. Optional when exactly one player is registered." });
    let with_device = |extra: Value, required: Vec<&str>| {
        let mut props = json!({ "device": device.clone() });
        if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                p.insert(k.clone(), v.clone());
            }
        }
        json!({ "type": "object", "required": required, "properties": props })
    };
    match op {
        "music_hosts" | "music_devices" => json!({ "type": "object", "properties": {} }),
        "music_revoke_device" => json!({ "type": "object", "required": ["key_id"], "properties": { "key_id": { "type": "string" } } }),
        "music_jump" => with_device(json!({ "idx": { "type": "integer", "minimum": 0, "description": "Queue index (0 based)" } }), vec!["idx"]),
        "music_seek" => with_device(json!({ "pos_ms": { "type": "integer", "minimum": 0 } }), vec!["pos_ms"]),
        "music_play" => with_device(
            json!({
                "playlist_id": { "type": "string", "description": "Catalog playlist id (lobby, radio-somafm) or one of the player's saved playlists" },
                "src": { "type": "string", "description": "M3U or media URL. Give exactly one of src or playlist_id." },
                "idx": { "type": "integer", "minimum": 0 },
                "shuffle": { "type": "boolean" }
            }),
            vec![],
        ),
        _ => with_device(json!({}), vec![]),
    }
}

/// The control command a tool maps to.
fn command_for(op: &str, args: &Value) -> Result<Value, ToolFailure> {
    let cmd = op.strip_prefix("music_").unwrap_or(op);
    let mut c = json!({ "cmd": cmd });
    for k in ["idx", "pos_ms", "src", "playlist_id", "shuffle"] {
        if let Some(v) = args.get(k) {
            if !v.is_null() {
                c[k] = v.clone();
            }
        }
    }
    validate(cmd, &c).map_err(fail)?;
    Ok(c)
}

/// The device is the authority (`ct-music-core::control::parse`); this is the same check, so an obviously bad
/// call fails here instead of costing a LAN round trip.
fn validate(cmd: &str, c: &Value) -> Result<(), String> {
    let has = |k: &str| c.get(k).map_or(false, |v| v.as_str().map_or(!v.is_null(), |s| !s.trim().is_empty()));
    match cmd {
        "jump" if c.get("idx").and_then(Value::as_u64).is_none() => Err("jump needs idx (a non-negative integer)".into()),
        "seek" if !c.get("pos_ms").and_then(Value::as_i64).map_or(false, |p| p >= 0) => Err("seek needs pos_ms >= 0".into()),
        "play" if has("src") == has("playlist_id") => Err("play needs exactly one of src or playlist_id".into()),
        "play" if c.get("playlist_id").and_then(Value::as_str).map_or(false, |p| {
            p.is_empty() || p.len() > 80 || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b' ')
        }) => Err("playlist_id must be a plain playlist name".into()),
        "status" | "next" | "prev" | "pause" | "resume" | "availability" | "fetch" | "jump" | "seek" | "play" => Ok(()),
        other => Err(format!("unknown command {other:?}")),
    }
}

fn admin(caller: &McpCaller) -> bool {
    match &caller.account {
        Some(a) => Permissions::load_default().has_grant(&a.to_ascii_lowercase(), GRANT_FLEET_MANAGE),
        None => true, // the legacy write token is an admin credential
    }
}

fn pick_host(caller: &McpCaller, args: &Value) -> Result<Host, ToolFailure> {
    let scope = if admin(caller) { None } else { caller.account.as_deref() };
    let hosts = music_hosts::list(scope, now_secs());
    let want = args.get("device").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let names = || hosts.iter().map(|h| h.name.as_str()).collect::<Vec<_>>().join(", ");
    match want {
        Some(w) => {
            let lw = w.to_ascii_lowercase();
            let m: Vec<&Host> = hosts.iter().filter(|h| h.name.to_ascii_lowercase() == lw || h.device_id == w || h.key_id == w).collect();
            match m.as_slice() {
                [h] => Ok((*h).clone()),
                [] => Err(fail(format!("no player named {w:?} is registered (known: {})", names()))),
                _ => Err(fail(format!("{w:?} matches several players; use the key_id from music_hosts"))),
            }
        }
        None => match hosts.as_slice() {
            [h] => Ok(h.clone()),
            [] => Err(fail("no player is registered: pair a player and keep it on the LAN with the app open (music_hosts lists them)")),
            _ => Err(fail(format!("several players are registered ({}); pass device", names()))),
        },
    }
}

/// One `POST` over plain HTTP/1.1 with short timeouts. A raw socket on purpose: the tool runs on an async
/// worker, where a blocking HTTP client would panic.
fn http_post(addr: SocketAddr, path: &str, auth: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| format!("cannot reach {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(6))).ok();
    s.set_write_timeout(Some(Duration::from_secs(3))).ok();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut msg = head.into_bytes();
    msg.extend_from_slice(body);
    s.write_all(&msg).map_err(|e| format!("send to {addr} failed: {e}"))?;
    let mut buf = Vec::new();
    s.take(2 * 1024 * 1024).read_to_end(&mut buf).map_err(|e| format!("no reply from {addr}: {e}"))?;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or("malformed reply")?;
    let status = std::str::from_utf8(&buf[..split]).ok().and_then(|h| h.lines().next()).and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or("malformed status line")?;
    Ok((status, buf[split + 4..].to_vec()))
}

/// Send one signed command to `host` and return its acknowledgement.
fn send(host: &Host, cmd: &Value) -> ToolResult {
    let body = serde_json::to_vec(cmd).map_err(|e| fail(e.to_string()))?;
    let auth = DeviceStore::global()
        .lock()
        .ok()
        .and_then(|s| s.sign_as_gateway("POST", "/control", &body, now_secs() as i64, &new_nonce()))
        .ok_or_else(|| fail("the gateway has no signing key"))?;
    let addr = SocketAddr::from((host.addr, host.port));
    let (status, reply) = http_post(addr, "/control", &auth, &body).map_err(fail)?;
    let v: Value = serde_json::from_slice(&reply).unwrap_or(Value::Null);
    match status {
        200 => Ok(json!({ "player": host.name, "key_id": host.key_id, "ack": v })),
        403 => Err(fail(format!("{} is not paired (control is off until the player is paired with this gateway)", host.name))),
        401 => Err(fail(format!("{} refused the gateway's signature: pair it again with this gateway", host.name))),
        code => Err(fail(format!("{} answered {code}: {}", host.name, v.get("error").and_then(Value::as_str).unwrap_or("error")))),
    }
}

pub fn call(repo: &str, op: &str, args: &Value, caller: &McpCaller) -> ToolResult {
    if !OPS.contains(&op) {
        return Err(fail(format!("unknown music tool: {op}")));
    }
    caller.require_role(repo, RepoRole::Owner)?;
    let now = now_secs();
    match op {
        "music_hosts" => {
            let scope = if admin(caller) { None } else { caller.account.as_deref() };
            let hosts: Vec<Value> = music_hosts::list(scope, now)
                .iter()
                .map(|h| json!({ "name": h.name, "device_id": h.device_id, "key_id": h.key_id, "account": h.account, "addr": h.addr.to_string(), "seen_secs_ago": now.saturating_sub(h.seen) }))
                .collect();
            Ok(json!({ "hosts": hosts }))
        }
        "music_devices" => {
            let account = if admin(caller) { None } else { caller.account.as_deref() };
            let list = DeviceStore::global().lock().map(|s| s.list(account)).unwrap_or_default();
            let devices: Vec<Value> = list
                .iter()
                .map(|d| json!({ "key_id": d.key_id, "name": d.name, "account": d.account, "created_at": d.created_at, "last_used": d.last_used }))
                .collect();
            Ok(json!({ "devices": devices }))
        }
        "music_revoke_device" => {
            let key_id = args.get("key_id").and_then(Value::as_str).unwrap_or("").trim();
            let by = caller.account.clone().unwrap_or_default();
            let ok = DeviceStore::global().lock().map(|mut s| s.revoke(key_id, &by, admin(caller))).unwrap_or(false);
            if ok {
                Ok(json!({ "revoked": key_id }))
            } else {
                Err(fail("no such device of yours"))
            }
        }
        _ => {
            let cmd = command_for(op, args)?;
            let host = pick_host(caller, args)?;
            send(&host, &cmd)
        }
    }
}

/// One short IRC line per player for a tool result: what is playing, where, and when it started.
pub fn irc_lines(op: &str, out: &Value) -> Vec<String> {
    if op == "music_hosts" {
        let hosts = out["hosts"].as_array().cloned().unwrap_or_default();
        if hosts.is_empty() {
            return vec!["MUSIC no player is registered".into()];
        }
        return hosts.iter().map(|h| format!("MUSIC player {} at {} (seen {}s ago)", h["name"].as_str().unwrap_or("?"), h["addr"].as_str().unwrap_or("?"), h["seen_secs_ago"])).collect();
    }
    let player = out["player"].as_str().unwrap_or("player");
    let ack = &out["ack"];
    if ack["ok"] != true {
        return vec![format!("MUSIC {player}: {}", ack["error"].as_str().unwrap_or("failed"))];
    }
    let st = &ack["state"];
    let clock = |ms: i64| {
        let s = ms.div_euclid(1000).rem_euclid(86_400);
        format!("{:02}:{:02}:{:02} UTC", s / 3600, s % 3600 / 60, s % 60)
    };
    let mut line = format!("MUSIC {player}: {} {}", st["state"].as_str().unwrap_or("?"), st["title"].as_str().unwrap_or(""));
    if let (Some(i), Some(n)) = (st["idx"].as_u64(), st["queue_len"].as_u64()) {
        line += &format!(" [{}/{n}]", i + 1);
    }
    if let Some(at) = st["started_at"].as_i64().filter(|a| *a > 0) {
        line += &format!(" started {}", clock(at));
    }
    let mut lines = vec![line];
    if let Some(l) = ack["result"]["line"].as_str() {
        lines.push(format!("MUSIC {player}: {l}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn tools_map_onto_the_core_contract() {
        assert_eq!(command_for("music_next", &json!({})).unwrap(), json!({ "cmd": "next" }));
        assert_eq!(command_for("music_jump", &json!({ "idx": 3 })).unwrap(), json!({ "cmd": "jump", "idx": 3 }));
        assert!(command_for("music_jump", &json!({})).is_err());
        assert!(command_for("music_play", &json!({})).is_err());
        assert!(command_for("music_play", &json!({ "src": "a", "playlist_id": "b" })).is_err());
        assert_eq!(command_for("music_play", &json!({ "playlist_id": "lobby", "shuffle": true })).unwrap()["playlist_id"], "lobby");
        assert!(command_for("music_seek", &json!({ "pos_ms": -1 })).is_err());
        for op in OPS {
            assert!(schema_for(op).is_object());
        }
    }

    #[test]
    fn irc_lines_say_what_plays_and_when_it_started() {
        let out = json!({ "player": "Pixel", "ack": { "ok": true, "state": { "state": "playing", "title": "A - B", "idx": 2, "queue_len": 9, "started_at": 3_723_000 } } });
        assert_eq!(irc_lines("music_next", &out), vec!["MUSIC Pixel: playing A - B [3/9] started 01:02:03 UTC".to_string()]);
        let bad = json!({ "player": "Pixel", "ack": { "ok": false, "error": "the queue is empty" } });
        assert_eq!(irc_lines("music_next", &bad), vec!["MUSIC Pixel: the queue is empty".to_string()]);
    }

    #[test]
    fn control_needs_an_owner() {
        let denied = call("clevos-music", "music_next", &json!({}), &McpCaller::anonymous());
        assert!(matches!(denied, Err(ToolFailure::Other(_))));
        let mut stranger = McpCaller::anonymous();
        stranger.account = Some("nobody-at-all".into());
        let denied = call("clevos-music", "music_hosts", &json!({}), &stranger);
        assert!(format!("{denied:?}").contains("needs Owner"), "{denied:?}");
    }

    #[test]
    fn the_signed_post_reaches_a_device_and_its_ack_comes_back() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = vec![0u8; 4096];
            let n = s.read(&mut got).unwrap();
            let text = String::from_utf8_lossy(&got[..n]).to_string();
            let body = r#"{"ok":true,"cmd":"next","state":{"state":"playing"}}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            text
        });
        let (code, reply) = http_post(addr, "/control", "Relay-Sig keyId=\"x\"", br#"{"cmd":"next"}"#).unwrap();
        let seen = t.join().unwrap();
        assert_eq!(code, 200);
        assert!(seen.starts_with("POST /control HTTP/1.1") && seen.contains("Authorization: Relay-Sig") && seen.ends_with(r#"{"cmd":"next"}"#));
        assert_eq!(serde_json::from_slice::<Value>(&reply).unwrap()["ok"], true);
    }
}
