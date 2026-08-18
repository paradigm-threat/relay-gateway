use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{helpers, AppState};

static VOTE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Debug, Deserialize)]
pub struct VoteRequest {
    pub profile_id: String,
    #[serde(default = "default_delta")]
    pub delta: i64,
    #[serde(default)]
    pub file_path: String,
}

#[derive(Debug, Serialize)]
pub struct VoteResponse {
    pub profile_id: String,
    pub votes: i64,
    pub path: String,
    pub commit: String,
    pub branch: String,
}

fn default_delta() -> i64 {
    1
}

pub async fn execute_vote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<VoteRequest>,
) -> impl IntoResponse {
    let repo_name = match helpers::repo_from_host_or_default(
        &state,
        state.node_fqdn.as_deref(),
        &headers,
    ) {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Repository not resolved from Host" })),
            )
                .into_response();
        }
    };

    let branch = helpers::branch_for_request(&headers, &state, Some(repo_name.as_str()));
    let file_path = if req.file_path.trim().is_empty() {
        "profiles.json".to_string()
    } else {
        req.file_path.trim().to_string()
    };

    let lock = VOTE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;

    let repo_path = match crate::git::open_repo_for_state(&state, &repo_name) {
        Some(repo) => repo.path().to_path_buf(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("Repository '{}' not found", repo_name) })),
            )
                .into_response();
        }
    };

    let payload_bytes = match crate::git::repo::read_file_from_repo(&repo_path, &branch, &file_path) {
        Ok(data) => data,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": format!("File '{}' not found on branch '{}'.", file_path, branch)
                })),
            )
                .into_response();
        }
    };

    let mut payload: Value = match serde_json::from_slice(&payload_bytes) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "profiles payload is not valid JSON" })),
            )
                .into_response();
        }
    };

    let signature = format!(
        "anon-{}-{}",
        req.profile_id,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );

    match apply_vote_to_payload(&mut payload, &req.profile_id, req.delta, &signature) {
        Ok(()) => {}
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": msg })),
            )
                .into_response();
        }
    }

    let updated = match serde_json::to_vec_pretty(&payload) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to serialize updated payload" })),
            )
                .into_response();
        }
    };

    match crate::handlers::write::write_file_to_repo(&state, &repo_name, &branch, &file_path, &updated)
    {
        Ok((commit, branch_name)) => {
            let profile = payload["profiles"]
                .as_array()
                .and_then(|items| {
                    items.iter().find(|p| p.get("id").and_then(Value::as_str) == Some(req.profile_id.as_str()))
                })
                .cloned()
                .unwrap_or_else(|| Value::Null);

            let votes = profile.get("votes").and_then(Value::as_i64).unwrap_or(req.delta);
            (
                StatusCode::OK,
                Json(VoteResponse {
                    profile_id: req.profile_id,
                    votes,
                    path: file_path,
                    commit,
                    branch: branch_name,
                }),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn apply_vote_to_payload(
    payload: &mut Value,
    profile_id: &str,
    delta: i64,
    signature: &str,
) -> Result<(), String> {
    let root = payload
        .as_object_mut()
        .ok_or_else(|| "profiles payload must be a top-level JSON object".to_string())?;
    let profiles = root
        .get_mut("profiles")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "profiles payload missing profiles array".to_string())?;

    let idx = profiles
        .iter()
        .position(|profile| profile.get("id").and_then(Value::as_str) == Some(profile_id))
        .ok_or_else(|| format!("profile '{profile_id}' not found"))?;

    let profile = profiles[idx]
        .as_object_mut()
        .ok_or_else(|| format!("profile '{profile_id}' is not an object"))?;

    let current_votes = profile
        .get("votes")
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("profile '{profile_id}' votes field must be numeric"))?;

    profile.insert("votes".to_string(), Value::from(current_votes + delta));

    let history = profile
        .entry("vote_history".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let history_array = history
        .as_array_mut()
        .ok_or_else(|| format!("profile '{profile_id}' vote_history is not an array"))?;
    history_array.push(json!({
        "event": "vote",
        "profile_id": profile_id,
        "delta": delta,
        "signature": signature,
        "ts": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    }));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_vote_to_payload_updates_votes_and_history() {
        let mut payload = json!({
            "profiles": [
                {
                    "id": "alpha",
                    "votes": 3,
                    "vote_history": []
                }
            ]
        });

        apply_vote_to_payload(&mut payload, "alpha", 2, "anon-123").unwrap();

        let profile = &payload["profiles"][0];
        assert_eq!(profile["votes"], 5);
        assert_eq!(profile["vote_history"].as_array().unwrap().len(), 1);
        assert_eq!(profile["vote_history"][0]["signature"], "anon-123");
    }
}
