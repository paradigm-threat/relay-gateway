//! Streamable HTTP MCP for manage-my-OS (`/api/mcp/clevos-os`).
//!
//! Same tools for onboard SI agent and user/console clients.
//! See `relay-os/docs/SI_OS_MCP.md`.

use crate::inference_cache::{self, store};
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::types::{AppState, ServeContext};

const SERVER_NAME: &str = "clevos-os";
const SERVER_VERSION: &str = "0.4.0";

/// Mild session flag for receiver mode (in-process stub).
static RECEIVER_MODE: Mutex<bool> = Mutex::new(false);

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        Json(body),
    )
        .into_response()
}

fn json_tool_result(data: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into())
        }],
        "isError": false
    })
}

fn json_tool_error(message: impl AsRef<str>) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": message.as_ref()
        }],
        "isError": true
    })
}

fn tool_def(
    name: &str,
    description: &str,
    schema: Value,
    read_only: bool,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": read_only }
    })
}

fn tools_list() -> Value {
    let empty = json!({ "type": "object", "properties": {} });
    let ask = json!({
        "type": "object",
        "required": ["ask"],
        "properties": { "ask": { "type": "string", "description": "User ask to classify into an OS routine template" } }
    });
    let lookup = json!({
        "type": "object",
        "required": ["template_id"],
        "properties": {
            "template_id": { "type": "string" },
            "slots": { "type": "object" },
            "schema_version": { "type": "string" }
        }
    });
    let put = json!({
        "type": "object",
        "required": ["template_id", "plan"],
        "properties": {
            "template_id": { "type": "string" },
            "slots_schema": { "type": "array", "items": { "type": "string" } },
            "plan": {},
            "summary": { "type": "string" },
            "privacy": { "type": "string", "enum": ["local", "fleet", "distro"] },
            "confirm_required": { "type": "boolean" },
            "confirm": { "type": "boolean" }
        }
    });
    let confirm_obj = json!({
        "type": "object",
        "properties": {
            "confirm": { "type": "boolean" },
            "delay_sec": { "type": "number" }
        }
    });
    let pkg = json!({
        "type": "object",
        "required": ["package"],
        "properties": {
            "package": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let pkg_opt = json!({
        "type": "object",
        "properties": {
            "package": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let settings = json!({
        "type": "object",
        "properties": { "panel": { "type": "string" } }
    });
    let apps = json!({
        "type": "object",
        "properties": { "query": { "type": "string" } }
    });
    let wifi = json!({
        "type": "object",
        "required": ["ssid"],
        "properties": {
            "ssid": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let fs_del = json!({
        "type": "object",
        "required": ["path"],
        "properties": {
            "path": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let fs_move = json!({
        "type": "object",
        "required": ["src", "dst"],
        "properties": {
            "src": { "type": "string" },
            "dst": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let port_owner = json!({
        "type": "object",
        "required": ["port"],
        "properties": { "port": { "type": ["string", "number"] } }
    });
    let receiver = json!({
        "type": "object",
        "properties": { "confirm": { "type": "boolean" } }
    });
    let mesh_hist = json!({
        "type": "object",
        "properties": {
            "ask": { "type": "string", "description": "Optional ask / substring to filter recent mesh events" },
            "limit": { "type": "number", "description": "Max events (1–200, default 50)" }
        }
    });
    let git_path = json!({
        "type": "object",
        "properties": { "path": { "type": "string" } }
    });
    let git_add = json!({
        "type": "object",
        "required": ["paths"],
        "properties": {
            "paths": {
                "oneOf": [
                    { "type": "array", "items": { "type": "string" } },
                    { "type": "string" }
                ]
            },
            "confirm": { "type": "boolean" }
        }
    });
    let git_commit = json!({
        "type": "object",
        "properties": {
            "message": { "type": "string" },
            "path": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });
    let git_log = json!({
        "type": "object",
        "properties": {
            "limit": { "type": ["number", "string"] },
            "path": { "type": "string" }
        }
    });
    let git_diff = json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "staged": { "type": ["boolean", "string"] }
        }
    });
    let git_stash = json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["push", "pop", "list"] },
            "confirm": { "type": "boolean" }
        }
    });
    let git_branch_name = json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": { "type": "string" },
            "confirm": { "type": "boolean" }
        }
    });

    let mut tools = vec![
        tool_def("si_classify", "Classify an ask into OS routine template_id + slots (or non_os)", ask, true),
        tool_def("si_cache_lookup", "Lookup SI routine cache by template_id; MISS may call built-in backends then put", lookup, true),
        tool_def("si_cache_put", "Store a templatized MCP tool plan in the local SI cache", put, false),
        tool_def("si_cache_stats", "SI routine cache counts and armed flag", empty.clone(), true),
        tool_def(
            "si_mesh_history",
            "Prefer-local fleet IRC mesh history snapshot (before remote Chat backends)",
            mesh_hist,
            true,
        ),
        // Twofold console: Cache A curation, outbox, overlay, jobs, topic switch
        tool_def(
            "si_outbox_append",
            "Queue local IRC log lines for sanitized delta ship (remote MCP is IRC-blind)",
            json!({
                "type": "object",
                "required": ["lines"],
                "properties": {
                    "lines": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["msg_ref", "text"],
                            "properties": {
                                "msg_ref": { "type": "string" },
                                "text": { "type": "string" },
                                "nick": { "type": "string" },
                                "ts": { "type": "number" }
                            }
                        }
                    }
                }
            }),
            false,
        ),
        tool_def(
            "si_outbox_delta",
            "Sanitized log delta since last ack (at-least-once until si_outbox_ack)",
            empty.clone(),
            true,
        ),
        tool_def(
            "si_outbox_ack",
            "Advance outbox cursor after successful curation",
            json!({
                "type": "object",
                "required": ["through_msg_ref"],
                "properties": { "through_msg_ref": { "type": "string" } }
            }),
            false,
        ),
        tool_def(
            "si_curate_topics",
            "Cache A: batch-assign every msg_ref in a sanitized delta to topics (creates/overlay); never drops lines",
            json!({
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "msg_ref": { "type": "string" },
                                "text": { "type": "string" }
                            }
                        }
                    },
                    "use_cache": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool_def(
            "si_overlay_get",
            "Local annotation overlay msg_ref → topic_id (no IRC PRIVMSG rewrite)",
            json!({
                "type": "object",
                "properties": { "msg_ref": { "type": "string" } }
            }),
            true,
        ),
        tool_def(
            "si_jobs_list",
            "List SI jobs and topic statuses for the live panel",
            json!({
                "type": "object",
                "properties": { "topic_id": { "type": "number" } }
            }),
            true,
        ),
        tool_def(
            "si_job_plan",
            "Cache B: attach OS routine plan to a job, or decline non-OS (local unresolved)",
            json!({
                "type": "object",
                "required": ["job_id", "ask"],
                "properties": {
                    "job_id": { "type": "string" },
                    "ask": { "type": "string" }
                }
            }),
            false,
        ),
        tool_def(
            "si_job_approve",
            "UI Approve for a job plan — requires confirm: true (not chat yes)",
            json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": { "type": "string" },
                    "confirm": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool_def(
            "si_job_cancel",
            "Cancel a SI job",
            json!({
                "type": "object",
                "required": ["job_id"],
                "properties": { "job_id": { "type": "string" } }
            }),
            false,
        ),
        tool_def(
            "si_topic_reassign",
            "Propose or authorize topic switch (confirm: true applies overlay)",
            json!({
                "type": "object",
                "properties": {
                    "confirm": { "type": "boolean" },
                    "from_topic_id": { "type": "number" },
                    "to_topic_id": { "type": "number" },
                    "msg_refs": { "type": "array", "items": { "type": "string" } },
                    "reason": { "type": "string" },
                    "create_topic": { "type": "boolean" },
                    "to_topic_slug": { "type": "string" },
                    "to_topic_title": { "type": "string" }
                }
            }),
            false,
        ),
        tool_def(
            "si_panel_snapshot",
            "Realtime SI panel payload: topics, pending jobs, outbox, overlay stats",
            empty.clone(),
            true,
        ),
        tool_def("os_sys_status", "Uptime, load, mem, disk summary (stub OK)", empty.clone(), true),
        tool_def("os_sys_shutdown", "Shut down — requires confirm: true (simulated unless RELAY_OS_MCP_REAL_EXEC=1)", confirm_obj.clone(), false),
        tool_def("os_sys_restart", "Restart — requires confirm: true (simulated unless RELAY_OS_MCP_REAL_EXEC=1)", confirm_obj, false),
        tool_def("os_settings_open", "Open Settings panel (stub URL / status)", settings, true),
        tool_def("os_apps_list", "List installed / catalog apps (demo stub)", apps, true),
        tool_def("os_pkg_install", "Install package — requires confirm: true (simulated unless RELAY_OS_MCP_REAL_EXEC=1)", pkg.clone(), false),
        tool_def("os_pkg_update", "Update package or system — requires confirm: true", pkg_opt, false),
        tool_def("os_pkg_remove", "Remove package — requires confirm: true", pkg, false),
        tool_def("os_net_status", "Network iface / IP summary (stub)", empty.clone(), true),
        tool_def("os_wifi_list", "List Wi-Fi SSIDs (stub list)", empty.clone(), true),
        tool_def("os_wifi_connect", "Connect to Wi-Fi — requires confirm: true", wifi, false),
        tool_def("os_fs_delete", "Delete a path — requires confirm: true (simulated unless RELAY_OS_MCP_REAL_EXEC=1)", fs_del, false),
        tool_def("os_fs_move", "Move/rename a path — requires confirm: true (simulated unless RELAY_OS_MCP_REAL_EXEC=1)", fs_move, false),
        tool_def("os_net_port_owner", "Report process owning a TCP/UDP port (stub OK)", port_owner, true),
        tool_def("os_mesh_status", "Fleet / IRC mesh status + cache armed", empty.clone(), true),
        tool_def("os_receiver_enter", "Enter receiver mode (mild confirm; in-process stub)", receiver, false),
        tool_def("os_receiver_leave", "Leave receiver mode", empty.clone(), true),
        // Phase 16 / C1 — git stubs (mutating tools confirm-gated)
        tool_def("os_git_status", "Git status summary (stub; porcelain-ish)", git_path, true),
        tool_def("os_git_add", "Stage paths — mild confirm (stub)", git_add, false),
        tool_def("os_git_commit", "Create commit — mild confirm (stub; text/pointers only)", git_commit, false),
        tool_def("os_git_log", "Recent commits (stub)", git_log, true),
        tool_def("os_git_diff", "Diff summary (stub)", git_diff, true),
        tool_def("os_git_stash", "Stash push/pop/list — mild confirm for push/pop (stub)", git_stash, false),
        tool_def("os_git_branch_list", "List branches + current (stub)", empty.clone(), true),
        tool_def("os_git_branch_create", "Create branch — mild confirm (stub)", git_branch_name.clone(), false),
        tool_def("os_git_branch_checkout", "Switch branch — mild confirm (stub)", git_branch_name, false),
        tool_def(
            "os_fs_find",
            "Find / search files by query (Finder topic; stub results OK)",
            json!({
                "type": "object",
                "required": ["query"],
                "properties": { "query": { "type": "string" } }
            }),
            true,
        ),
        tool_def(
            "si_curation_get_rules",
            "File-history curation rules (default cadence: daily)",
            empty.clone(),
            true,
        ),
        tool_def(
            "si_curation_put_rules",
            "Update file-history curation rules — requires confirm: true",
            json!({
                "type": "object",
                "required": ["rules"],
                "properties": {
                    "rules": { "type": "object" },
                    "confirm": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool_def(
            "si_curation_run_once",
            "Run one file-history curation commit on the shell overlay (~/.clevos/shell) — requires confirm: true",
            json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string" },
                    "confirm": { "type": "boolean" }
                }
            }),
            false,
        ),
    ];
    tools.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("name").and_then(|v| v.as_str()).unwrap_or(""))
    });
    json!({ "tools": tools })
}

fn confirm_true(args: &Value) -> bool {
    match args.get("confirm") {
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) => s == "true" || s == "1",
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        _ => false,
    }
}

/// When true, destructive tools may invoke host commands (shutdown/apt/nmcli).
/// Default off — M2 still returns `executed: true` in simulated mode so demos
/// and tests never power off or mutate packages accidentally.
fn real_exec_enabled() -> bool {
    matches!(
        std::env::var("RELAY_OS_MCP_REAL_EXEC")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn delay_sec(args: &Value) -> u64 {
    args.get("delay_sec")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .unwrap_or(0)
}

fn confirm_required(tool: &str, detail: Value) -> Value {
    json!({
        "status": "confirm_required",
        "tool": tool,
        "executed": false,
        "message": format!("{tool} requires confirm: true (destructive; never auto-executes on cache HIT)"),
        "plan_hint": detail,
    })
}

/// Spawn a host command; returns Ok(stdout_summary) or Err(message).
fn spawn_host(program: &str, args: &[&str]) -> Result<String, String> {
    use std::process::Command;
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        Err(format!(
            "{program} exited {}: {}",
            out.status.code().unwrap_or(-1),
            if stderr.is_empty() { stdout } else { stderr }
        ))
    }
}

fn execute_power(tool: &str, args: &Value, action: &str) -> Value {
    let detail = json!({ "delay_sec": delay_sec(args) });
    if !confirm_true(args) {
        return confirm_required(tool, detail);
    }
    let delay = delay_sec(args);
    if real_exec_enabled() {
        // `shutdown` accepts +minutes; map seconds → minutes (ceil), 0 → now.
        let when = if delay == 0 {
            "now".to_string()
        } else {
            format!("+{}", delay.div_ceil(60).max(1))
        };
        let flag = if action == "reboot" { "-r" } else { "-h" };
        match spawn_host("shutdown", &[flag, &when]) {
            Ok(msg) => json!({
                "scheduled": true,
                "delay_sec": delay,
                "executed": true,
                "mode": "host",
                "tool": tool,
                "message": msg,
            }),
            Err(e) => json!({
                "status": "error",
                "scheduled": false,
                "executed": false,
                "mode": "host",
                "tool": tool,
                "message": e,
            }),
        }
    } else {
        json!({
            "scheduled": true,
            "delay_sec": delay,
            "executed": true,
            "mode": "simulated",
            "tool": tool,
            "message": format!("{tool} scheduled (simulated; set RELAY_OS_MCP_REAL_EXEC=1 for host {action})"),
        })
    }
}

fn execute_pkg(tool: &str, args: &Value, action: &str, package: &str) -> Value {
    let detail = json!({ "package": package });
    if !confirm_true(args) {
        return confirm_required(tool, detail);
    }
    if real_exec_enabled() {
        let result = match action {
            "install" => spawn_host("apt-get", &["install", "-y", package]),
            "remove" => spawn_host("apt-get", &["remove", "-y", package]),
            "update" if package == "*" || package.is_empty() => {
                spawn_host("apt-get", &["update"]).and_then(|_| {
                    spawn_host("apt-get", &["upgrade", "-y"])
                })
            }
            "update" => spawn_host("apt-get", &["install", "--only-upgrade", "-y", package]),
            other => Err(format!("unknown pkg action: {other}")),
        };
        match result {
            Ok(msg) => json!({
                "status": "ok",
                "queued": false,
                "installed": action == "install",
                "removed": action == "remove",
                "updated": action == "update",
                "package": package,
                "executed": true,
                "mode": "host",
                "tool": tool,
                "message": msg,
            }),
            Err(e) => json!({
                "status": "error",
                "package": package,
                "executed": false,
                "mode": "host",
                "tool": tool,
                "message": e,
            }),
        }
    } else {
        json!({
            "status": "ok",
            "queued": true,
            "package": package,
            "executed": true,
            "mode": "simulated",
            "tool": tool,
            "message": format!("{tool} queued for {package} (simulated; set RELAY_OS_MCP_REAL_EXEC=1 for host apt)"),
        })
    }
}

fn execute_fs_delete(tool: &str, args: &Value, path: &str) -> Value {
    let detail = json!({ "path": path });
    if !confirm_true(args) {
        return confirm_required(tool, detail);
    }
    if real_exec_enabled() {
        match spawn_host("rm", &["-f", "--", path]) {
            Ok(msg) => json!({
                "deleted": true,
                "path": path,
                "executed": true,
                "mode": "host",
                "tool": tool,
                "message": msg,
            }),
            Err(e) => json!({
                "deleted": false,
                "path": path,
                "executed": false,
                "mode": "host",
                "status": "error",
                "tool": tool,
                "message": e,
            }),
        }
    } else {
        json!({
            "deleted": true,
            "path": path,
            "executed": true,
            "mode": "simulated",
            "tool": tool,
            "message": format!("delete {path} (simulated; set RELAY_OS_MCP_REAL_EXEC=1 for host rm)"),
        })
    }
}

fn execute_fs_move(tool: &str, args: &Value, src: &str, dst: &str) -> Value {
    let detail = json!({ "src": src, "dst": dst });
    if !confirm_true(args) {
        return confirm_required(tool, detail);
    }
    if real_exec_enabled() {
        match spawn_host("mv", &["--", src, dst]) {
            Ok(msg) => json!({
                "moved": true,
                "src": src,
                "dst": dst,
                "executed": true,
                "mode": "host",
                "tool": tool,
                "message": msg,
            }),
            Err(e) => json!({
                "moved": false,
                "src": src,
                "dst": dst,
                "executed": false,
                "mode": "host",
                "status": "error",
                "tool": tool,
                "message": e,
            }),
        }
    } else {
        json!({
            "moved": true,
            "src": src,
            "dst": dst,
            "executed": true,
            "mode": "simulated",
            "tool": tool,
            "message": format!("move {src} → {dst} (simulated; set RELAY_OS_MCP_REAL_EXEC=1 for host mv)"),
        })
    }
}

/// Mild-confirm git mutators (add/commit/stash push-pop/branch create-checkout).
/// C3: when targeting the shell-overlay curation repo, run real git (scoped;
/// does not require RELAY_OS_MCP_REAL_EXEC). Other paths stay simulated.
fn execute_git_mild(tool: &str, args: &Value, ok_body: Value) -> Value {
    if !confirm_true(args) {
        return confirm_required(tool, ok_body);
    }
    if crate::si_curation_worker::curation_real_git_enabled() && uses_curation_repo(args) {
        return execute_git_mild_host(tool, args);
    }
    let mut body = ok_body;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("executed".into(), json!(true));
        obj.entry("mode".to_string())
            .or_insert_with(|| json!("simulated"));
        obj.insert("tool".into(), json!(tool));
    }
    body
}

fn uses_curation_repo(args: &Value) -> bool {
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    if path.is_empty() {
        return true; // default = shell overlay
    }
    let want = crate::si_curation_worker::resolve_curation_repo();
    let got = expand_path_arg(path);
    got.starts_with(&want) || got == want
}

fn expand_path_arg(p: &str) -> std::path::PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(p)
}

fn execute_git_mild_host(tool: &str, args: &Value) -> Value {
    let repo = crate::si_curation_worker::resolve_curation_repo();
    let cwd = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(expand_path_arg)
        .unwrap_or_else(|| repo.clone());
    match tool {
        "os_git_add" => {
            let paths = normalize_git_paths(args);
            let add_res = if paths.is_empty() {
                spawn_git(&cwd, &["add", "-A"])
            } else {
                let mut cmd = vec!["add".to_string(), "--".into()];
                cmd.extend(paths.iter().cloned());
                let argv: Vec<&str> = cmd.iter().map(|s| s.as_str()).collect();
                spawn_git(&cwd, &argv)
            };
            match add_res {
                Ok(msg) => json!({
                    "executed": true,
                    "mode": "host",
                    "tool": tool,
                    "staged": if paths.is_empty() { json!(["-A"]) } else { json!(paths) },
                    "path": cwd.display().to_string(),
                    "message": if msg.is_empty() { "git add (host)".into() } else { msg },
                }),
                Err(e) => json!({
                    "executed": false,
                    "mode": "host",
                    "tool": tool,
                    "status": "error",
                    "message": e,
                }),
            }
        }
        "os_git_commit" => {
            let message = args
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("checkpoint");
            match spawn_git(&cwd, &["commit", "-m", message, "--no-gpg-sign"]) {
                Ok(msg) => {
                    let sha = spawn_git(&cwd, &["rev-parse", "--short", "HEAD"]).ok();
                    json!({
                        "executed": true,
                        "mode": "host",
                        "tool": tool,
                        "committed": true,
                        "sha": sha,
                        "message": message,
                        "path": cwd.display().to_string(),
                        "git_output": msg,
                        "stub": false,
                    })
                }
                Err(e) => json!({
                    "executed": false,
                    "mode": "host",
                    "tool": tool,
                    "committed": false,
                    "status": "error",
                    "message": e,
                    "path": cwd.display().to_string(),
                }),
            }
        }
        "os_git_stash" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("push");
            let git_args: &[&str] = match action {
                "pop" => &["stash", "pop"],
                _ => &["stash", "push", "-m", "si curation stash"],
            };
            match spawn_git(&cwd, git_args) {
                Ok(msg) => json!({
                    "executed": true,
                    "mode": "host",
                    "tool": tool,
                    "action": action,
                    "ok": true,
                    "message": msg,
                }),
                Err(e) => json!({
                    "executed": false,
                    "mode": "host",
                    "tool": tool,
                    "action": action,
                    "status": "error",
                    "message": e,
                }),
            }
        }
        "os_git_branch_create" => {
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match spawn_git(&cwd, &["branch", name]) {
                Ok(_) => json!({
                    "executed": true,
                    "mode": "host",
                    "tool": tool,
                    "created": true,
                    "name": name,
                    "stub": false,
                }),
                Err(e) => json!({
                    "executed": false,
                    "mode": "host",
                    "tool": tool,
                    "status": "error",
                    "message": e,
                }),
            }
        }
        "os_git_branch_checkout" => {
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match spawn_git(&cwd, &["checkout", name]) {
                Ok(_) => json!({
                    "executed": true,
                    "mode": "host",
                    "tool": tool,
                    "checked_out": true,
                    "name": name,
                    "stub": false,
                }),
                Err(e) => json!({
                    "executed": false,
                    "mode": "host",
                    "tool": tool,
                    "status": "error",
                    "message": e,
                }),
            }
        }
        other => json!({
            "executed": false,
            "mode": "host",
            "tool": other,
            "status": "error",
            "message": format!("{other} host path not implemented"),
        }),
    }
}

fn spawn_git(cwd: &std::path::Path, args: &[&str]) -> Result<String, String> {
    use std::process::Command;
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        Err(format!(
            "git {} failed ({}): {}",
            args.first().unwrap_or(&""),
            out.status.code().unwrap_or(-1),
            if stderr.is_empty() { stdout } else { stderr }
        ))
    }
}

fn normalize_git_paths(args: &Value) -> Vec<String> {
    match args.get("paths") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => s
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn execute_wifi_connect(tool: &str, args: &Value, ssid: &str) -> Value {
    let detail = json!({ "ssid": ssid });
    if !confirm_true(args) {
        return confirm_required(tool, detail);
    }
    if real_exec_enabled() {
        match spawn_host(
            "nmcli",
            &["device", "wifi", "connect", ssid],
        ) {
            Ok(msg) => json!({
                "connected": true,
                "ssid": ssid,
                "executed": true,
                "mode": "host",
                "tool": tool,
                "message": msg,
            }),
            Err(e) => json!({
                "connected": false,
                "ssid": ssid,
                "executed": false,
                "mode": "host",
                "status": "error",
                "tool": tool,
                "message": e,
            }),
        }
    } else {
        json!({
            "connected": true,
            "stubbed": false,
            "ssid": ssid,
            "executed": true,
            "mode": "simulated",
            "tool": tool,
            "message": format!("wifi connect to {ssid} (simulated; set RELAY_OS_MCP_REAL_EXEC=1 for nmcli)"),
        })
    }
}

fn uptime_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn call_tool(name: &str, args: &Value) -> Value {
    let result = (|| -> Result<Value, String> {
        match name {
            "si_classify" => {
                let ask = args
                    .get("ask")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "ask is required".to_string())?;
                Ok(store().classify(ask))
            }
            "si_cache_lookup" => {
                let template_id = args
                    .get("template_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "template_id is required".to_string())?;
                let slots = args.get("slots").cloned().unwrap_or(json!({}));
                let schema_version = args.get("schema_version").and_then(|v| v.as_str());
                Ok(store().lookup(template_id, &slots, schema_version))
            }
            "si_cache_put" => {
                let template_id = args
                    .get("template_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "template_id is required".to_string())?;
                let plan = args
                    .get("plan")
                    .cloned()
                    .ok_or_else(|| "plan is required".to_string())?;
                let slots_schema: Vec<String> = args
                    .get("slots_schema")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let privacy = args
                    .get("privacy")
                    .and_then(|v| v.as_str())
                    .unwrap_or("local");
                let summary = args
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let confirm_required = args
                    .get("confirm_required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                store().put_with_confirm(
                    template_id,
                    &slots_schema,
                    plan,
                    summary,
                    privacy,
                    confirm_required,
                    confirm_true(args),
                )
            }
            "si_cache_stats" => Ok(store().stats()),
            "si_mesh_history" => {
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(50);
                let ask = args
                    .get("ask")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("q").and_then(|v| v.as_str()));
                Ok(crate::irc_mesh::mesh_history_for_si(limit, ask))
            }
            "si_outbox_append" => {
                let lines = args
                    .get("lines")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| "lines array required".to_string())?;
                let parsed: Vec<crate::si_console_state::LogLine> = lines
                    .iter()
                    .filter_map(|l| {
                        let msg_ref = l.get("msg_ref")?.as_str()?.to_string();
                        let text = l.get("text")?.as_str()?.to_string();
                        Some(crate::si_console_state::LogLine {
                            msg_ref,
                            text,
                            nick: l
                                .get("nick")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            ts: l.get("ts").and_then(|v| v.as_u64()).unwrap_or(0),
                        })
                    })
                    .collect();
                Ok(crate::si_console_state::store().outbox_append(&parsed))
            }
            "si_outbox_delta" => Ok(crate::si_console_state::store().outbox_delta()),
            "si_outbox_ack" => {
                let through = args
                    .get("through_msg_ref")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "through_msg_ref required".to_string())?;
                Ok(crate::si_console_state::store().outbox_ack(through))
            }
            "si_curate_topics" => {
                let use_cache = args
                    .get("use_cache")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let lines = args
                    .get("lines")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                Ok(crate::si_console_state::store().curate_topics(&lines, use_cache))
            }
            "si_overlay_get" => {
                let msg_ref = args.get("msg_ref").and_then(|v| v.as_str());
                Ok(crate::si_console_state::store().overlay_get(msg_ref))
            }
            "si_jobs_list" => {
                let topic_id = args
                    .get("topic_id")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32);
                Ok(crate::si_console_state::store().jobs_list(topic_id))
            }
            "si_job_plan" => {
                let job_id = args
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "job_id required".to_string())?;
                let ask = args
                    .get("ask")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "ask required".to_string())?;
                Ok(crate::si_console_state::store().job_plan_os(job_id, ask))
            }
            "si_job_approve" => {
                let job_id = args
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "job_id required".to_string())?;
                Ok(crate::si_console_state::store().job_approve(job_id, confirm_true(args)))
            }
            "si_job_cancel" => {
                let job_id = args
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "job_id required".to_string())?;
                Ok(crate::si_console_state::store().job_cancel(job_id))
            }
            "si_topic_reassign" => {
                if confirm_true(args) {
                    Ok(crate::si_console_state::store().topic_reassign_authorize(true))
                } else {
                    let from_topic_id = args
                        .get("from_topic_id")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| "from_topic_id required to propose".to_string())?
                        as u32;
                    let to_topic_id = args
                        .get("to_topic_id")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| "to_topic_id required to propose".to_string())?
                        as u32;
                    let msg_refs: Vec<String> = args
                        .get("msg_refs")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok(crate::si_console_state::store().topic_reassign_propose(
                        crate::si_console_state::TopicReassignPlan {
                            from_topic_id,
                            to_topic_id,
                            msg_refs,
                            reason: args
                                .get("reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            create_topic: args
                                .get("create_topic")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false),
                            to_topic_slug: args
                                .get("to_topic_slug")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            to_topic_title: args
                                .get("to_topic_title")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                        },
                    ))
                }
            }
            "si_panel_snapshot" => Ok(crate::si_console_state::store().panel_snapshot()),
            "os_fs_find" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "query required".to_string())?;
                Ok(json!({
                    "stub": true,
                    "query": query,
                    "matches": [
                        { "path": "~/Documents/example.txt", "score": 0.91 },
                        { "path": "~/Desktop/notes.md", "score": 0.84 }
                    ],
                    "message": "finder search (stub; wire Pass B index later)",
                    "topic_hint": "finder",
                }))
            }
            "si_curation_get_rules" => Ok(crate::si_console_state::store().curation_get_rules()),
            "si_curation_put_rules" => {
                let rules = args
                    .get("rules")
                    .cloned()
                    .ok_or_else(|| "rules object required".to_string())?;
                Ok(crate::si_console_state::store().curation_put_rules(rules, confirm_true(args)))
            }
            "si_curation_run_once" => {
                let message = args.get("message").and_then(|v| v.as_str());
                Ok(crate::si_console_state::store().curation_run_once(message, confirm_true(args)))
            }
            "os_sys_status" => Ok(json!({
                "stub": true,
                "uptime_hint_sec": uptime_secs() % 86400,
                "load": [0.12, 0.18, 0.15],
                "mem": { "total_mb": 8192, "used_mb": 3200, "avail_mb": 4992 },
                "disk": { "root_pct": 42, "free_gb": 48.5 },
            })),
            "os_sys_shutdown" => Ok(execute_power(name, args, "poweroff")),
            "os_sys_restart" => Ok(execute_power(name, args, "reboot")),
            "os_settings_open" => {
                let panel = args.get("panel").and_then(|v| v.as_str()).unwrap_or("");
                Ok(json!({
                    "opened": true,
                    "stub": true,
                    "panel": if panel.is_empty() { Value::Null } else { json!(panel) },
                    "url": if panel.is_empty() {
                        "/settings/".to_string()
                    } else {
                        format!("/settings/?panel={panel}")
                    }
                }))
            }
            "os_apps_list" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let apps = vec![
                    json!({ "id": "firefox", "name": "Firefox", "kind": "catalog" }),
                    json!({ "id": "vlc", "name": "VLC", "kind": "catalog" }),
                    json!({ "id": "settings", "name": "Settings", "kind": "system" }),
                    json!({ "id": "chat", "name": "Chat", "kind": "system" }),
                ];
                let filtered: Vec<Value> = if query.is_empty() {
                    apps
                } else {
                    apps.into_iter()
                        .filter(|a| {
                            a.get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .contains(&query)
                                || a.get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_ascii_lowercase()
                                    .contains(&query)
                        })
                        .collect()
                };
                Ok(json!({ "stub": true, "apps": filtered, "count": filtered.len() }))
            }
            "os_pkg_install" => {
                let package = args
                    .get("package")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "package is required".to_string())?;
                Ok(execute_pkg(name, args, "install", package))
            }
            "os_pkg_update" => {
                let package = args
                    .get("package")
                    .and_then(|v| v.as_str())
                    .unwrap_or("*");
                Ok(execute_pkg(name, args, "update", package))
            }
            "os_pkg_remove" => {
                let package = args
                    .get("package")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "package is required".to_string())?;
                Ok(execute_pkg(name, args, "remove", package))
            }
            "os_net_status" => Ok(json!({
                "stub": true,
                "ifaces": [
                    { "name": "lo", "up": true, "addrs": ["127.0.0.1/8"] },
                    { "name": "eth0", "up": true, "addrs": ["192.168.1.50/24"] }
                ]
            })),
            "os_wifi_list" => Ok(json!({
                "stub": true,
                "ssids": [
                    { "ssid": "HomeNet", "signal": -48 },
                    { "ssid": "Guest", "signal": -67 },
                    { "ssid": "FleetLab", "signal": -55 }
                ]
            })),
            "os_wifi_connect" => {
                let ssid = args
                    .get("ssid")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "ssid is required".to_string())?;
                Ok(execute_wifi_connect(name, args, ssid))
            }
            "os_fs_delete" => {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "path is required".to_string())?;
                Ok(execute_fs_delete(name, args, path))
            }
            "os_fs_move" => {
                let src = args
                    .get("src")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "src is required".to_string())?;
                let dst = args
                    .get("dst")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "dst is required".to_string())?;
                Ok(execute_fs_move(name, args, src, dst))
            }
            "os_net_port_owner" => {
                let port = args
                    .get("port")
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => String::new(),
                    })
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "port is required".to_string())?;
                Ok(json!({
                    "stub": true,
                    "port": port,
                    "owner": null,
                    "message": format!("port {port} owner lookup (stub; set RELAY_OS_MCP_REAL_EXEC=1 for ss/lsof later)"),
                }))
            }
            "os_mesh_status" => {
                let receiver = *RECEIVER_MODE.lock().expect("receiver lock");
                let (irc_connected, peers) = match crate::irc_mesh::hub() {
                    Some(hub) => {
                        let nodes = hub.known_nodes();
                        let list: Vec<Value> = nodes
                            .into_iter()
                            .map(|(name, info)| {
                                json!({
                                    "account": name,
                                    "role": info.role,
                                    "ver": info.ver,
                                    "last_seen": info.last_seen,
                                })
                            })
                            .collect();
                        (hub.is_connected(), list)
                    }
                    None => (false, Vec::new()),
                };
                Ok(json!({
                    "irc_connected": irc_connected,
                    "irc_enabled": crate::irc_mesh::mesh_mode_active(),
                    "peers": peers,
                    "si_cache_peers": inference_cache::peer_bases(),
                    "cache_armed": inference_cache::cache_armed(),
                    "fleet_armed": inference_cache::enabled(),
                    "seed_count": store().seed_count(),
                    "persist_path": store().persist_path_display(),
                    "receiver_mode": receiver,
                }))
            }
            "os_receiver_enter" => {
                // Mild confirm: accept without confirm but note it; with confirm set flag.
                let mut mode = RECEIVER_MODE.lock().expect("receiver lock");
                if !confirm_true(args) && !*mode {
                    return Ok(json!({
                        "status": "confirm_required",
                        "tool": name,
                        "executed": false,
                        "message": "os_receiver_enter recommends confirm: true (mild mutate)",
                        "mode": if *mode { "receiver" } else { "normal" },
                    }));
                }
                *mode = true;
                Ok(json!({ "mode": "receiver", "stub": true }))
            }
            "os_receiver_leave" => {
                *RECEIVER_MODE.lock().expect("receiver lock") = false;
                Ok(json!({ "mode": "normal", "stub": true }))
            }
            "os_git_status" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if crate::si_curation_worker::curation_real_git_enabled()
                    && (path.is_empty() || uses_curation_repo(args))
                {
                    Ok(crate::si_curation_worker::git_status_host(if path.is_empty() {
                        None
                    } else {
                        Some(path)
                    }))
                } else {
                    Ok(json!({
                        "stub": true,
                        "path": if path.is_empty() { Value::Null } else { json!(path) },
                        "branch": "main",
                        "dirty": ["README.md", "docs/note.txt"],
                        "staged": [],
                        "clean": false,
                        "message": "git status (stub)",
                    }))
                }
            }
            "os_git_add" => Ok(execute_git_mild(
                name,
                args,
                json!({
                    "staged": normalize_git_paths(args),
                    "stub": true,
                    "message": "git add (stub)",
                }),
            )),
            "os_git_commit" => {
                let message = args
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("checkpoint");
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                Ok(execute_git_mild(
                    name,
                    args,
                    json!({
                        "committed": true,
                        "sha": "stub0001",
                        "message": message,
                        "path": if path.is_empty() { Value::Null } else { json!(path) },
                        "stub": true,
                        "mode": "simulated",
                    }),
                ))
            }
            "os_git_log" => {
                let limit = args
                    .get("limit")
                    .map(|v| match v {
                        Value::Number(n) => n.as_u64().unwrap_or(5),
                        Value::String(s) => s.parse().unwrap_or(5),
                        _ => 5,
                    })
                    .unwrap_or(5)
                    .clamp(1, 50);
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if crate::si_curation_worker::curation_real_git_enabled()
                    && (path.is_empty() || uses_curation_repo(args))
                {
                    Ok(crate::si_curation_worker::git_log_host(
                        if path.is_empty() { None } else { Some(path) },
                        limit,
                    ))
                } else {
                    Ok(json!({
                        "stub": true,
                        "path": if path.is_empty() { Value::Null } else { json!(path) },
                        "limit": limit,
                        "commits": [
                            { "sha": "abc1234", "subject": "docs: seed catalog", "relative": "2 hours ago" },
                            { "sha": "def5678", "subject": "feat: SI cache HIT", "relative": "1 day ago" }
                        ],
                    }))
                }
            }
            "os_git_diff" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let staged = match args.get("staged") {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => s == "true" || s == "1",
                    _ => false,
                };
                Ok(json!({
                    "stub": true,
                    "path": if path.is_empty() { Value::Null } else { json!(path) },
                    "staged": staged,
                    "summary": if staged { "No staged changes (stub)" } else { "2 files changed, 12 insertions(+) (stub)" },
                    "files": ["README.md", "docs/note.txt"],
                }))
            }
            "os_git_stash" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("push");
                if action == "list" {
                    return Ok(json!({
                        "stub": true,
                        "action": "list",
                        "entries": [{ "index": 0, "message": "WIP on main (stub)" }],
                    }));
                }
                if action != "push" && action != "pop" {
                    return Err(format!("os_git_stash action must be push|pop|list, got {action}"));
                }
                Ok(execute_git_mild(
                    name,
                    args,
                    json!({
                        "stub": true,
                        "action": action,
                        "ok": true,
                        "mode": "simulated",
                        "message": format!("git stash {action} (stub)"),
                    }),
                ))
            }
            "os_git_branch_list" => Ok(json!({
                "stub": true,
                "current": "main",
                "branches": ["main", "develop", "topic/demo"],
            })),
            "os_git_branch_create" => {
                let bname = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "name is required".to_string())?;
                Ok(execute_git_mild(
                    name,
                    args,
                    json!({
                        "created": true,
                        "name": bname,
                        "stub": true,
                        "mode": "simulated",
                    }),
                ))
            }
            "os_git_branch_checkout" => {
                let bname = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "name is required".to_string())?;
                Ok(execute_git_mild(
                    name,
                    args,
                    json!({
                        "checked_out": true,
                        "name": bname,
                        "stub": true,
                        "mode": "simulated",
                    }),
                ))
            }
            other => Err(format!("Unknown tool: {other}")),
        }
    })();

    match result {
        Ok(data) => json_tool_result(data),
        Err(e) => json_tool_error(e),
    }
}

fn handle_jsonrpc(body: &Value) -> Value {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");

    if body.get("id").is_none() && (method.starts_with("notifications/") || method == "initialized")
    {
        return json!({});
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            }
        })),
        "tools/list" | "list_tools" => Ok(tools_list()),
        "tools/call" | "call_tool" => {
            let params = body.get("params").cloned().unwrap_or(json!({}));
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if name.is_empty() {
                Err("params.name is required".to_string())
            } else {
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                Ok(call_tool(name, &args))
            }
        }
        "ping" => Ok(json!({})),
        "" => Err("missing method".into()),
        other => Err(format!("Method not found: {other}")),
    };

    match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => {
            let code = if e.starts_with("Method not found") {
                -32601
            } else if e.contains("required") {
                -32602
            } else {
                -32000
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": e }
            })
        }
    }
}

/// GET /api/mcp/clevos-os?health=1
pub async fn get_mcp_os(
    State(_state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if q.get("health").map(|s| s.as_str()) != Some("1") {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST, GET, DELETE")],
            "Use POST for MCP JSON-RPC, GET ?health=1, or DELETE for session teardown",
        )
            .into_response();
    }
    let tool_count = tools_list()
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    json_response(
        StatusCode::OK,
        json!({
            "name": SERVER_NAME,
            "version": SERVER_VERSION,
            "status": "ok",
            "transport": "streamable-http",
            "stateless": true,
            "mcpEnabled": true,
            "toolCount": tool_count,
            "cacheArmed": inference_cache::cache_armed(),
            "fleetArmed": inference_cache::enabled(),
            "seedCount": store().seed_count(),
            "seedOrigin": store().seed_origin(),
            "schemaVersion": store().schema_version(),
            "meshHistoryPrefer": true,
        }),
    )
}

/// DELETE /api/mcp/clevos-os — stateless session teardown.
pub async fn delete_mcp_os(State(_state): State<AppState>) -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// POST /api/mcp/clevos-os — MCP JSON-RPC (stateless).
pub async fn post_mcp_os(
    State(_state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(body)) = body else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "JSON body required" }),
        );
    };

    if let Value::Array(batch) = &body {
        let out: Vec<Value> = batch
            .iter()
            .map(handle_jsonrpc)
            .filter(|r| r.as_object().map(|o| !o.is_empty()).unwrap_or(true))
            .collect();
        return json_response(StatusCode::OK, Value::Array(out));
    }

    let resp = handle_jsonrpc(&body);
    if resp.as_object().map(|o| o.is_empty()).unwrap_or(false) {
        return StatusCode::ACCEPTED.into_response();
    }
    json_response(StatusCode::OK, resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::path::PathBuf;

    fn test_state() -> AppState {
        // Minimal state — mcp_os does not touch repos.
        AppState {
            repo_path: PathBuf::from("/tmp"),
            serve_context: ServeContext::BareFleet,
            static_paths: Vec::new(),
            node_fqdn: None,
            relay_server_id: None,
            authorized_repos: None,
            parked_domains: None,
            features_manifest: None,
            git_ensure_bare_enabled: false,
            web_assets_repo: None,
            web_assets_branch: "main".into(),
        }
    }

    #[tokio::test]
    async fn health_reports_seed_and_tools() {
        let resp = get_mcp_os(
            State(test_state()),
            Query([("health".into(), "1".into())].into_iter().collect()),
        )
        .await;
        let (p, b) = resp.into_response().into_parts();
        assert_eq!(p.status, StatusCode::OK);
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        assert_eq!(j["mcpEnabled"], true);
        assert_eq!(j["seedCount"], 24);
        assert!(j["toolCount"].as_u64().unwrap() >= 30);
        assert_eq!(j["cacheArmed"], true);
    }

    #[tokio::test]
    async fn classify_lookup_git_status_hit() {
        let state = test_state();
        let classify = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "si_classify", "arguments": { "ask": "Git status" } }
        });
        let resp = post_mcp_os(State(state.clone()), Some(Json(classify))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["template_id"], "os.git.status");

        let lookup = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "si_cache_lookup",
                "arguments": { "template_id": "os.git.status", "slots": {} }
            }
        });
        let resp2 = post_mcp_os(State(state), Some(Json(lookup))).await;
        let (_, b2) = resp2.into_response().into_parts();
        let j2: Value = serde_json::from_slice(&to_bytes(b2, usize::MAX).await.unwrap()).unwrap();
        let hit: Value =
            serde_json::from_str(j2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["source"], "distro");
        assert_eq!(hit["plan"]["steps"][0]["tool"], "os_git_status");
    }

    #[tokio::test]
    async fn git_commit_without_confirm_is_gated() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "os_git_commit", "arguments": { "message": "wip" } }
        });
        let resp = post_mcp_os(State(test_state()), Some(Json(call))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["status"], "confirm_required");
        assert_eq!(inner["executed"], false);
    }

    #[tokio::test]
    async fn classify_lookup_shutdown_hit() {
        let state = test_state();
        let classify = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "si_classify", "arguments": { "ask": "Shut down please" } }
        });
        let resp = post_mcp_os(State(state.clone()), Some(Json(classify))).await;
        let (p, b) = resp.into_response().into_parts();
        assert_eq!(p.status, StatusCode::OK);
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let text = j["result"]["content"][0]["text"].as_str().unwrap();
        let inner: Value = serde_json::from_str(text).unwrap();
        assert_eq!(inner["template_id"], "os.sys.shutdown");

        let lookup = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "si_cache_lookup",
                "arguments": { "template_id": "os.sys.shutdown", "slots": {} }
            }
        });
        let resp2 = post_mcp_os(State(state), Some(Json(lookup))).await;
        let (p2, b2) = resp2.into_response().into_parts();
        assert_eq!(p2.status, StatusCode::OK);
        let j2: Value = serde_json::from_slice(&to_bytes(b2, usize::MAX).await.unwrap()).unwrap();
        let text2 = j2["result"]["content"][0]["text"].as_str().unwrap();
        let hit: Value = serde_json::from_str(text2).unwrap();
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["plan"]["steps"][0]["tool"], "os_sys_shutdown");
        assert_eq!(hit["plan"]["steps"][0]["confirm_required"], true);
    }

    #[tokio::test]
    async fn classify_lookup_install_hit() {
        let state = test_state();
        let classify = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "si_classify", "arguments": { "ask": "Install Firefox" } }
        });
        let resp = post_mcp_os(State(state.clone()), Some(Json(classify))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["template_id"], "os.pkg.install");
        assert_eq!(inner["slots"]["package"], "firefox");

        let lookup = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "si_cache_lookup",
                "arguments": {
                    "template_id": inner["template_id"],
                    "slots": inner["slots"]
                }
            }
        });
        let resp2 = post_mcp_os(State(state), Some(Json(lookup))).await;
        let (_, b2) = resp2.into_response().into_parts();
        let j2: Value = serde_json::from_slice(&to_bytes(b2, usize::MAX).await.unwrap()).unwrap();
        let hit: Value =
            serde_json::from_str(j2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["plan"]["steps"][0]["args"]["package"], "firefox");
    }

    #[tokio::test]
    async fn shutdown_without_confirm_is_gated() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "os_sys_shutdown", "arguments": {} }
        });
        let resp = post_mcp_os(State(test_state()), Some(Json(call))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["status"], "confirm_required");
        assert_eq!(inner["executed"], false);
    }

    #[tokio::test]
    async fn shutdown_with_confirm_executes_simulated() {
        // Ensure host power is not invoked in tests.
        std::env::remove_var("RELAY_OS_MCP_REAL_EXEC");
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "os_sys_shutdown",
                "arguments": { "confirm": true, "delay_sec": 30 }
            }
        });
        let resp = post_mcp_os(State(test_state()), Some(Json(call))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["scheduled"], true);
        assert_eq!(inner["executed"], true);
        assert_eq!(inner["mode"], "simulated");
        assert_eq!(inner["delay_sec"], 30);
    }

    #[tokio::test]
    async fn pkg_install_with_confirm_queues_simulated() {
        std::env::remove_var("RELAY_OS_MCP_REAL_EXEC");
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "os_pkg_install",
                "arguments": { "package": "firefox", "confirm": true }
            }
        });
        let resp = post_mcp_os(State(test_state()), Some(Json(call))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["executed"], true);
        assert_eq!(inner["queued"], true);
        assert_eq!(inner["package"], "firefox");
        assert_eq!(inner["mode"], "simulated");
    }

    #[tokio::test]
    async fn cache_hit_plan_still_requires_confirm_on_execute() {
        // HIT returns a plan with confirm_required; calling the tool without
        // confirm must not execute (silent HIT execute forbidden).
        let lookup = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "si_cache_lookup",
                "arguments": { "template_id": "os.sys.shutdown", "slots": {} }
            }
        });
        let resp = post_mcp_os(State(test_state()), Some(Json(lookup))).await;
        let (_, b) = resp.into_response().into_parts();
        let j: Value = serde_json::from_slice(&to_bytes(b, usize::MAX).await.unwrap()).unwrap();
        let hit: Value =
            serde_json::from_str(j["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["plan"]["steps"][0]["confirm_required"], true);

        let step_tool = hit["plan"]["steps"][0]["tool"].as_str().unwrap();
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": step_tool, "arguments": {} }
        });
        let resp2 = post_mcp_os(State(test_state()), Some(Json(call))).await;
        let (_, b2) = resp2.into_response().into_parts();
        let j2: Value = serde_json::from_slice(&to_bytes(b2, usize::MAX).await.unwrap()).unwrap();
        let inner: Value =
            serde_json::from_str(j2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["status"], "confirm_required");
        assert_eq!(inner["executed"], false);
    }
}
