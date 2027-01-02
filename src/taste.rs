//! Taste tip logic for `clevos-music-taste`: file formats, batch planning, the hourly commit
//! limiter, and The Filter context/evaluation. Pure over a [`TasteStore`] so it unit-tests without
//! git; `handlers::mcp` supplies the git-backed store and does the commit.
//!
//! Files are flat `key: value` YAML written by this module and checked by the tip's
//! `hooks/server/validation.cs`. Songs are always `<repo>:<id>` refs (permanent track ids).

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_REVIEW_CHARS: usize = 4000;
pub const MAX_PLAYLIST_TRACKS: usize = 5000;
pub const MAX_BATCH_FEEDBACK: usize = 2000;
pub const MAX_BATCH_PLAYLISTS: usize = 100;
pub const MAX_FOLLOWS: usize = 50;
pub const MAX_RULES_CHARS: usize = 20_000;
pub const DEFAULT_MIN_COMMIT_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_USER: &str = "house";

/// Read access to the taste tip (git tip in production, a map in tests).
pub trait TasteStore {
    fn read(&self, path: &str) -> Option<String>;
    /// Names (not paths) of the direct children of `dir`.
    fn list(&self, dir: &str) -> Vec<String>;
}

// ------------------------------------------------------------------ validation helpers

/// Lowercase letters, digits, `-` and `_`; starts with a letter or digit.
pub fn valid_key(s: &str, max: usize) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    s.len() <= max
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `<repo>:<id>` with id >= 1.
pub fn parse_ref(s: &str) -> Option<(String, u64)> {
    let (repo, id) = s.split_once(':')?;
    if !valid_key(repo, 40) || id.is_empty() || id.len() > 15 || id.starts_with('0') {
        return None;
    }
    if !id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((repo.to_string(), id.parse().ok()?))
}

pub fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

pub fn unquote(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !raw.starts_with('"') {
        return None;
    }
    serde_json::from_str::<String>(raw).ok()
}

/// UTC `YYYY-MM-DDTHH:MM:SSZ` for unix seconds.
pub fn iso_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ------------------------------------------------------------------ paths

pub fn profile_path(user: &str) -> String {
    format!("data/users/{user}/profile.yaml")
}

pub fn playlist_path(user: &str, slug: &str) -> String {
    format!("data/users/{user}/playlists/{slug}.yaml")
}

pub fn feedback_dir(user: &str, repo: &str) -> String {
    format!("data/users/{user}/feedback/{repo}")
}

pub fn feedback_path(user: &str, repo: &str, id: u64) -> String {
    format!("{}/{id}.yaml", feedback_dir(user, repo))
}

// ------------------------------------------------------------------ flat yaml

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}:");
    text.lines()
        .find(|l| l.starts_with(&prefix))
        .map(|l| l[prefix.len()..].trim())
}

fn list_items(text: &str, key: &str) -> Vec<String> {
    let head = format!("{key}:");
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if !inside {
            if line == head {
                inside = true;
            }
            continue;
        }
        match line.strip_prefix("  - ") {
            Some(item) => out.push(item.trim().to_string()),
            None if line.is_empty() => {}
            None => break,
        }
    }
    out
}

// ------------------------------------------------------------------ feedback

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Feedback {
    pub repo: String,
    pub id: u64,
    pub thumb: Option<String>,
    pub stars: Option<u8>,
    pub review: Option<String>,
    pub updated: String,
}

impl Feedback {
    pub fn is_empty(&self) -> bool {
        self.thumb.is_none() && self.stars.is_none() && self.review.is_none()
    }

    pub fn to_yaml(&self) -> String {
        let mut out = format!("repo: {}\nid: {}\n", self.repo, self.id);
        if let Some(t) = &self.thumb {
            out.push_str(&format!("thumb: {t}\n"));
        }
        if let Some(s) = self.stars {
            out.push_str(&format!("stars: {s}\n"));
        }
        if let Some(r) = &self.review {
            out.push_str(&format!("review: {}\n", quote(r)));
        }
        out.push_str(&format!("updated: {}\n", quote(&self.updated)));
        out
    }

    pub fn parse(text: &str) -> Option<Feedback> {
        let repo = field(text, "repo")?.to_string();
        let id = field(text, "id")?.parse().ok()?;
        Some(Feedback {
            repo,
            id,
            thumb: field(text, "thumb").map(str::to_string),
            stars: field(text, "stars").and_then(|s| s.parse().ok()),
            review: field(text, "review").and_then(unquote),
            updated: field(text, "updated").and_then(unquote).unwrap_or_default(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ref": format!("{}:{}", self.repo, self.id),
            "thumb": self.thumb,
            "stars": self.stars,
            "review": self.review,
            "updated": self.updated,
        })
    }
}

/// Apply one `{ref, thumb?, stars?, review?}` entry. Absent key = keep; `null` = clear.
fn apply_feedback_entry(prev: Option<Feedback>, entry: &Value, now: &str) -> Result<Feedback> {
    let obj = entry
        .as_object()
        .ok_or_else(|| anyhow!("feedback entry must be an object"))?;
    let r = obj
        .get("ref")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("feedback entry needs ref (<repo>:<id>)"))?;
    let (repo, id) = parse_ref(r).ok_or_else(|| anyhow!("bad song ref {r:?}; expected <repo>:<id>"))?;
    let mut fb = prev.unwrap_or(Feedback {
        repo,
        id,
        ..Default::default()
    });
    if let Some(v) = obj.get("thumb") {
        fb.thumb = match v {
            Value::Null => None,
            Value::String(s) if s == "up" || s == "down" => Some(s.clone()),
            _ => bail!("{r}: thumb must be \"up\", \"down\" or null"),
        };
    }
    if let Some(v) = obj.get("stars") {
        fb.stars = match v {
            Value::Null => None,
            Value::Number(n) => match n.as_u64() {
                Some(s) if (1..=5).contains(&s) => Some(s as u8),
                _ => bail!("{r}: stars must be an integer 1..5 or null"),
            },
            _ => bail!("{r}: stars must be an integer 1..5 or null"),
        };
    }
    if let Some(v) = obj.get("review") {
        fb.review = match v {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if s.chars().count() <= MAX_REVIEW_CHARS => Some(s.clone()),
            Value::String(_) => bail!("{r}: review is longer than {MAX_REVIEW_CHARS} characters"),
            _ => bail!("{r}: review must be a string or null"),
        };
    }
    fb.updated = now.to_string();
    Ok(fb)
}

// ------------------------------------------------------------------ playlists

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Playlist {
    pub name: String,
    pub description: Option<String>,
    pub updated: String,
    pub tracks: Vec<String>,
}

impl Playlist {
    pub fn to_yaml(&self) -> String {
        let mut out = format!("name: {}\n", quote(&self.name));
        if let Some(d) = &self.description {
            out.push_str(&format!("description: {}\n", quote(d)));
        }
        out.push_str(&format!("updated: {}\ntracks:\n", quote(&self.updated)));
        for t in &self.tracks {
            out.push_str(&format!("  - {t}\n"));
        }
        out
    }

    pub fn parse(text: &str) -> Option<Playlist> {
        Some(Playlist {
            name: field(text, "name").and_then(unquote)?,
            description: field(text, "description").and_then(unquote),
            updated: field(text, "updated").and_then(unquote).unwrap_or_default(),
            tracks: list_items(text, "tracks"),
        })
    }
}

fn build_playlist(entry: &Value, now: &str) -> Result<(String, Playlist)> {
    let obj = entry
        .as_object()
        .ok_or_else(|| anyhow!("playlist must be an object"))?;
    let slug = obj
        .get("slug")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("playlist needs slug"))?;
    if !valid_key(slug, 64) {
        bail!("bad playlist slug {slug:?} (lowercase letters, digits, - and _)");
    }
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.chars().count() <= 400)
        .ok_or_else(|| anyhow!("playlist {slug}: name is required (max 400 chars)"))?;
    let description = match obj.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(d)) if d.trim().is_empty() => None,
        Some(Value::String(d)) if d.chars().count() <= 4000 => Some(d.clone()),
        Some(_) => bail!("playlist {slug}: description must be a string up to 4000 chars"),
    };
    let raw = obj
        .get("tracks")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("playlist {slug}: tracks must be an array of <repo>:<id> refs"))?;
    if raw.len() > MAX_PLAYLIST_TRACKS {
        bail!("playlist {slug}: more than {MAX_PLAYLIST_TRACKS} tracks");
    }
    let mut tracks = Vec::with_capacity(raw.len());
    for t in raw {
        let r = t.as_str().unwrap_or_default();
        if parse_ref(r).is_none() {
            bail!("playlist {slug}: bad track ref {t}; expected <repo>:<id>");
        }
        tracks.push(r.to_string());
    }
    Ok((
        slug.to_string(),
        Playlist {
            name: name.to_string(),
            description,
            updated: now.to_string(),
            tracks,
        },
    ))
}

// ------------------------------------------------------------------ profile

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub user: String,
    pub display_name: Option<String>,
    pub filter_enabled: bool,
    pub filter_preset: String,
    pub follows: Vec<String>,
    /// Per followed user weight (default 1). Stored as `  - user=weight` list lines.
    pub weights: Vec<(String, f64)>,
    /// Minimum net score a candidate needs to be kept by the presets (default 1).
    pub threshold: f64,
    pub rules: Option<String>,
    pub updated: Option<String>,
}

pub const MAX_WEIGHT: f64 = 100.0;
pub const MAX_THRESHOLD: f64 = 1000.0;

/// Render a bounded non-negative number as plain digits with up to 3 decimals (never exponent form).
pub fn fmt_num(n: f64) -> String {
    let r = (n * 1000.0).round() / 1000.0;
    format!("{r}")
}

fn parse_num(s: &str, max: f64) -> Option<f64> {
    let t = s.trim();
    let ok = !t.is_empty()
        && t.len() <= 9
        && t.chars().all(|c| c.is_ascii_digit() || c == '.')
        && t.matches('.').count() <= 1
        && !t.starts_with('.')
        && !t.ends_with('.');
    if !ok {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0 && *v <= max)
}

impl Profile {
    pub fn new(user: &str) -> Profile {
        Profile {
            user: user.to_string(),
            display_name: None,
            filter_enabled: false,
            filter_preset: "condense-inclusive".into(),
            follows: vec![],
            weights: vec![],
            threshold: 1.0,
            rules: None,
            updated: None,
        }
    }

    pub fn weight_of(&self, user: &str) -> f64 {
        self.weights
            .iter()
            .find(|(u, _)| u == user)
            .map(|(_, w)| *w)
            .unwrap_or(1.0)
    }

    pub fn to_yaml(&self) -> String {
        let mut out = format!("user: {}\n", self.user);
        if let Some(d) = &self.display_name {
            out.push_str(&format!("display_name: {}\n", quote(d)));
        }
        out.push_str(&format!(
            "filter_enabled: {}\nfilter_preset: {}\n",
            self.filter_enabled, self.filter_preset
        ));
        if (self.threshold - 1.0).abs() > f64::EPSILON {
            out.push_str(&format!("filter_threshold: {}\n", fmt_num(self.threshold)));
        }
        if let Some(r) = &self.rules {
            out.push_str(&format!("filter_rules: {}\n", quote(r)));
        }
        if !self.follows.is_empty() {
            out.push_str("filter_follows:\n");
            for f in &self.follows {
                out.push_str(&format!("  - {f}\n"));
            }
        }
        if !self.weights.is_empty() {
            out.push_str("filter_weights:\n");
            for (u, w) in &self.weights {
                out.push_str(&format!("  - {u}={}\n", fmt_num(*w)));
            }
        }
        if let Some(u) = &self.updated {
            out.push_str(&format!("updated: {}\n", quote(u)));
        }
        out
    }

    pub fn parse(user: &str, text: &str) -> Profile {
        let mut p = Profile::new(user);
        p.display_name = field(text, "display_name").and_then(unquote);
        p.filter_enabled = field(text, "filter_enabled") == Some("true");
        if let Some(pre) = field(text, "filter_preset") {
            if valid_key(pre, 64) {
                p.filter_preset = pre.to_string();
            }
        }
        p.rules = field(text, "filter_rules").and_then(unquote);
        p.follows = list_items(text, "filter_follows");
        p.weights = list_items(text, "filter_weights")
            .iter()
            .filter_map(|i| {
                let (u, w) = i.split_once('=')?;
                Some((u.to_string(), parse_num(w, MAX_WEIGHT)?))
            })
            .collect();
        if let Some(t) = field(text, "filter_threshold").and_then(|t| parse_num(t, MAX_THRESHOLD)) {
            p.threshold = t;
        }
        p.updated = field(text, "updated").and_then(unquote);
        p
    }

    pub fn to_json(&self) -> Value {
        json!({
            "user": self.user,
            "display_name": self.display_name,
            "enabled": self.filter_enabled,
            "preset": self.filter_preset,
            "follows": self.follows,
            "weights": self.weights.iter().map(|(u, w)| (u.clone(), json!(w))).collect::<Map<String, Value>>(),
            "threshold": self.threshold,
            "rules": self.rules,
            "updated": self.updated,
        })
    }
}

fn apply_profile_update(mut p: Profile, upd: &Value, now: &str) -> Result<Profile> {
    let obj = upd
        .as_object()
        .ok_or_else(|| anyhow!("profile must be an object"))?;
    if let Some(v) = obj.get("display_name") {
        p.display_name = match v {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if s.chars().count() <= 80 => Some(s.clone()),
            _ => bail!("display_name must be a string up to 80 chars"),
        };
    }
    if let Some(v) = obj.get("enabled") {
        p.filter_enabled = v
            .as_bool()
            .ok_or_else(|| anyhow!("enabled must be true or false"))?;
    }
    if let Some(v) = obj.get("preset") {
        let s = v.as_str().unwrap_or_default();
        if !valid_key(s, 64) {
            bail!("preset must be a preset name (lowercase letters, digits, - and _)");
        }
        p.filter_preset = s.to_string();
    }
    if let Some(v) = obj.get("rules") {
        p.rules = match v {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if s.chars().count() <= MAX_RULES_CHARS => Some(s.clone()),
            _ => bail!("rules must be CleverScript source up to {MAX_RULES_CHARS} chars"),
        };
    }
    if let Some(v) = obj.get("follows") {
        let arr = v
            .as_array()
            .ok_or_else(|| anyhow!("follows must be an array of user keys"))?;
        if arr.len() > MAX_FOLLOWS {
            bail!("follows is limited to {MAX_FOLLOWS} users");
        }
        let mut out: Vec<String> = Vec::new();
        for f in arr {
            let u = f.as_str().unwrap_or_default();
            if !valid_key(u, 40) {
                bail!("bad followed user {f}");
            }
            if u == p.user {
                bail!("a user cannot follow themselves");
            }
            if !out.iter().any(|x| x == u) {
                out.push(u.to_string());
            }
        }
        p.follows = out;
    }
    if let Some(v) = obj.get("threshold") {
        let t = v
            .as_f64()
            .filter(|t| t.is_finite() && *t >= 0.0 && *t <= MAX_THRESHOLD)
            .ok_or_else(|| anyhow!("threshold must be a number from 0 to {MAX_THRESHOLD}"))?;
        p.threshold = (t * 1000.0).round() / 1000.0;
    }
    if let Some(v) = obj.get("weights") {
        let m = v
            .as_object()
            .ok_or_else(|| anyhow!("weights must be an object {{ user: number }}"))?;
        if m.len() > MAX_FOLLOWS {
            bail!("weights is limited to {MAX_FOLLOWS} users");
        }
        let mut out: Vec<(String, f64)> = Vec::new();
        for (u, w) in m {
            if !valid_key(u, 40) {
                bail!("bad weighted user {u:?}");
            }
            let w = w
                .as_f64()
                .filter(|w| w.is_finite() && *w >= 0.0 && *w <= MAX_WEIGHT)
                .ok_or_else(|| anyhow!("weight for {u} must be a number from 0 to {MAX_WEIGHT}"))?;
            out.push((u.clone(), (w * 1000.0).round() / 1000.0));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        p.weights = out;
    }
    p.updated = Some(now.to_string());
    Ok(p)
}

// ------------------------------------------------------------------ batch planning

/// A planned commit: `(path, Some(content) | None = delete)` plus a commit message.
#[derive(Debug, Default)]
pub struct Plan {
    pub changes: Vec<(String, Option<String>)>,
    pub message: String,
    pub feedback_written: usize,
    pub feedback_cleared: usize,
    pub playlists_saved: usize,
    pub playlists_deleted: usize,
    pub profile_updated: bool,
}

/// Normalize a per-op tool call to batch_update arguments.
pub fn normalize_op(op: &str, args: &Value) -> Result<Value> {
    Ok(match op {
        "set_feedback" => json!({ "feedback": [args] }),
        "batch_feedback" => {
            let entries = args
                .get("entries")
                .cloned()
                .ok_or_else(|| anyhow!("entries is required"))?;
            json!({ "feedback": entries })
        }
        "save_playlist" => json!({ "playlists": [args] }),
        "delete_playlist" => {
            let slug = args
                .get("slug")
                .cloned()
                .ok_or_else(|| anyhow!("slug is required"))?;
            json!({ "removePlaylists": [slug] })
        }
        "set_filter_profile" => json!({ "profile": args }),
        "batch_update" => args.clone(),
        other => bail!("unknown taste write op: {other}"),
    })
}

/// Verify the ratings-only shape before a batch is queued or processed by a signer.
pub fn validate_queued_feedback(entries: &Value) -> Result<()> {
    let entries = entries.as_array().filter(|entries| !entries.is_empty())
        .ok_or_else(|| anyhow!("a ratings batch must contain entries"))?;
    if entries.iter().any(|entry| !entry.as_object().is_some_and(|fields| {
        fields.keys().all(|key| matches!(key.as_str(), "ref" | "thumb" | "stars" | "review"))
            && fields.keys().any(|key| matches!(key.as_str(), "thumb" | "stars" | "review"))
    })) {
        bail!("invalid rating fields");
    }
    if serde_json::to_vec(entries)?.len() > 256 * 1024 {
        bail!("ratings batch exceeds 256 KiB");
    }
    Ok(())
}

/// A queued rating can have become a no-op by the time it reaches the signer.
pub fn plan_queued_feedback(
    user: &str, entries: &Value, store: &dyn TasteStore, now_unix: u64,
) -> Result<Plan> {
    plan_update_inner(user, &json!({ "feedback": entries }), store, now_unix, true)
}

/// Turn batch_update arguments into file changes against the current tip.
pub fn plan_update(user: &str, update: &Value, store: &dyn TasteStore, now_unix: u64) -> Result<Plan> {
    plan_update_inner(user, update, store, now_unix, false)
}

fn plan_update_inner(
    user: &str, update: &Value, store: &dyn TasteStore, now_unix: u64, allow_noop: bool,
) -> Result<Plan> {
    if !valid_key(user, 40) {
        bail!("bad user key {user:?}");
    }
    let now = iso_utc(now_unix);
    let mut plan = Plan::default();
    let mut order: Vec<String> = Vec::new();
    let mut staged: BTreeMap<String, Option<String>> = BTreeMap::new();

    if let Some(v) = update.get("feedback") {
        let entries = v
            .as_array()
            .ok_or_else(|| anyhow!("feedback must be an array"))?;
        if entries.len() > MAX_BATCH_FEEDBACK {
            bail!("at most {MAX_BATCH_FEEDBACK} feedback entries per batch");
        }
        for e in entries {
            let r = e.get("ref").and_then(|x| x.as_str()).unwrap_or_default();
            let (repo, id) = parse_ref(r).ok_or_else(|| anyhow!("bad song ref {r:?}; expected <repo>:<id>"))?;
            let path = feedback_path(user, &repo, id);
            // Later entries for the same ref in one batch build on the earlier one.
            let current = match staged.get(&path) {
                Some(Some(text)) => Feedback::parse(text),
                Some(None) => None,
                None => store.read(&path).and_then(|t| Feedback::parse(&t)),
            };
            let fb = apply_feedback_entry(current, e, &now)?;
            if !staged.contains_key(&path) {
                order.push(path.clone());
            }
            staged.insert(path, if fb.is_empty() { None } else { Some(fb.to_yaml()) });
        }
        // Count after de-duplicating per path.
        for path in &order {
            if path.contains("/feedback/") {
                match staged.get(path) {
                    Some(Some(_)) => plan.feedback_written += 1,
                    _ => plan.feedback_cleared += 1,
                }
            }
        }
    }

    if let Some(v) = update.get("playlists") {
        let arr = v
            .as_array()
            .ok_or_else(|| anyhow!("playlists must be an array"))?;
        if arr.len() > MAX_BATCH_PLAYLISTS {
            bail!("at most {MAX_BATCH_PLAYLISTS} playlists per batch");
        }
        for e in arr {
            let (slug, pl) = build_playlist(e, &now)?;
            let path = playlist_path(user, &slug);
            if !staged.contains_key(&path) {
                order.push(path.clone());
            }
            staged.insert(path, Some(pl.to_yaml()));
            plan.playlists_saved += 1;
        }
    }
    if let Some(v) = update.get("removePlaylists") {
        let arr = v
            .as_array()
            .ok_or_else(|| anyhow!("removePlaylists must be an array of slugs"))?;
        for s in arr {
            let slug = s.as_str().unwrap_or_default();
            if !valid_key(slug, 64) {
                bail!("bad playlist slug {s}");
            }
            let path = playlist_path(user, slug);
            if !staged.contains_key(&path) {
                order.push(path.clone());
            }
            staged.insert(path, None);
            plan.playlists_deleted += 1;
        }
    }
    if let Some(v) = update.get("profile") {
        let path = profile_path(user);
        let prev = store
            .read(&path)
            .map(|t| Profile::parse(user, &t))
            .unwrap_or_else(|| Profile::new(user));
        let next = apply_profile_update(prev, v, &now)?;
        if !staged.contains_key(&path) {
            order.push(path.clone());
        }
        staged.insert(path, Some(next.to_yaml()));
        plan.profile_updated = true;
    }

    // Drop no-ops so the commit only carries real changes (and a no-op batch costs nothing).
    for path in order {
        let new = staged.remove(&path).unwrap_or(None);
        let old = store.read(&path);
        match (&old, &new) {
            (None, None) => continue,
            (Some(o), Some(n)) if strip_updated(o) == strip_updated(n) => continue,
            _ => {}
        }
        plan.changes.push((path, new));
    }
    if plan.changes.is_empty() && !allow_noop {
        bail!("nothing to change: the tip already has these values");
    }
    // Recount from the surviving changes so the message is accurate.
    let (mut fb_set, mut fb_clear, mut pl_set, mut pl_del, mut prof) = (0, 0, 0, 0, false);
    for (path, content) in &plan.changes {
        if path.contains("/feedback/") {
            if content.is_some() { fb_set += 1 } else { fb_clear += 1 }
        } else if path.contains("/playlists/") {
            if content.is_some() { pl_set += 1 } else { pl_del += 1 }
        } else {
            prof = true;
        }
    }
    plan.feedback_written = fb_set;
    plan.feedback_cleared = fb_clear;
    plan.playlists_saved = pl_set;
    plan.playlists_deleted = pl_del;
    plan.profile_updated = prof;
    let mut parts: Vec<String> = vec![];
    if fb_set + fb_clear > 0 {
        parts.push(format!("{} feedback", fb_set + fb_clear));
    }
    if pl_set > 0 {
        parts.push(format!("{pl_set} playlist(s) saved"));
    }
    if pl_del > 0 {
        parts.push(format!("{pl_del} playlist(s) removed"));
    }
    if prof {
        parts.push("profile".into());
    }
    plan.message = format!("feat(taste): {user}: {}", parts.join(", "));
    Ok(plan)
}

/// Compare file bodies ignoring the `updated:` stamp.
fn strip_updated(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with("updated:"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------ hourly limiter

/// One accepted taste commit per (repo, user) per interval. The gateway is the only committer, so
/// a process-wide mutex serializes plan -> limiter check -> commit -> record.
pub static TASTE_WRITE_LOCK: Mutex<()> = Mutex::new(());

pub struct CommitLimiter {
    path: PathBuf,
    min_interval_secs: u64,
}

impl CommitLimiter {
    pub fn new(path: PathBuf, min_interval_secs: u64) -> Self {
        Self {
            path,
            min_interval_secs,
        }
    }

    /// State lives next to the bare repos; interval from `RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS`.
    pub fn for_repos_root(root: &Path) -> Self {
        let secs = std::env::var("RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_MIN_COMMIT_INTERVAL_SECS);
        Self::new(root.join(".taste-commits.json"), secs)
    }

    pub fn min_interval_secs(&self) -> u64 {
        self.min_interval_secs
    }

    fn load(&self) -> Map<String, Value> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// `Ok(())` when a commit is allowed now; `Err(retry_after_secs)` otherwise.
    pub fn check(&self, repo: &str, user: &str, now: u64) -> std::result::Result<(), u64> {
        let state = self.load();
        let last = state
            .get(&format!("{repo}:{user}"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let next_ok = last.saturating_add(self.min_interval_secs);
        if last > 0 && now < next_ok {
            Err(next_ok - now)
        } else {
            Ok(())
        }
    }

    pub fn record(&self, repo: &str, user: &str, now: u64) -> std::io::Result<()> {
        let mut state = self.load();
        state.insert(format!("{repo}:{user}"), json!(now));
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(state))?)?;
        std::fs::rename(tmp, &self.path)
    }
}

// ------------------------------------------------------------------ reads

pub fn playlist_revision(text: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text))
}

pub fn list_playlists(store: &dyn TasteStore, user: &str) -> Value {
    let dir = format!("data/users/{user}/playlists");
    let mut out = vec![];
    for name in store.list(&dir) {
        let Some(slug) = name.strip_suffix(".yaml") else {
            continue;
        };
        if let Some((text, playlist)) = store.read(&format!("{dir}/{name}"))
            .and_then(|text| Playlist::parse(&text).map(|playlist| (text, playlist)))
        {
            let pl = playlist;
            out.push(json!({
                "revision": playlist_revision(text.as_bytes()),
                "slug": slug,
                "name": pl.name,
                "description": pl.description,
                "updated": pl.updated,
                "tracks": pl.tracks,
            }));
        }
    }
    json!({ "user": user, "playlists": out })
}

pub fn list_feedback(store: &dyn TasteStore, user: &str, repo: &str, limit: usize) -> Value {
    let dir = feedback_dir(user, repo);
    let mut out = vec![];
    for name in store.list(&dir) {
        if out.len() >= limit {
            break;
        }
        if !name.ends_with(".yaml") {
            continue;
        }
        if let Some(fb) = store.read(&format!("{dir}/{name}")).and_then(|t| Feedback::parse(&t)) {
            out.push(fb.to_json());
        }
    }
    out.sort_by_key(|v| {
        v["ref"]
            .as_str()
            .and_then(parse_ref)
            .map(|(_, id)| id)
            .unwrap_or(0)
    });
    json!({ "user": user, "repo": repo, "feedback": out, "truncated": out.len() >= limit })
}

pub fn read_profile(store: &dyn TasteStore, user: &str) -> Profile {
    store
        .read(&profile_path(user))
        .map(|t| Profile::parse(user, &t))
        .unwrap_or_else(|| Profile::new(user))
}

// ------------------------------------------------------------------ The Filter

/// Thresholds that turn raw feedback into likes/dislikes. A thumb always wins over stars.
#[derive(Debug, Clone, Copy)]
pub struct FilterOptions {
    pub like_stars: u8,
    pub dislike_stars: u8,
    /// Overrides the profile's `filter_threshold` for this call.
    pub threshold: Option<f64>,
}

impl Default for FilterOptions {
    fn default() -> Self {
        Self {
            like_stars: 4,
            dislike_stars: 2,
            threshold: None,
        }
    }
}

pub fn classify(fb: &Feedback, o: FilterOptions) -> Option<bool> {
    match fb.thumb.as_deref() {
        Some("up") => return Some(true),
        Some("down") => return Some(false),
        _ => {}
    }
    match fb.stars {
        Some(s) if s >= o.like_stars => Some(true),
        Some(s) if s <= o.dislike_stars => Some(false),
        _ => None,
    }
}

fn opinion_maps(
    store: &dyn TasteStore,
    user: &str,
    candidates: &[String],
    include_pool: bool,
    o: FilterOptions,
) -> (Map<String, Value>, Map<String, Value>, Vec<String>) {
    let mut likes = Map::new();
    let mut dislikes = Map::new();
    let mut pool: Vec<String> = vec![];
    let mut take = |fb: &Feedback, in_pool: bool| {
        let r = format!("{}:{}", fb.repo, fb.id);
        match classify(fb, o) {
            Some(true) => {
                likes.insert(r.clone(), Value::Bool(true));
                if in_pool {
                    pool.push(r);
                }
            }
            Some(false) => {
                dislikes.insert(r, Value::Bool(true));
            }
            None => {}
        }
    };
    if include_pool {
        // Every repo the user has feedback for.
        let root = format!("data/users/{user}/feedback");
        for repo in store.list(&root) {
            let mut rows: Vec<Feedback> = store
                .list(&format!("{root}/{repo}"))
                .into_iter()
                .filter(|n| n.ends_with(".yaml"))
                .filter_map(|n| store.read(&format!("{root}/{repo}/{n}")))
                .filter_map(|t| Feedback::parse(&t))
                .collect();
            rows.sort_by_key(|f| f.id);
            for fb in &rows {
                take(fb, true);
            }
        }
    } else {
        for c in candidates {
            if let Some((repo, id)) = parse_ref(c) {
                if let Some(fb) = store.read(&feedback_path(user, &repo, id)).and_then(|t| Feedback::parse(&t)) {
                    take(&fb, false);
                }
            }
        }
    }
    (likes, dislikes, pool)
}

/// The context object every Filter rule receives (see `filter/README.md` in the taste tip).
pub fn build_filter_context(
    store: &dyn TasteStore,
    user: &str,
    candidates: &[String],
    include_pool: bool,
    o: FilterOptions,
) -> Result<Value> {
    if candidates.len() > MAX_PLAYLIST_TRACKS {
        bail!("at most {MAX_PLAYLIST_TRACKS} candidates");
    }
    for c in candidates {
        if parse_ref(c).is_none() {
            bail!("bad candidate ref {c:?}; expected <repo>:<id>");
        }
    }
    let profile = read_profile(store, user);
    let (own_likes, own_dislikes, _) = opinion_maps(store, user, candidates, include_pool, o);
    let mut follows = vec![];
    for f in &profile.follows {
        let (likes, dislikes, pool) = opinion_maps(store, f, candidates, include_pool, o);
        follows.push(json!({
            "user": f,
            "weight": profile.weight_of(f),
            "likes": likes,
            "dislikes": dislikes,
            "pool": pool,
        }));
    }
    Ok(json!({
        "user": user,
        "candidates": candidates,
        "own": { "likes": own_likes, "dislikes": own_dislikes },
        "follows": follows,
        "options": {
            "likeStars": o.like_stars,
            "dislikeStars": o.dislike_stars,
            "threshold": o.threshold.unwrap_or(profile.threshold),
        },
    }))
}

/// Run Filter rules (CleverScript default export) over a context built by [`build_filter_context`].
pub fn run_filter_rules(source: &str, ctx: &Value) -> Result<Value> {
    let out = crate::git::clever_hooks::run_clever_hook(
        source,
        ctx,
        PathBuf::from("/nonexistent/filter.git"),
        "main".into(),
        false,
    )?;
    if !out.get("kept").map(|k| k.is_array()).unwrap_or(false) {
        bail!("filter rules must return {{ kept: [{{ ref, why }}], dropped: [...] }}");
    }
    Ok(out)
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    pub(crate) struct MemStore(pub HashMap<String, String>);

    impl TasteStore for MemStore {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn list(&self, dir: &str) -> Vec<String> {
            let prefix = format!("{dir}/");
            let mut out: Vec<String> = self
                .0
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .map(|rest| rest.split('/').next().unwrap_or("").to_string())
                .collect();
            out.sort();
            out.dedup();
            out
        }
    }

    #[test]
    fn refs_and_keys() {
        assert_eq!(parse_ref("clevos-music:42"), Some(("clevos-music".into(), 42)));
        for bad in ["", "x", "a:0", "a:01", "A:1", "a:1x", "a:b", "a:1:2", ":1", "a:-1"] {
            assert!(parse_ref(bad).is_none(), "{bad}");
        }
        assert!(valid_key("house", 40) && valid_key("a_b-c9", 40));
        assert!(!valid_key("", 40) && !valid_key("-a", 40) && !valid_key("Ab", 40) && !valid_key("a b", 40));
    }

    #[test]
    fn iso_utc_known_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_781_440_800), "2026-06-14T12:40:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn feedback_roundtrip_with_tricky_review() {
        let fb = Feedback {
            repo: "clevos-music".into(),
            id: 7,
            thumb: Some("up".into()),
            stars: Some(5),
            review: Some("line one\nsays \"hi\" \\ done: yes".into()),
            updated: "2026-12-14T08:00:00Z".into(),
        };
        let text = fb.to_yaml();
        assert_eq!(text.lines().filter(|l| l.starts_with("review:")).count(), 1);
        assert_eq!(Feedback::parse(&text).unwrap(), fb);
    }

    #[test]
    fn set_feedback_merges_and_clears() {
        let mut store = MemStore::default();
        let p = plan_update(
            "house",
            &normalize_op("set_feedback", &json!({"ref": "clevos-music:9", "thumb": "up", "stars": 4})).unwrap(),
            &store,
            1_800_000_000,
        )
        .unwrap();
        assert_eq!(p.changes.len(), 1);
        assert_eq!(p.changes[0].0, "data/users/house/feedback/clevos-music/9.yaml");
        let body = p.changes[0].1.clone().unwrap();
        store.0.insert(p.changes[0].0.clone(), body);

        // Review added later keeps thumb and stars.
        let p2 = plan_update(
            "house",
            &normalize_op("set_feedback", &json!({"ref": "clevos-music:9", "review": "great"})).unwrap(),
            &store,
            1_800_000_100,
        )
        .unwrap();
        let fb = Feedback::parse(p2.changes[0].1.as_ref().unwrap()).unwrap();
        assert_eq!((fb.thumb.as_deref(), fb.stars, fb.review.as_deref()), (Some("up"), Some(4), Some("great")));
        store.0.insert(p2.changes[0].0.clone(), p2.changes[0].1.clone().unwrap());

        // Clearing everything deletes the file.
        let p3 = plan_update(
            "house",
            &normalize_op(
                "set_feedback",
                &json!({"ref": "clevos-music:9", "thumb": null, "stars": null, "review": null}),
            )
            .unwrap(),
            &store,
            1_800_000_200,
        )
        .unwrap();
        assert_eq!(p3.changes[0].1, None);
        assert_eq!(p3.feedback_cleared, 1);
    }

    #[test]
    fn identical_values_are_a_no_op() {
        let mut store = MemStore::default();
        let args = json!({"entries": [{"ref": "clevos-music:1", "thumb": "down"}]});
        let p = plan_update("house", &normalize_op("batch_feedback", &args).unwrap(), &store, 1_800_000_000).unwrap();
        store.0.insert(p.changes[0].0.clone(), p.changes[0].1.clone().unwrap());
        let again = plan_update("house", &normalize_op("batch_feedback", &args).unwrap(), &store, 1_800_009_999);
        assert!(again.unwrap_err().to_string().contains("nothing to change"));
    }

    #[test]
    fn batch_collapses_repeat_refs_and_counts() {
        let store = MemStore::default();
        let args = json!({"entries": [
            {"ref": "clevos-music:1", "thumb": "up"},
            {"ref": "clevos-music:1", "stars": 5},
            {"ref": "clevos-ocremix:776", "thumb": "down"},
        ]});
        let p = plan_update("house", &normalize_op("batch_feedback", &args).unwrap(), &store, 1_800_000_000).unwrap();
        assert_eq!(p.changes.len(), 2);
        let fb = Feedback::parse(p.changes[0].1.as_ref().unwrap()).unwrap();
        assert_eq!((fb.thumb.as_deref(), fb.stars), (Some("up"), Some(5)));
        assert_eq!(p.message, "feat(taste): house: 2 feedback");
    }

    #[test]
    fn rejects_bad_feedback() {
        let store = MemStore::default();
        for bad in [
            json!({"ref": "nope", "thumb": "up"}),
            json!({"ref": "clevos-music:1", "thumb": "sideways"}),
            json!({"ref": "clevos-music:1", "stars": 6}),
            json!({"ref": "clevos-music:1", "stars": 0}),
            json!({"ref": "clevos-music:1", "stars": "5"}),
            json!({"ref": "clevos-music:1", "review": 5}),
        ] {
            assert!(
                plan_update("house", &normalize_op("set_feedback", &bad).unwrap(), &store, 1).is_err(),
                "{bad}"
            );
        }
        let long = "x".repeat(MAX_REVIEW_CHARS + 1);
        assert!(plan_update(
            "house",
            &normalize_op("set_feedback", &json!({"ref": "clevos-music:1", "review": long})).unwrap(),
            &store,
            1
        )
        .is_err());
        assert!(plan_update("Bad User", &json!({"feedback": []}), &store, 1).is_err());
    }

    #[test]
    fn playlists_save_and_delete() {
        let mut store = MemStore::default();
        let args = json!({"slug": "late-night", "name": "Late night", "description": "calm", "tracks": ["clevos-music:1", "clevos-ocremix:776"]});
        let p = plan_update("house", &normalize_op("save_playlist", &args).unwrap(), &store, 1_800_000_000).unwrap();
        assert_eq!(p.changes[0].0, "data/users/house/playlists/late-night.yaml");
        let text = p.changes[0].1.clone().unwrap();
        assert!(text.contains("  - clevos-ocremix:776\n"));
        let parsed = Playlist::parse(&text).unwrap();
        assert_eq!(parsed.tracks.len(), 2);
        store.0.insert(p.changes[0].0.clone(), text);
        let listed = list_playlists(&store, "house");
        assert_eq!(listed["playlists"][0]["slug"], "late-night");

        let del = plan_update("house", &normalize_op("delete_playlist", &json!({"slug": "late-night"})).unwrap(), &store, 2).unwrap();
        assert_eq!(del.changes[0].1, None);
        // Deleting a playlist that does not exist is a no-op.
        assert!(plan_update("house", &normalize_op("delete_playlist", &json!({"slug": "ghost"})).unwrap(), &store, 2).is_err());
        // Bad refs and slugs.
        for bad in [
            json!({"slug": "Bad Slug", "name": "x", "tracks": []}),
            json!({"slug": "ok", "name": "", "tracks": []}),
            json!({"slug": "ok", "name": "n", "tracks": ["clevos-music:0"]}),
            json!({"slug": "ok", "name": "n", "tracks": "clevos-music:1"}),
        ] {
            assert!(plan_update("house", &normalize_op("save_playlist", &bad).unwrap(), &store, 1).is_err(), "{bad}");
        }
    }

    #[test]
    fn profile_updates_validate_follows() {
        let store = MemStore::default();
        let ok = plan_update(
            "house",
            &normalize_op("set_filter_profile", &json!({"enabled": true, "follows": ["alice", "bob", "alice"], "preset": "condense-exclusive"})).unwrap(),
            &store,
            1_800_000_000,
        )
        .unwrap();
        let prof = Profile::parse("house", ok.changes[0].1.as_ref().unwrap());
        assert!(prof.filter_enabled);
        assert_eq!(prof.follows, vec!["alice", "bob"]);
        assert_eq!(prof.filter_preset, "condense-exclusive");
        for bad in [json!({"follows": ["house"]}), json!({"follows": ["Bad Name"]}), json!({"enabled": "yes"}), json!({"preset": "No Good"})] {
            assert!(plan_update("house", &normalize_op("set_filter_profile", &bad).unwrap(), &store, 1).is_err(), "{bad}");
        }
    }

    #[test]
    fn profile_weights_and_threshold_round_trip_and_validate() {
        let store = MemStore::default();
        let upd = json!({"follows": ["alice", "bob"], "weights": {"bob": 0.5, "alice": 2}, "threshold": 1.5});
        let plan = plan_update("house", &normalize_op("set_filter_profile", &upd).unwrap(), &store, 1_800_000_000).unwrap();
        let text = plan.changes[0].1.clone().unwrap();
        assert!(text.contains("filter_threshold: 1.5\n") && text.contains("  - bob=0.5\n"), "{text}");
        let prof = Profile::parse("house", &text);
        assert_eq!(prof.threshold, 1.5);
        assert_eq!(prof.weight_of("alice"), 2.0);
        assert_eq!(prof.weight_of("bob"), 0.5);
        assert_eq!(prof.weight_of("nobody"), 1.0);
        for bad in [
            json!({"threshold": -1}),
            json!({"threshold": 5000}),
            json!({"weights": {"bob": 101}}),
            json!({"weights": {"Bad Name": 1}}),
            json!({"weights": [1]}),
            json!({"weights": {"bob": "heavy"}}),
        ] {
            assert!(plan_update("house", &normalize_op("set_filter_profile", &bad).unwrap(), &store, 1).is_err(), "{bad}");
        }
        // The tip's hook accepts what we write.
        if let Some(src) = hook_source() {
            let out = run_hook(&src, &[("data/users/house/profile.yaml".into(), text.clone())]);
            assert!(out.is_null() || out.get("reject").is_none(), "{out}");
        }
    }

    // ---- presets (clevos-music-taste/filter/presets/*.cs) over a small three-user world.

    fn preset(name: &str) -> Option<String> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../clevos-music-taste/filter/presets/{name}.cs"));
        std::fs::read_to_string(p).ok()
    }

    fn world() -> MemStore {
        let mut store = MemStore::default();
        let mut fb = |user: &str, id: u64, thumb: Option<&str>, stars: Option<u8>| {
            let f = Feedback { repo: "m".into(), id, thumb: thumb.map(str::to_string), stars, updated: "2026-12-14T00:00:00Z".into(), ..Default::default() };
            store.0.insert(feedback_path(user, "m", id), f.to_yaml());
        };
        // house: likes 1 (5 stars), dislikes 2 (thumb down)
        fb("house", 1, None, Some(5));
        fb("house", 2, Some("down"), None);
        // alice (weight 1): likes 3 and 4, dislikes 5
        fb("alice", 3, Some("up"), None);
        fb("alice", 4, None, Some(4));
        fb("alice", 5, Some("down"), None);
        // bob (weight 0.5): likes 4 and 5, dislikes 1 (2 stars)
        fb("bob", 4, Some("up"), None);
        fb("bob", 5, Some("up"), None);
        fb("bob", 1, None, Some(2));
        let mut prof = Profile::new("house");
        prof.follows = vec!["alice".into(), "bob".into()];
        prof.weights = vec![("bob".into(), 0.5)];
        store.0.insert(profile_path("house"), prof.to_yaml());
        store
    }

    fn refs(v: &Value, key: &str) -> Vec<String> {
        v[key].as_array().unwrap().iter().map(|e| e["ref"].as_str().unwrap().to_string()).collect()
    }

    fn run_preset(name: &str, candidates: &[&str]) -> Option<Value> {
        let src = preset(name)?;
        let store = world();
        let cands: Vec<String> = candidates.iter().map(|n| format!("m:{n}")).collect();
        let ctx = build_filter_context(&store, "house", &cands, src.contains("pool"), FilterOptions::default()).unwrap();
        Some(run_filter_rules(&src, &ctx).unwrap_or_else(|e| panic!("{name}: {e:#}")))
    }

    #[test]
    fn condense_inclusive_keeps_anything_liked_and_ignores_followed_dislikes() {
        let Some(out) = run_preset("condense-inclusive", &["1", "2", "3", "4", "5", "6"]) else { return };
        assert_eq!(refs(&out, "kept"), ["m:1", "m:3", "m:4"]);
        assert_eq!(refs(&out, "dropped"), ["m:2", "m:5", "m:6"]);
        // m:5 has only bob's half-weight like, below the default threshold of 1.
        let why5 = out["dropped"][1]["why"].as_str().unwrap();
        assert!(why5.contains("below"), "{why5}");
        assert_eq!(out["dropped"][0]["why"], "you disliked it");
    }

    #[test]
    fn condense_exclusive_lets_followed_dislikes_veto() {
        let Some(out) = run_preset("condense-exclusive", &["1", "2", "3", "4", "5", "6"]) else { return };
        assert_eq!(refs(&out, "kept"), ["m:3", "m:4"]);
        let why1 = out["dropped"][0]["why"].as_str().unwrap();
        assert_eq!(why1, "bob disliked it");
    }

    #[test]
    fn expand_inclusive_keeps_unrated_and_adds_followed_likes() {
        let Some(out) = run_preset("expand-inclusive", &["1", "2", "3", "6"]) else { return };
        assert_eq!(refs(&out, "dropped"), ["m:2"]);
        let kept = refs(&out, "kept");
        assert_eq!(&kept[..3], ["m:1", "m:3", "m:6"]);
        assert_eq!(out["kept"][2]["why"], "not rated");
        // Added from the followed users' pools: 4 (alice + bob) passes, 5 (bob only, 0.5) does not.
        assert!(kept.contains(&"m:4".to_string()) && !kept.contains(&"m:5".to_string()), "{kept:?}");
        assert_eq!(out["added"].as_f64(), Some(1.0));
        let four = out["kept"].as_array().unwrap().iter().find(|e| e["ref"] == "m:4").unwrap();
        assert_eq!(four["added"], true);
    }

    #[test]
    fn expand_exclusive_vetoes_candidates_and_additions() {
        let Some(out) = run_preset("expand-exclusive", &["1", "2", "3"]) else { return };
        assert_eq!(refs(&out, "dropped"), ["m:1", "m:2"]);
        assert_eq!(refs(&out, "kept"), ["m:3", "m:4"]);
    }

    #[test]
    fn threshold_and_weights_change_the_outcome() {
        let Some(src) = preset("condense-inclusive") else { return };
        let store = world();
        let cands: Vec<String> = ["3", "4", "5"].iter().map(|n| format!("m:{n}")).collect();
        let o = FilterOptions { threshold: Some(0.5), ..Default::default() };
        let out = run_filter_rules(&src, &build_filter_context(&store, "house", &cands, false, o).unwrap()).unwrap();
        assert_eq!(refs(&out, "kept"), ["m:3", "m:4", "m:5"], "bob alone now passes");
        let o = FilterOptions { threshold: Some(1.5), ..Default::default() };
        let out = run_filter_rules(&src, &build_filter_context(&store, "house", &cands, false, o).unwrap()).unwrap();
        assert_eq!(refs(&out, "kept"), ["m:4"], "only alice + bob together reach 1.5");
    }

    #[test]
    fn limiter_allows_one_commit_per_interval_per_user() {
        let dir = tempfile::tempdir().unwrap();
        let lim = CommitLimiter::new(dir.path().join("state.json"), 3600);
        assert!(lim.check("taste", "house", 10_000).is_ok());
        lim.record("taste", "house", 10_000).unwrap();
        assert_eq!(lim.check("taste", "house", 10_001), Err(3599));
        assert_eq!(lim.check("taste", "house", 13_599), Err(1));
        assert!(lim.check("taste", "house", 13_600).is_ok());
        // Other users and repos are independent; state survives a new limiter instance.
        assert!(lim.check("taste", "alice", 10_001).is_ok());
        assert!(lim.check("other", "house", 10_001).is_ok());
        let again = CommitLimiter::new(dir.path().join("state.json"), 3600);
        assert_eq!(again.check("taste", "house", 10_100), Err(3500));
    }

    #[test]
    fn classify_prefers_thumb_over_stars() {
        let mk = |thumb: Option<&str>, stars: Option<u8>| Feedback {
            repo: "r".into(),
            id: 1,
            thumb: thumb.map(str::to_string),
            stars,
            ..Default::default()
        };
        let o = FilterOptions::default();
        assert_eq!(classify(&mk(Some("down"), Some(5)), o), Some(false));
        assert_eq!(classify(&mk(None, Some(4)), o), Some(true));
        assert_eq!(classify(&mk(None, Some(2)), o), Some(false));
        assert_eq!(classify(&mk(None, Some(3)), o), None);
        assert_eq!(classify(&mk(None, None), o), None);
    }

    // ---- the tip's validation.cs must accept everything this module writes, and reject the rest.

    fn hook_source() -> Option<String> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../clevos-music-taste/hooks/server/validation.cs");
        std::fs::read_to_string(p).ok()
    }

    fn run_hook(src: &str, files: &[(String, String)]) -> Value {
        use base64::Engine;
        let mut map = Map::new();
        for (path, body) in files {
            map.insert(
                path.clone(),
                json!(base64::engine::general_purpose::STANDARD.encode(body)),
            );
        }
        crate::git::clever_hooks::run_clever_hook(
            src,
            &json!({ "files": map, "branch": "main" }),
            PathBuf::from("/nonexistent/taste.git"),
            "main".into(),
            false,
        )
        .unwrap()
    }

    #[test]
    fn hook_accepts_everything_the_planner_writes() {
        let Some(src) = hook_source() else { return };
        let store = MemStore::default();
        let update = json!({
            "feedback": [
                {"ref": "clevos-music:1", "thumb": "up", "stars": 5, "review": "multi\nline \"quoted\" review: with colon"},
                {"ref": "clevos-ocremix:776", "stars": 2},
                {"ref": "clevos-music:20557", "thumb": "down"},
            ],
            "playlists": [
                {"slug": "late-night", "name": "Late night", "description": "calm: \"quiet\"", "tracks": ["clevos-music:1", "clevos-ocremix:776"]},
                {"slug": "empty", "name": "Empty one", "tracks": []},
            ],
            "profile": {"display_name": "House", "enabled": true, "follows": ["alice", "bob"], "preset": "expand-inclusive", "rules": "export default function run(ctx) {\n  return { kept: [], dropped: [] };\n}"},
        });
        let plan = plan_update("house", &update, &store, 1_800_000_000).unwrap();
        let files: Vec<(String, String)> = plan
            .changes
            .iter()
            .filter_map(|(p, c)| c.clone().map(|c| (p.clone(), c)))
            .collect();
        assert_eq!(files.len(), 6);
        assert_eq!(run_hook(&src, &files), json!(true), "planner output rejected by validation.cs");
    }

    #[test]
    fn hook_rejects_malformed_taste_files() {
        let Some(src) = hook_source() else { return };
        let ok_fb = "repo: clevos-music\nid: 5\nthumb: up\nupdated: \"2026-12-14T08:00:00Z\"\n";
        let cases: Vec<(&str, String, &str)> = vec![
            ("data/users/house/feedback/clevos-music/5.yaml", ok_fb.replace("thumb: up", "thumb: sideways"), "thumb"),
            ("data/users/house/feedback/clevos-music/5.yaml", ok_fb.replace("thumb: up", "stars: 9"), "stars"),
            ("data/users/house/feedback/clevos-music/5.yaml", ok_fb.replace("id: 5", "id: 6"), "file name"),
            ("data/users/house/feedback/clevos-music/5.yaml", ok_fb.replace("repo: clevos-music", "repo: other"), "repo"),
            ("data/users/house/feedback/clevos-music/5.yaml", format!("{ok_fb}private: 1\n"), "unknown key"),
            ("data/users/house/feedback/clevos-music/5.yaml", "repo: clevos-music\nid: 5\nupdated: \"2026-12-14T08:00:00Z\"\n".into(), "needs thumb"),
            ("data/users/house/feedback/clevos-music/abc.yaml", ok_fb.into(), "<id>.yaml"),
            ("data/users/House/profile.yaml", "user: House\n".into(), "bad user key"),
            ("data/users/house/playlists/p.yaml", "name: \"P\"\nupdated: \"2026-12-14T08:00:00Z\"\ntracks:\n  - not-a-ref\n".into(), "ref"),
            ("data/users/house/playlists/p.yaml", "name: \"\"\nupdated: \"2026-12-14T08:00:00Z\"\ntracks:\n".into(), "name"),
            ("data/users/house/playlists/P Q.yaml", "name: \"Pq\"\nupdated: \"2026-12-14T08:00:00Z\"\ntracks:\n".into(), "slug"),
            ("data/users/house/profile.yaml", "user: alice\n".into(), "must match"),
            ("data/users/house/profile.yaml", "user: house\nfilter_follows:\n  - house\n".into(), "follow themselves"),
            ("data/users/house/profile.yaml", "user: house\nfilter_enabled: maybe\n".into(), "true or false"),
            ("data/users/house/private/notes.yaml", "x: 1\n".into(), "unexpected taste path"),
            ("data/notes.txt", "x".into(), "only data/users"),
        ];
        for (path, body, needle) in cases {
            let out = run_hook(&src, &[(path.to_string(), body.clone())]);
            assert_eq!(out["ok"], json!(false), "{path}: {body:?} -> {out}");
            assert!(
                out["error"].as_str().unwrap_or_default().contains(needle),
                "{path}: expected {needle:?} in {out}"
            );
        }
        // Non-data paths (docs, hooks, filter presets) are not this hook's business.
        assert_eq!(run_hook(&src, &[("README.md".into(), "hi".into())]), json!(true));
    }
}
