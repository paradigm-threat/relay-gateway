//! Device pairing and device management over HTTP (see `crate::device_auth`).
//!
//! - `POST /api/pair/start`    `{public_key, name}` -> `{code, expires_in}`; show the code on the device.
//! - `POST /api/pair/status`   `{code, public_key}` -> pending | approved (+ account, gateway key) | expired.
//! - `POST /api/pair/approve`  `{code}` with a signed-in web session (the IRC route is `pair <code>` to relay-ops).
//! - `GET  /api/devices`       the caller's devices (web session or a paired device's `Relay-Sig`).
//! - `POST /api/devices/revoke` `{key_id}`; `fleet.manage` may revoke any.
//!
//! Only public keys are stored. The code is single use and lives five minutes.

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::clevos_auth::{now_secs, session_from_headers};
use crate::device_auth::{DeviceStore, PairApproval, PairState};
use crate::permissions::{Permissions, GRANT_FLEET_MANAGE};
use crate::types::AppState;

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn ops_host(state: &AppState, headers: &HeaderMap) -> bool {
    crate::helpers::host_is_node_ops_api(state.node_fqdn.as_deref(), headers)
}

fn parse(raw: &Bytes) -> Value {
    serde_json::from_slice(raw).unwrap_or(Value::Null)
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim()
}

/// The authenticated account of a request: a web session, else a verified `Relay-Sig`.
fn account_of(headers: &HeaderMap, method: &str, path: &str, body: &[u8]) -> Option<String> {
    if let Some(s) = session_from_headers(headers) {
        return Some(s.irc_account);
    }
    let auth = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    DeviceStore::global().lock().ok()?.authenticate(auth, method, path, body, now_secs() as i64).ok().map(|i| i.account)
}

pub async fn post_pair_start(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let v = parse(&raw);
    let started = DeviceStore::global().lock().map(|mut s| s.start_pair(text(&v, "public_key"), text(&v, "name"))).unwrap_or(Err("device store busy"));
    match started {
        Ok((code, ttl)) => reply(
            StatusCode::OK,
            json!({
                "code": code,
                "expires_in": ttl,
                "approve": format!("DM `pair {code}` to the relay-ops bot on IRC from your account, or approve it in the signed-in web"),
            }),
        ),
        Err(e) => reply(StatusCode::BAD_REQUEST, json!({ "error": e })),
    }
}

pub async fn post_pair_status(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let v = parse(&raw);
    let Ok(mut store) = DeviceStore::global().lock() else {
        return reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "device store busy" }));
    };
    match store.poll_pair(text(&v, "code"), text(&v, "public_key")) {
        PairState::Pending => reply(StatusCode::OK, json!({ "state": "pending" })),
        PairState::Expired => reply(StatusCode::OK, json!({ "state": "expired" })),
        PairState::Approved { key_id, account } => {
            let (gk, gid) = store.gateway_public().unwrap_or_default();
            reply(StatusCode::OK, json!({ "state": "approved", "key_id": key_id, "account": account, "gateway_public_key": gk, "gateway_key_id": gid }))
        }
    }
}

pub async fn post_pair_approve(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(session) = session_from_headers(&headers) else {
        return reply(StatusCode::UNAUTHORIZED, json!({ "error": "sign in to approve a device" }));
    };
    let v = parse(&raw);
    let outcome = DeviceStore::global().lock().map(|mut s| s.approve_pair(text(&v, "code"), &session.irc_account)).unwrap_or(PairApproval::Unknown);
    match outcome {
        PairApproval::Approved { key_id, name } => reply(StatusCode::OK, json!({ "approved": true, "key_id": key_id, "name": name, "account": session.irc_account })),
        PairApproval::Expired => reply(StatusCode::GONE, json!({ "error": "code expired; start pairing again on the device" })),
        PairApproval::TooMany => reply(StatusCode::CONFLICT, json!({ "error": "too many devices; revoke one first" })),
        PairApproval::Unknown => reply(StatusCode::NOT_FOUND, json!({ "error": "unknown or already used code" })),
    }
}

pub async fn get_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(account) = account_of(&headers, "GET", "/api/devices", b"") else {
        return reply(StatusCode::UNAUTHORIZED, json!({ "error": "sign in or sign the request with a paired device" }));
    };
    let devices = DeviceStore::global().lock().map(|s| s.list(Some(&account))).unwrap_or_default();
    let list: Vec<Value> = devices
        .iter()
        .map(|d| json!({ "key_id": d.key_id, "name": d.name, "created_at": d.created_at, "last_used": d.last_used }))
        .collect();
    reply(StatusCode::OK, json!({ "account": account, "devices": list }))
}

pub async fn post_devices_revoke(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(account) = account_of(&headers, "POST", "/api/devices/revoke", &raw) else {
        return reply(StatusCode::UNAUTHORIZED, json!({ "error": "sign in or sign the request with a paired device" }));
    };
    let admin = Permissions::load_default().has_grant(&account.to_ascii_lowercase(), GRANT_FLEET_MANAGE);
    let v = parse(&raw);
    let ok = DeviceStore::global().lock().map(|mut s| s.revoke(text(&v, "key_id"), &account, admin)).unwrap_or(false);
    if ok {
        reply(StatusCode::OK, json!({ "revoked": text(&v, "key_id") }))
    } else {
        reply(StatusCode::NOT_FOUND, json!({ "error": "no such device of yours" }))
    }
}

/// `POST /api/music/hosts` `{name, device_id, addr, port}`, signed by a paired device. A player calls this about
/// once a minute so the gateway can reach its `/control` (see `crate::music_hosts`).
pub async fn post_music_hosts(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if !ops_host(&state, &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let auth = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    let now = now_secs();
    let id = match DeviceStore::global().lock().map(|mut s| s.authenticate(auth, "POST", "/api/music/hosts", &raw, now as i64)) {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => return reply(StatusCode::UNAUTHORIZED, json!({ "error": e.to_string() })),
        Err(_) => return reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "device store busy" })),
    };
    let v = parse(&raw);
    let port = v.get("port").and_then(Value::as_u64).unwrap_or(0);
    match crate::music_hosts::register(&id.key_id, &id.account, text(&v, "name"), text(&v, "device_id"), text(&v, "addr"), port, now) {
        Ok(()) => reply(StatusCode::OK, json!({ "registered": true, "ttl_secs": crate::music_hosts::TTL_SECS })),
        Err(e) => reply(StatusCode::BAD_REQUEST, json!({ "error": e })),
    }
}
