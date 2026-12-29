use crate::{helpers::host_is_node_ops_api, AppState, HEADER_BRANCH};
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::{collections::HashMap, sync::OnceLock, time::Duration};

const MAX_REQUEST: usize = 16 * 1024;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();

fn upstream_url(base: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(base).ok()?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && local)
    {
        return None;
    }
    url.join("/mcp/ff-story").ok()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

async fn forward(method: Method, raw: Bytes) -> Response {
    let Some(mut target) = std::env::var("FF_STORY_MCP_UPSTREAM")
        .ok()
        .as_deref()
        .and_then(upstream_url)
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Forgotten Future MCP is unavailable",
        );
    };
    let Ok(client) = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(16))
            .build()
    }) else {
        return error(StatusCode::BAD_GATEWAY, "Forgotten Future MCP unavailable");
    };
    let request = if method == Method::GET {
        target.set_query(Some("health=1"));
        client.get(target)
    } else {
        client
            .post(target)
            .header(header::CONTENT_TYPE, "application/json")
            .body(raw)
    };
    let Ok(mut response) = request.send().await else {
        return error(StatusCode::BAD_GATEWAY, "Forgotten Future MCP unavailable");
    };
    let status = response.status();
    if status == StatusCode::ACCEPTED {
        return status.into_response();
    }
    if !status.is_success()
        && !status.is_client_error()
        && status != StatusCode::SERVICE_UNAVAILABLE
    {
        return error(StatusCode::BAD_GATEWAY, "Forgotten Future MCP unavailable");
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_RESPONSE => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return error(StatusCode::BAD_GATEWAY, "Invalid Forgotten Future response"),
        }
    }
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

fn check_request(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if !host_is_node_ops_api(state.node_fqdn.as_deref(), headers) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        if origin != "https://www.forgottenfuturebook.com"
            && origin != "https://forgottenfuturebook.com"
        {
            return Err(error(
                StatusCode::FORBIDDEN,
                "Origin is not allowed for Forgotten Future MCP",
            ));
        }
    }
    if let Some(branch) = headers.get(HEADER_BRANCH) {
        if branch != "main" {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "Only the published snapshot is available",
            ));
        }
    }
    Ok(())
}

pub async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = check_request(&state, &headers) {
        return response;
    }
    if query.get("health").map(String::as_str) != Some("1") {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    forward(Method::GET, Bytes::new()).await
}

pub async fn post(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    if let Err(response) = check_request(&state, &headers) {
        return response;
    }
    if raw.is_empty() || raw.len() > MAX_REQUEST {
        return error(
            StatusCode::BAD_REQUEST,
            "Expected a JSON request of up to 16 KiB",
        );
    }
    forward(Method::POST, raw).await
}

pub async fn delete(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match check_request(&state, &headers) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_is_fixed_and_tls_is_required_off_loopback() {
        assert_eq!(
            upstream_url("https://api.clevertree.chat")
                .unwrap()
                .as_str(),
            "https://api.clevertree.chat/mcp/ff-story"
        );
        assert!(upstream_url("http://127.0.0.1:8790").is_some());
        for value in [
            "http://api.clevertree.chat",
            "https://host/other",
            "https://host/?ref=staging",
            "https://host/#section",
            "https://user@host",
        ] {
            assert!(upstream_url(value).is_none(), "{value}");
        }
    }
}
