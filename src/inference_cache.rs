//! SI routine / inference cache (Phase 10 / M1).
//!
//! In-process seed store for the 14 demo manage-my-OS routines. MCP tools
//! (`si_classify`, `si_cache_lookup`, …) live on `POST /api/mcp/clevos-os`.
//! Product language: SI (not "AI").
//!
//! Enable fleet-facing arm via `RELAY_INFERENCE_CACHE=1` or alias `RELAY_SI_CACHE=1`.
//! Seed catalog is always loaded so local classify → lookup HITs work offline.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use tracing::info;

const SEED_JSON: &str = include_str!("si_routine_seed.json");
const SCHEMA_VERSION: &str = "1";

fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// True when LAN SI routine / inference cache is requested.
pub fn enabled() -> bool {
    env_truthy("RELAY_INFERENCE_CACHE") || env_truthy("RELAY_SI_CACHE")
}

/// Seed always available; env arms fleet-facing intent.
pub fn spawn() -> bool {
    let _ = store();
    let armed = enabled();
    if armed {
        info!(
            seed = store().seed_count(),
            "inference_cache: SI routine seed ready (RELAY_INFERENCE_CACHE / RELAY_SI_CACHE armed)"
        );
    } else {
        info!(
            seed = store().seed_count(),
            "inference_cache: SI routine seed ready (local; set RELAY_INFERENCE_CACHE=1 for fleet arm)"
        );
    }
    true
}

pub fn cache_armed() -> bool {
    enabled() || store().seed_count() > 0
}

pub fn store() -> &'static SiRoutineStore {
    static STORE: OnceLock<SiRoutineStore> = OnceLock::new();
    STORE.get_or_init(SiRoutineStore::from_seed)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolPlanStep {
    pub tool: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default)]
    pub confirm_required: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeedRoutine {
    pub template_id: String,
    #[serde(default)]
    pub slots_schema: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub confirm_required: bool,
    pub plan: Vec<ToolPlanStep>,
}

#[derive(Debug, Deserialize)]
struct SeedFile {
    #[serde(default)]
    schema_version: String,
    routines: Vec<SeedRoutine>,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    #[allow(dead_code)]
    slots_schema: Vec<String>,
    plan: Vec<ToolPlanStep>,
    summary: String,
    confirm_required: bool,
    #[allow(dead_code)]
    privacy: String,
    source: String,
}

#[derive(Debug, Default)]
struct Stats {
    hits: u64,
    misses: u64,
    puts: u64,
    last_status: Option<String>,
}

pub struct SiRoutineStore {
    entries: Mutex<HashMap<String, CacheEntry>>,
    stats: Mutex<Stats>,
    schema_version: String,
    seed_count: usize,
}

impl SiRoutineStore {
    fn from_seed() -> Self {
        let seed: SeedFile = serde_json::from_str(SEED_JSON).expect("si_routine_seed.json");
        let mut entries = HashMap::new();
        for r in &seed.routines {
            entries.insert(
                r.template_id.clone(),
                CacheEntry {
                    slots_schema: r.slots_schema.clone(),
                    plan: r.plan.clone(),
                    summary: r.summary.clone(),
                    confirm_required: r.confirm_required,
                    privacy: "local".into(),
                    source: "distro".into(),
                },
            );
        }
        let seed_count = entries.len();
        Self {
            entries: Mutex::new(entries),
            stats: Mutex::new(Stats::default()),
            schema_version: if seed.schema_version.is_empty() {
                SCHEMA_VERSION.into()
            } else {
                seed.schema_version
            },
            seed_count,
        }
    }

    pub fn seed_count(&self) -> usize {
        self.seed_count
    }

    pub fn schema_version(&self) -> &str {
        &self.schema_version
    }

    pub fn classify(&self, ask: &str) -> Value {
        match classify_ask(ask) {
            Some((template_id, slots, confidence)) => json!({
                "template_id": template_id,
                "slots": slots,
                "confidence": confidence,
                "schema_version": self.schema_version,
            }),
            None => json!({ "kind": "non_os", "ask": ask }),
        }
    }

    pub fn lookup(&self, template_id: &str, slots: &Value, schema_version: Option<&str>) -> Value {
        if let Some(sv) = schema_version {
            if !sv.is_empty() && sv != self.schema_version {
                self.record_miss();
                return json!({
                    "status": "MISS",
                    "reason": "schema_version_mismatch",
                    "expected": self.schema_version,
                    "got": sv,
                });
            }
        }
        let entries = self.entries.lock().expect("si cache lock");
        let Some(entry) = entries.get(template_id) else {
            drop(entries);
            self.record_miss();
            return json!({ "status": "MISS", "template_id": template_id });
        };

        let slot_map = slots_as_map(slots);
        let plan = render_plan(&entry.plan, &slot_map);
        let summary = render_summary(&entry.summary, &slot_map);
        let source = entry.source.clone();
        let confirm_required = entry.confirm_required;
        drop(entries);
        self.record_hit();

        json!({
            "status": "HIT",
            "source": source,
            "template_id": template_id,
            "schema_version": self.schema_version,
            "confirm_required": confirm_required,
            "plan": {
                "summary": summary,
                "steps": plan,
            }
        })
    }

    pub fn put_with_confirm(
        &self,
        template_id: &str,
        slots_schema: &[String],
        plan: Value,
        summary: Option<String>,
        privacy: &str,
        confirm_required: bool,
        confirm: bool,
    ) -> Result<Value, String> {
        if privacy != "local" && !confirm {
            return Err(format!(
                "confirm: true required when privacy is '{privacy}' (not local)"
            ));
        }
        let steps = parse_plan_steps(&plan)?;
        let entry = CacheEntry {
            slots_schema: slots_schema.to_vec(),
            plan: steps,
            summary: summary.unwrap_or_else(|| format!("Cached plan for {template_id}")),
            confirm_required,
            privacy: privacy.into(),
            source: "local".into(),
        };
        let key = template_id.to_string();
        self.entries
            .lock()
            .expect("si cache lock")
            .insert(key.clone(), entry);
        {
            let mut s = self.stats.lock().expect("si stats lock");
            s.puts += 1;
        }
        Ok(json!({ "stored": true, "key": key, "privacy": privacy }))
    }

    pub fn stats(&self) -> Value {
        let s = self.stats.lock().expect("si stats lock");
        let n = self.entries.lock().expect("si cache lock").len();
        json!({
            "armed": cache_armed(),
            "fleet_armed": enabled(),
            "schema_version": self.schema_version,
            "entries": n,
            "seed_count": self.seed_count,
            "hits": s.hits,
            "misses": s.misses,
            "puts": s.puts,
            "last_status": s.last_status,
        })
    }

    fn record_hit(&self) {
        let mut s = self.stats.lock().expect("si stats lock");
        s.hits += 1;
        s.last_status = Some("HIT".into());
    }

    fn record_miss(&self) {
        let mut s = self.stats.lock().expect("si stats lock");
        s.misses += 1;
        s.last_status = Some("MISS".into());
    }
}

fn slots_as_map(slots: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = slots.as_object() {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string().trim_matches('"').to_string(),
            };
            out.insert(k.clone(), s);
        }
    }
    out
}

fn render_summary(template: &str, slots: &HashMap<String, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in slots {
        let ph = format!("{{{{{k}}}}}");
        if k == "panel" && !v.is_empty() && !v.starts_with(' ') {
            out = out.replace(&ph, &format!(" ({v})"));
        } else if v.is_empty() && (k == "panel" || k == "query" || k == "package") {
            // Soft optional slots: drop placeholder or use wildcard.
            if k == "package" {
                out = out.replace(&ph, "all packages");
            } else {
                out = out.replace(&ph, "");
            }
        } else {
            out = out.replace(&ph, v);
        }
    }
    // Leftover placeholders → empty.
    while let Some(start) = out.find("{{") {
        if let Some(end) = out[start..].find("}}") {
            out.replace_range(start..start + end + 2, "");
        } else {
            break;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_plan(plan: &[ToolPlanStep], slots: &HashMap<String, String>) -> Vec<Value> {
    plan.iter()
        .map(|step| {
            let mut args = Map::new();
            for (k, v) in &step.args {
                args.insert(k.clone(), render_value(v, slots));
            }
            // Fill known slot keys into args when template used {{slot}} as whole string.
            json!({
                "tool": step.tool,
                "args": args,
                "confirm_required": step.confirm_required,
            })
        })
        .collect()
}

fn render_value(v: &Value, slots: &HashMap<String, String>) -> Value {
    match v {
        Value::String(s) => {
            if let Some(name) = s
                .strip_prefix("{{")
                .and_then(|x| x.strip_suffix("}}"))
            {
                return Value::String(slots.get(name).cloned().unwrap_or_default());
            }
            let mut out = s.clone();
            for (k, val) in slots {
                out = out.replace(&format!("{{{{{k}}}}}"), val);
            }
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| render_value(x, slots)).collect()),
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, val) in o {
                m.insert(k.clone(), render_value(val, slots));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

fn parse_plan_steps(plan: &Value) -> Result<Vec<ToolPlanStep>, String> {
    if let Some(steps) = plan.get("steps") {
        return serde_json::from_value(steps.clone())
            .map_err(|e| format!("invalid plan.steps: {e}"));
    }
    if plan.is_array() {
        return serde_json::from_value(plan.clone()).map_err(|e| format!("invalid plan: {e}"));
    }
    Err("plan must be an array of steps or { steps: [...] }".into())
}

/// Deterministic v0 classifier for the demo OS catalog (strict template ids).
pub fn classify_ask(ask: &str) -> Option<(String, Map<String, Value>, f64)> {
    let raw = ask.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();

    // Package remove before install ( overlapping wording).
    if let Some(pkg) = extract_after_verbs(&lower, &["remove ", "uninstall ", "delete package "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.remove".into(),
                slot_map(&[("package", pkg)]),
                0.9,
            ));
        }
    }

    if lower.contains("update the system")
        || lower == "update system"
        || lower == "system update"
        || lower.starts_with("update all")
    {
        return Some((
            "os.pkg.update".into(),
            slot_map(&[("package", "*")]),
            0.92,
        ));
    }
    if let Some(pkg) = extract_after_verbs(&lower, &["update ", "upgrade "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.update".into(),
                slot_map(&[("package", pkg)]),
                0.88,
            ));
        }
    }

    if let Some(pkg) = extract_after_verbs(&lower, &["install ", "get app ", "add package "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.install".into(),
                slot_map(&[("package", pkg)]),
                0.92,
            ));
        }
    }

    if lower.contains("shut down")
        || lower.contains("shutdown")
        || lower.contains("power off")
        || lower == "halt"
    {
        return Some(("os.sys.shutdown".into(), Map::new(), 0.95));
    }

    if lower.contains("restart") || lower.contains("reboot") {
        return Some(("os.sys.restart".into(), Map::new(), 0.95));
    }

    if lower.contains("receiver mode") && (lower.contains("leave") || lower.contains("exit")) {
        return Some(("os.mesh.receiver_leave".into(), Map::new(), 0.9));
    }
    if lower.contains("receiver mode")
        || lower.contains("enter receiver")
        || lower.contains("go into receiver")
    {
        return Some(("os.mesh.receiver_enter".into(), Map::new(), 0.9));
    }

    if lower.contains("mesh") || lower.contains("fleet status") || lower.contains("on the mesh")
    {
        return Some(("os.mesh.status".into(), Map::new(), 0.85));
    }

    if lower.contains("connect to wifi")
        || lower.contains("connect to wi-fi")
        || lower.contains("connect to wi‑fi")
        || lower.contains("join wifi")
        || lower.contains("join wi-fi")
    {
        let ssid = extract_ssid(&raw, &lower).unwrap_or_else(|| "HomeNet".into());
        return Some((
            "os.net.wifi_connect".into(),
            slot_map(&[("ssid", ssid)]),
            0.9,
        ));
    }

    if lower.contains("list wifi")
        || lower.contains("list wi-fi")
        || lower.contains("wifi networks")
        || lower.contains("wi-fi networks")
        || lower.contains("scan wifi")
    {
        return Some(("os.net.wifi_list".into(), Map::new(), 0.9));
    }

    if lower.contains("network status")
        || lower.contains("net status")
        || (lower.contains("network") && lower.contains("status"))
    {
        return Some(("os.net.status".into(), Map::new(), 0.88));
    }

    if lower.contains("open settings")
        || lower.contains("open setting")
        || lower.starts_with("settings")
    {
        let panel = if lower.contains("wifi") || lower.contains("wi-fi") || lower.contains("wi‑fi")
        {
            "wifi"
        } else if lower.contains("network") {
            "network"
        } else if lower.contains("display") {
            "display"
        } else {
            ""
        };
        let mut slots = Map::new();
        if !panel.is_empty() {
            slots.insert("panel".into(), Value::String(panel.into()));
        }
        return Some(("os.settings.open".into(), slots, 0.9));
    }

    if lower.contains("what apps")
        || lower.contains("list apps")
        || lower.contains("installed apps")
        || lower.contains("apps do i have")
    {
        return Some(("os.apps.list".into(), Map::new(), 0.88));
    }

    if lower.contains("disk space")
        || lower.contains("system status")
        || lower.contains("sys status")
        || lower == "status"
        || (lower.contains("disk") && lower.contains("status"))
        || lower.contains("uptime")
        || lower.contains("how much memory")
    {
        return Some(("os.sys.status".into(), Map::new(), 0.9));
    }

    None
}

fn slot_map(pairs: &[(&str, impl AsRef<str>)]) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).into(), Value::String(v.as_ref().to_string()));
    }
    m
}

fn extract_after_verbs(lower: &str, verbs: &[&str]) -> Option<String> {
    for v in verbs {
        if let Some(idx) = lower.find(v) {
            let rest = lower[idx + v.len()..].trim();
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '*')
                .to_string();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

fn looks_like_package(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 64
        && !matches!(
            s,
            "the" | "a" | "an" | "my" | "this" | "that" | "system" | "all"
        )
}

fn extract_ssid(raw: &str, lower: &str) -> Option<String> {
    // Prefer quoted SSID from original ask.
    if let Some(start) = raw.find('"') {
        if let Some(end) = raw[start + 1..].find('"') {
            let s = raw[start + 1..start + 1 + end].trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    for marker in ["wi-fi ", "wifi ", "wi‑fi ", "network "] {
        if let Some(idx) = lower.rfind(marker) {
            let rest = raw[idx + marker.len()..].trim();
            let token = rest
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
                .trim_matches(|c: char| c == '.' || c == '?' || c == '!')
                .to_string();
            if !token.is_empty()
                && !token.eq_ignore_ascii_case("network")
                && !token.eq_ignore_ascii_case("networks")
            {
                return Some(token);
            }
        }
    }
    // "Connect to Wi-Fi HomeNet"
    if let Some(idx) = lower.find("connect to ") {
        let rest = raw[idx + "connect to ".len()..].trim();
        let cleaned = rest
            .trim_start_matches(|c: char| c.is_ascii_whitespace())
            .trim_start_matches("Wi-Fi ")
            .trim_start_matches("Wi‑Fi ")
            .trim_start_matches("wifi ")
            .trim_start_matches("WiFi ")
            .trim_matches(|c: char| c == '.' || c == '?' || c == '!')
            .trim()
            .to_string();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_has_fourteen_routines() {
        assert_eq!(store().seed_count(), 14);
    }

    #[test]
    fn classify_shutdown_and_install() {
        let s = store().classify("Shut down");
        assert_eq!(s["template_id"], "os.sys.shutdown");

        let i = store().classify("Install Firefox");
        assert_eq!(i["template_id"], "os.pkg.install");
        assert_eq!(i["slots"]["package"], "firefox");
    }

    #[test]
    fn lookup_hit_rebinding_slots() {
        let hit = store().lookup(
            "os.pkg.install",
            &json!({ "package": "vlc" }),
            Some("1"),
        );
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["source"], "distro");
        let steps = hit["plan"]["steps"].as_array().unwrap();
        assert_eq!(steps[0]["tool"], "os_pkg_install");
        assert_eq!(steps[0]["args"]["package"], "vlc");
        assert_eq!(steps[0]["confirm_required"], true);
    }

    #[test]
    fn lookup_miss_unknown_template() {
        let miss = store().lookup("os.fs.delete", &json!({}), None);
        assert_eq!(miss["status"], "MISS");
    }

    #[test]
    fn non_os_classify() {
        let v = store().classify("Explain quantum entanglement");
        assert_eq!(v["kind"], "non_os");
    }
}
