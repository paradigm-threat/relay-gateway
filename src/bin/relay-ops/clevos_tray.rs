//! ClevOS StatusNotifier tray — menu rendered from tip client hook cache.
//!
//! Background refresh runs `hooks/client/tray-menu.mjs` (inbox + MCP cycle).
//! `menu()` / click handlers read only the cache — zero network delay.

use ksni::{Handle, Icon, ToolTip, TrayMethods};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// ClevOS brand mark (A-M01) — 512² source, cropped tight for StatusNotifier.
const CLEVOS_ICON_PNG: &[u8] = include_bytes!("../../../media/clevos-mark-dark-512.png");
/// Panel hosts pick among these ARGB pixmaps; include 22/24 for GNOME, 64 for HiDPI.
const TRAY_SIZES: [u32; 5] = [22, 24, 32, 48, 64];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MenuDoc {
    #[serde(default)]
    pub tooltip: String,
    #[serde(default)]
    pub attention: bool,
    /// `offline` | `ok` | `error` from the hook; empty for older hooks (falls back to `attention`).
    #[serde(default)]
    pub fleet_status: String,
    #[serde(default)]
    pub fleet_problems: Vec<String>,
    #[serde(default)]
    pub inbox_unread: usize,
    #[serde(default)]
    pub refreshed_at: String,
    #[serde(default)]
    pub items: Vec<MenuItemDoc>,
}

/// Bottom-right status dot: grey offline, green reachable, red reachable with errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetDot {
    None,
    Offline,
    Ok,
    Error,
}

impl MenuDoc {
    pub fn fleet_dot(&self) -> FleetDot {
        match self.fleet_status.as_str() {
            "offline" => FleetDot::Offline,
            "ok" => FleetDot::Ok,
            "error" => FleetDot::Error,
            _ if self.attention && self.inbox_unread == 0 => FleetDot::Error,
            _ => FleetDot::None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MenuItemDoc {
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub url: String,
}

fn default_true() -> bool {
    true
}

#[derive(Clone)]
struct Cache(Arc<Mutex<MenuDoc>>);

impl Cache {
    fn get(&self) -> MenuDoc {
        self.0.lock().map(|g| g.clone()).unwrap_or_default()
    }
    fn set(&self, doc: MenuDoc) {
        if let Ok(mut g) = self.0.lock() {
            *g = doc;
        }
    }
}

pub struct ClevosTray {
    shell_url: String,
    cache: Cache,
    icon_path: String,
    attention_icon_path: String,
    /// Debounce left-click → single (windowed) vs double (fullscreen).
    last_activate: Option<Instant>,
    click_epoch: Arc<AtomicU64>,
}

impl ClevosTray {
    fn new(shell_url: String, cache: Cache) -> Self {
        let (icon_path, attention_icon_path) = ensure_clevos_icon_files(FleetDot::None, false);
        Self {
            shell_url,
            cache,
            icon_path,
            attention_icon_path,
            last_activate: None,
            click_epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    fn default_target_raw(&self) -> String {
        let d = self.cache.get();
        if d.inbox_unread > 0 {
            join_url(&self.shell_url, "/inbox/index.html")
        } else {
            join_url(&self.shell_url, "/inbox/index.html?view=fleet")
        }
    }
}

impl ksni::Tray for ClevosTray {
    fn id(&self) -> String {
        "clevos-tray".into()
    }

    fn title(&self) -> String {
        "ClevOS".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::SystemServices
    }

    fn status(&self) -> ksni::Status {
        let d = self.cache.get();
        if matches!(d.fleet_dot(), FleetDot::Error | FleetDot::Offline) || d.inbox_unread > 0 {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }

    fn icon_name(&self) -> String {
        self.icon_path.clone()
    }

    fn attention_icon_name(&self) -> String {
        self.attention_icon_path.clone()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let d = self.cache.get();
        clevos_pixmaps(d.fleet_dot(), d.inbox_unread > 0)
    }

    fn attention_icon_pixmap(&self) -> Vec<Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ToolTip {
        let d = self.cache.get();
        ToolTip {
            icon_name: String::new(),
            icon_pixmap: self.icon_pixmap(),
            title: "ClevOS".into(),
            description: if d.tooltip.is_empty() {
                "ClevOS fleet".into()
            } else {
                d.tooltip
            },
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        // Left click: single → windowed shell + app; double → fullscreen.
        // Right click is the StatusNotifier context menu (unchanged).
        let now = Instant::now();
        let is_double = self
            .last_activate
            .map(|t| now.duration_since(t) < Duration::from_millis(450))
            .unwrap_or(false);
        self.last_activate = Some(now);
        let raw = self.default_target_raw();

        if is_double {
            // Cancel any pending single-click open.
            self.click_epoch.fetch_add(1, Ordering::SeqCst);
            open_clevos(&raw, true);
            return;
        }

        let epoch = self.click_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let watch = Arc::clone(&self.click_epoch);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(280));
            if watch.load(Ordering::SeqCst) == epoch {
                open_clevos(&raw, false);
            }
        });
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        // Middle click → fullscreen (same as double left-click).
        open_clevos(&self.default_target_raw(), true);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let d = self.cache.get();
        let mut items: Vec<ksni::MenuItem<Self>> = Vec::new();
        if d.items.is_empty() {
            let url = self.shell_url.clone();
            items.push(
                StandardItem {
                    label: "Open ClevOS".into(),
                    activate: Box::new(move |_| open_clevos(&url, false)),
                    ..Default::default()
                }
                .into(),
            );
        } else {
            for it in &d.items {
                if it.r#type.eq_ignore_ascii_case("separator") {
                    items.push(MenuItem::Separator);
                    continue;
                }
                let action = it.action.to_ascii_lowercase();
                if action == "quit" {
                    items.push(
                        StandardItem {
                            label: it.label.clone(),
                            icon_name: "application-exit".into(),
                            activate: Box::new(|_| request_quit()),
                            ..Default::default()
                        }
                        .into(),
                    );
                    continue;
                }
                if matches!(
                    action.as_str(),
                    "music_prev" | "music_toggle" | "music_next" | "music_open"
                ) {
                    let act = action.clone();
                    items.push(
                        StandardItem {
                            label: it.label.clone(),
                            activate: Box::new(move |_| music_tray_action(&act)),
                            ..Default::default()
                        }
                        .into(),
                    );
                    continue;
                }
                if action.is_empty()
                    || it.r#type.eq_ignore_ascii_case("label")
                    || !it.enabled
                {
                    items.push(
                        StandardItem {
                            label: it.label.clone(),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                    continue;
                }
                // Default: open (or any other open-like action with a URL).
                let url = if it.url.starts_with("http://") || it.url.starts_with("https://") {
                    it.url.clone()
                } else if it.url.is_empty() {
                    self.shell_url.clone()
                } else {
                    join_url(&self.shell_url, &it.url)
                };
                items.push(
                    StandardItem {
                        label: it.label.clone(),
                        activate: Box::new(move |_| open_clevos(&url, false)),
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }
        if !d.items.iter().any(|i| i.action.eq_ignore_ascii_case("quit")) {
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: "Quit".into(),
                    icon_name: "application-exit".into(),
                    activate: Box::new(|_| request_quit()),
                    ..Default::default()
                }
                .into(),
            );
        }
        items
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        true
    }
}

fn join_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

/// Tip park serves directory JSON for trailing-slash paths (`/fleet/` → listing).
/// Map those to shell deep links `/?open=fleet` so Profile C mounts the real app.
fn shell_deep_link(raw: &str, fullscreen: bool) -> String {
    let (origin, path, query) = match split_url(raw) {
        Some(t) => t,
        None => return raw.to_string(),
    };
    let host = origin_host(&origin);
    let is_clevos = host == "clevos.app"
        || host.ends_with(".clevos.app")
        || host.contains("relaygateway.net")
        || host == "127.0.0.1"
        || host == "localhost";
    if !is_clevos {
        return rewrite_tip_index(raw, &origin, &path, &query);
    }

    let path_trim = path.trim_end_matches('/');
    if path_trim.is_empty() || path_trim == "/" {
        let mut out = format!("{origin}/");
        if !query.is_empty() {
            out.push('?');
            out.push_str(&query);
        }
        if fullscreen && !query.contains("fs=1") {
            out.push_str(if out.contains('?') { "&fs=1" } else { "?fs=1" });
        }
        return out;
    }

    if path_trim.starts_with("/fleet") || path_trim.starts_with("/ops") {
        let fs = if fullscreen { "&fs=1" } else { "" };
        return format!("{origin}/inbox/index.html?view=fleet{fs}");
    }

    let (open_id, extra) = if path_trim.starts_with("/inbox") {
        (
            "inbox",
            query_param(&query, "box")
                .map(|v| format!("&box={}", urlencoding_lite(&v)))
                .unwrap_or_default(),
        )
    } else if path_trim.starts_with("/si-chat")
        || path_trim == "/chat"
        || path_trim.starts_with("/chat/")
    {
        (
            "chat",
            query_param(&query, "channel")
                .map(|v| format!("&channel={}", urlencoding_lite(&v)))
                .unwrap_or_default(),
        )
    } else if path_trim.starts_with("/console") {
        ("console", String::new())
    } else if path_trim.starts_with("/finder") {
        ("finder", String::new())
    } else if path_trim.starts_with("/notepad") {
        ("notepad", String::new())
    } else if path_trim.starts_with("/settings") {
        ("settings", String::new())
    } else if path_trim.starts_with("/apps") {
        ("apps", String::new())
    } else {
        return rewrite_tip_index(raw, &origin, &path, &query);
    };

    let fs = if fullscreen { "&fs=1" } else { "" };
    format!("{origin}/?open={open_id}{extra}{fs}")
}

fn split_url(raw: &str) -> Option<(String, String, String)> {
    let scheme_end = raw.find("://")?;
    let rest = &raw[scheme_end + 3..];
    let path_start = rest.find('/').unwrap_or(rest.len());
    let origin = raw[..scheme_end + 3 + path_start].to_string();
    let after = &rest[path_start..];
    let (path, query) = match after.find('?') {
        Some(i) => (after[..i].to_string(), after[i + 1..].to_string()),
        None => {
            let (path, _hash) = match after.find('#') {
                Some(i) => (after[..i].to_string(), after[i + 1..].to_string()),
                None => (after.to_string(), String::new()),
            };
            (path, String::new())
        }
    };
    let query = query
        .split('#')
        .next()
        .unwrap_or("")
        .to_string();
    Some((origin, if path.is_empty() { "/".into() } else { path }, query))
}

fn origin_host(origin: &str) -> String {
    let rest = origin.split("://").nth(1).unwrap_or(origin);
    rest.split(':').next().unwrap_or(rest).to_string()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for part in query.split('&') {
        let mut it = part.splitn(2, '=');
        let k = it.next()?;
        if k == key {
            return Some(it.next().unwrap_or("").to_string());
        }
    }
    None
}

fn rewrite_tip_index(raw: &str, origin: &str, path: &str, query: &str) -> String {
    let mut path_owned = path.to_string();
    if path_owned.ends_with('/') {
        path_owned.push_str("index.html");
    } else if !path_owned.rsplit('/').next().unwrap_or("").contains('.') {
        path_owned.push_str("/index.html");
    } else {
        return raw.to_string();
    }
    if query.is_empty() {
        format!("{origin}{path_owned}")
    } else {
        format!("{origin}{path_owned}?{query}")
    }
}

fn urlencoding_lite(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn chrome_profile_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".local/share/clevos/chrome-app-profile")
}

fn inbox_view_from_url(raw: &str) -> Option<&'static str> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("view=fleet")
        || lower.contains("open=fleet")
        || lower.contains("/fleet")
        || lower.contains("/ops")
    {
        Some("fleet")
    } else if lower.contains("open=inbox") || lower.contains("/inbox") {
        Some("inbox")
    } else {
        None
    }
}

fn launch_inbox(view: &str) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut bins = Vec::new();
    if let Some(home) = home {
        bins.push(home.join(".local/bin/clevertree-inbox"));
    }
    bins.push(PathBuf::from("clevertree-inbox"));
    for bin in bins {
        if Command::new(&bin).args(["--view", view]).spawn().is_ok() {
            return true;
        }
    }
    false
}

fn open_clevos(raw_url: &str, fullscreen: bool) {
    if let Some(view) = inbox_view_from_url(raw_url) {
        if launch_inbox(view) {
            tracing::info!(view, "tray open inbox");
            return;
        }
    }
    let url = shell_deep_link(raw_url, fullscreen);
    tracing::info!(%url, fullscreen, "tray open clevos");
    let app = format!("--app={url}");
    let profile = chrome_profile_dir();
    let _ = std::fs::create_dir_all(&profile);
    for bin in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
    ] {
        let mut c = Command::new(bin);
        c.arg(&app)
            .arg(format!("--user-data-dir={}", profile.display()));
        if fullscreen {
            c.arg("--start-fullscreen");
        }
        if c.spawn().is_ok() {
            return;
        }
    }
    let _ = Command::new("xdg-open").arg(&url).spawn();
}

fn request_quit() {
    let under_systemd = std::env::var_os("INVOCATION_ID").is_some();
    if under_systemd {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", "--no-block", "clevos-tray.service"])
            .spawn();
        return;
    }
    std::process::exit(0);
}

/// Fleet tray music controls → MPRIS (`playerctl`) for `clevertree-music`, else start the app.
fn music_tray_action(action: &str) {
    tracing::info!(%action, "tray music action");
    match action {
        "music_open" => {
            ensure_clevertree_music();
        }
        "music_prev" | "music_toggle" | "music_next" => {
            let cmd = match action {
                "music_prev" => "previous",
                "music_next" => "next",
                _ => "play-pause",
            };
            if !playerctl_music(cmd) {
                ensure_clevertree_music();
                // Give MPRIS a moment after cold start, then retry once for toggle/play.
                if matches!(action, "music_toggle" | "music_next" | "music_prev") {
                    std::thread::spawn({
                        let cmd = cmd.to_string();
                        move || {
                            std::thread::sleep(Duration::from_millis(800));
                            let _ = playerctl_music(&cmd);
                        }
                    });
                }
            }
        }
        _ => {}
    }
}

fn playerctl_music(cmd: &str) -> bool {
    // Prefer the Clevertree music player when several MPRIS clients exist.
    let players = Command::new("playerctl")
        .args(["-l"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let target = players
        .lines()
        .map(str::trim)
        .find(|p| {
            let l = p.to_ascii_lowercase();
            l.contains("clevertree") || l.contains("music-desktop")
        })
        .map(|s| s.to_string());
    let mut c = Command::new("playerctl");
    if let Some(p) = target.as_deref() {
        c.args(["-p", p, cmd]);
    } else {
        c.arg(cmd);
    }
    match c.status() {
        Ok(s) if s.success() => true,
        _ => false,
    }
}

fn ensure_clevertree_music() {
    for bin in ["clevertree-music", "music-desktop"] {
        if Command::new(bin).spawn().is_ok() {
            tracing::info!(%bin, "started music desktop");
            return;
        }
    }
    // Desktop entry fallback.
    let _ = Command::new("gtk-launch").arg("clevertree-music").spawn();
    let _ = Command::new("xdg-open").arg("clevertree://component/ct-music").spawn();
}

fn resolve_hook() -> PathBuf {
    if let Ok(p) = std::env::var("CLEVOS_TRAY_MENU_HOOK") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return pb;
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    for c in [
        PathBuf::from("/home/ari/dev/relay/clevos/tips/clevos-home/hooks/client/tray-menu.mjs"),
        home.join(".clevos/home/hooks/client/tray-menu.mjs"),
        home.join(".local/share/clevos/hooks/tray-menu.mjs"),
    ] {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("/home/ari/dev/relay/clevos/tips/clevos-home/hooks/client/tray-menu.mjs")
}

fn resolve_cache() -> PathBuf {
    if let Ok(p) = std::env::var("CLEVOS_TRAY_MENU_CACHE") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".cache/clevos/tray-menu.json")
}

fn resolve_node_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CLEVOS_NODE") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return pb;
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = PathBuf::from(dir).join("node");
            if cand.is_file() {
                return cand;
            }
        }
    }
    // Common nvm / user installs when systemd PATH is incomplete.
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    for c in [
        home.join(".nvm/versions/node/v24.11.1/bin/node"),
        home.join(".local/bin/node"),
        PathBuf::from("/usr/bin/node"),
        PathBuf::from("/bin/node"),
    ] {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("node")
}

fn run_hook(hook: &Path, out: &Path) -> bool {
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !hook.is_file() {
        tracing::warn!("tray menu hook missing: {}", hook.display());
        return false;
    }
    // Write to a sibling temp via hook OUT, then validate before accepting.
    let tmp = out.with_extension("json.partial");
    let timeout_secs: u64 = std::env::var("CLEVOS_TRAY_HOOK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(45);
    let node = resolve_node_bin();
    tracing::debug!(
        "tray-menu hook spawn node={} hook={}",
        node.display(),
        hook.display()
    );
    let mut child = match Command::new(&node)
        .arg(hook)
        .env("CLEVOS_TRAY_MENU_OUT", &tmp)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "tray-menu hook spawn: {e} (node={}, hook={}, PATH={})",
                node.display(),
                hook.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            return false;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    let err = child
                        .stderr
                        .take()
                        .and_then(|mut s| {
                            let mut buf = String::new();
                            let _ = s.read_to_string(&mut buf);
                            Some(buf)
                        })
                        .unwrap_or_default();
                    tracing::warn!("tray-menu hook exit {st}: {}", err.chars().take(240).collect::<String>());
                    let _ = std::fs::remove_file(&tmp);
                    return false;
                }
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::warn!("tray-menu hook timed out after {timeout_secs}s");
                let _ = std::fs::remove_file(&tmp);
                return false;
            }
            Err(e) => {
                tracing::warn!("tray-menu hook wait: {e}");
                let _ = std::fs::remove_file(&tmp);
                return false;
            }
        }
    }
    match load_cache(&tmp) {
        Some(doc) if menu_acceptable(&doc) => {
            if let Err(e) = std::fs::rename(&tmp, out) {
                // Cross-device fallback
                if let Err(e2) = std::fs::copy(&tmp, out).and_then(|_| std::fs::remove_file(&tmp)) {
                    tracing::warn!("tray-menu cache publish: {e}; copy: {e2}");
                    return false;
                }
            }
            true
        }
        Some(_) => {
            tracing::warn!("tray-menu hook produced unacceptable menu; keeping previous cache");
            let _ = std::fs::remove_file(&tmp);
            false
        }
        None => {
            tracing::warn!("tray-menu hook wrote unreadable JSON");
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

fn menu_acceptable(doc: &MenuDoc) -> bool {
    if doc.items.len() < 3 {
        return false;
    }
    doc.items.iter().any(|i| {
        let a = i.action.to_ascii_lowercase();
        a == "open"
            || a == "quit"
            || a == "music_prev"
            || a == "music_toggle"
            || a == "music_next"
            || a == "music_open"
    })
}

fn load_cache(path: &Path) -> Option<MenuDoc> {
    let raw = std::fs::read_to_string(path).ok()?;
    let doc: MenuDoc = serde_json::from_str(&raw).ok()?;
    if menu_acceptable(&doc) {
        Some(doc)
    } else {
        None
    }
}

/// Tray loop on the existing tokio runtime (`#[tokio::main]`). Call from `relay-ops clevos-tray`.
pub async fn run(shell_url: String) -> anyhow::Result<()> {
    let hook = resolve_hook();
    let cache_path = resolve_cache();
    let interval = std::env::var("CLEVOS_TRAY_MENU_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20u64);
    let cache = Cache(Arc::new(Mutex::new(MenuDoc {
        tooltip: "ClevOS · refreshing…".into(),
        ..Default::default()
    })));
    tracing::info!(
        hook = %hook.display(),
        cache = %cache_path.display(),
        interval_secs = interval,
        "clevos tray starting (hook-driven menu)"
    );
    // Warm cache before showing menu (blocking node hook off the async worker).
    {
        let hook = hook.clone();
        let cache_path = cache_path.clone();
        let ok = match tokio::task::spawn_blocking(move || run_hook(&hook, &cache_path)).await {
            Ok(v) => v,
            Err(_) => false,
        };
        if !ok {
            tracing::warn!("initial tray-menu hook refresh failed; using last good cache if any");
        }
    }
    if let Some(doc) = load_cache(&cache_path) {
        cache.set(doc);
    }

    let cache_bg = cache.clone();
    let hook_bg = hook.clone();
    let path_bg = cache_path.clone();
    std::thread::spawn(move || {
        let mut last = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            // Hot-reload if another process rewrote the cache.
            if let Some(doc) = load_cache(&path_bg) {
                cache_bg.set(doc);
            }
            if last.elapsed() >= Duration::from_secs(interval.max(5)) {
                if run_hook(&hook_bg, &path_bg) {
                    if let Some(doc) = load_cache(&path_bg) {
                        cache_bg.set(doc);
                    }
                }
                last = Instant::now();
            }
        }
    });

    let tray = ClevosTray::new(shell_url, cache.clone());
    let handle: Handle<ClevosTray> = match tray.assume_sni_available(true).spawn().await {
        Ok(h) => h,
        Err(e) => {
            anyhow::bail!("clevos tray: {e:#}");
        }
    };
    // Periodically nudge icon/tooltip from cache (menu reads live — no network).
    let mut notifier = FleetNotifier::default();
    let mut last_icon: Option<(FleetDot, bool)> = None;
    let mut icons = (String::new(), String::new());
    let mut last_refresh = String::new();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let doc = cache.get();
        notifier.observe(&doc);
        let key = (doc.fleet_dot(), doc.inbox_unread > 0);
        let icon_changed = last_icon != Some(key);
        if !icon_changed && doc.refreshed_at == last_refresh {
            continue;
        }
        last_refresh = doc.refreshed_at.clone();
        if icon_changed {
            last_icon = Some(key);
            icons = ensure_clevos_icon_files(key.0, key.1);
        }
        let (icon, attention) = icons.clone();
        handle
            .update(|t| {
                t.icon_path = icon.clone();
                t.attention_icon_path = attention.clone();
            })
            .await;
    }
}

/// Desktop notifications on fleet state transitions, so Fleet need not be open.
/// A new state must hold for two consecutive hook refreshes before it notifies,
/// and the same state never re-notifies within `NOTIFY_REPEAT`.
#[derive(Default)]
struct FleetNotifier {
    last_refresh: String,
    pending: Option<(FleetDot, u8)>,
    announced: Option<FleetDot>,
    last_sent: Option<(FleetDot, Instant)>,
}

const NOTIFY_REPEAT: Duration = Duration::from_secs(30 * 60);

impl FleetNotifier {
    fn observe(&mut self, doc: &MenuDoc) {
        if doc.refreshed_at.is_empty() || doc.refreshed_at == self.last_refresh {
            return;
        }
        self.last_refresh = doc.refreshed_at.clone();
        let dot = doc.fleet_dot();
        if dot == FleetDot::None {
            return;
        }
        let seen = match self.pending {
            Some((d, n)) if d == dot => n.saturating_add(1),
            _ => 1,
        };
        self.pending = Some((dot, seen));
        if seen < 2 || self.announced == Some(dot) {
            return;
        }
        let previous = self.announced.replace(dot);
        let recently = matches!(self.last_sent, Some((d, t)) if d == dot && t.elapsed() < NOTIFY_REPEAT);
        if recently {
            return;
        }
        let (summary, urgency) = match dot {
            FleetDot::Error => ("ClevOS fleet: errors", "critical"),
            FleetDot::Offline => ("ClevOS fleet: offline", "normal"),
            FleetDot::Ok if matches!(previous, Some(FleetDot::Error | FleetDot::Offline)) => {
                ("ClevOS fleet: recovered", "low")
            }
            _ => return,
        };
        let body = if doc.fleet_problems.is_empty() {
            doc.tooltip.clone()
        } else {
            doc.fleet_problems.join("\n")
        };
        self.last_sent = Some((dot, Instant::now()));
        if cfg!(test) {
            return;
        }
        let _ = Command::new("notify-send")
            .args(["-a", "ClevOS", "-i", "clevos", "-u", urgency, summary, &body])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

fn clevos_icon_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("clevos"))
}

fn source_clevos_rgba() -> &'static image::RgbaImage {
    static SRC: OnceLock<image::RgbaImage> = OnceLock::new();
    SRC.get_or_init(|| {
        let mut img = image::load_from_memory(CLEVOS_ICON_PNG)
            .expect("media/clevos-mark-dark-512.png")
            .to_rgba8();
        // Mark assets ship on solid black — punch to alpha, then crop padding so
        // the glyph fills the StatusNotifier slot at normal panel size.
        punch_near_black(&mut img);
        crop_to_opaque(&img)
    })
}

fn punch_near_black(img: &mut image::RgbaImage) {
    for p in img.pixels_mut() {
        let [r, g, b, a] = p.0;
        if a > 0 && r < 28 && g < 28 && b < 28 {
            p.0 = [0, 0, 0, 0];
        }
    }
}

fn crop_to_opaque(img: &image::RgbaImage) -> image::RgbaImage {
    let mut min_x = img.width();
    let mut min_y = img.height();
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (x, y, p) in img.enumerate_pixels() {
        if p.0[3] > 40 {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if max_x <= min_x || max_y <= min_y {
        return img.clone();
    }
    // Tiny pad only — tray icons need the glyph to read at ~panel icon size.
    let pad = ((max_x - min_x).max(max_y - min_y) / 32).max(2);
    let x0 = min_x.saturating_sub(pad);
    let y0 = min_y.saturating_sub(pad);
    let x1 = (max_x + pad + 1).min(img.width());
    let y1 = (max_y + pad + 1).min(img.height());
    image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image()
}

fn scaled_clevos(n: u32, fleet: FleetDot, inbox: bool) -> image::RgbaImage {
    let src = source_clevos_rgba();
    let (w, h) = src.dimensions();
    // Fill almost the full tray slot (was 7/8 of an already-padded mark → tiny).
    let inner = (n * 15 / 16).max(1);
    let scale = inner as f32 / w.max(h) as f32;
    let nw = ((w as f32 * scale).round() as u32).clamp(1, n);
    let nh = ((h as f32 * scale).round() as u32).clamp(1, n);
    let resized = image::imageops::resize(src, nw, nh, image::imageops::FilterType::Lanczos3);
    let mut img = image::RgbaImage::from_pixel(n, n, image::Rgba([0, 0, 0, 0]));
    let ox = i64::from((n - nw) / 2);
    let oy = i64::from((n - nh) / 2);
    image::imageops::overlay(&mut img, &resized, ox, oy);
    if inbox {
        overlay_dot(&mut img, true, [64, 140, 255, 255]);
    }
    match fleet {
        FleetDot::None => {}
        FleetDot::Offline => overlay_dot(&mut img, false, [140, 140, 140, 255]),
        FleetDot::Ok => overlay_dot(&mut img, false, [46, 190, 90, 255]),
        FleetDot::Error => overlay_dot(&mut img, false, [220, 40, 40, 255]),
    }
    img
}

fn overlay_dot(img: &mut image::RgbaImage, top_right: bool, rgba: [u8; 4]) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let r = (w.min(h) / 6).max(3);
    let cx = w - r - 1;
    let cy = if top_right { r + 1 } else { h - r - 1 };
    for y in 0..h {
        for x in 0..w {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= r * r {
                img.put_pixel(x as u32, y as u32, image::Rgba(rgba));
            }
        }
    }
}

fn pixmap_size(n: u32, fleet: FleetDot, inbox: bool) -> Icon {
    let img = scaled_clevos(n, fleet, inbox);
    let mut data = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let p = img.get_pixel(x, y).0;
            let i = ((y * n + x) * 4) as usize;
            data[i] = p[3];
            data[i + 1] = p[0];
            data[i + 2] = p[1];
            data[i + 3] = p[2];
        }
    }
    Icon {
        width: n as i32,
        height: n as i32,
        data,
    }
}

fn clevos_pixmaps(fleet: FleetDot, inbox: bool) -> Vec<Icon> {
    TRAY_SIZES
        .iter()
        .map(|&n| pixmap_size(n, fleet, inbox))
        .collect()
}

fn ensure_clevos_icon_files(fleet: FleetDot, inbox: bool) -> (String, String) {
    let Some(dir) = clevos_icon_dir() else {
        return (String::new(), String::new());
    };
    let _ = std::fs::create_dir_all(&dir);
    let normal = dir.join("tray.png");
    let attention = dir.join("tray-attention.png");
    // Path-based IconName hosts: use a large, cropped glyph PNG.
    let _ = scaled_clevos(128, fleet, inbox).save(&normal);
    let _ = scaled_clevos(128, fleet, inbox).save(&attention);
    // Also publish theme name `clevos` for hosts that prefer icon_name.
    if let Some(home) = dirs::home_dir() {
        for size in [22u32, 24, 32, 48, 64, 128, 256] {
            let idir = home.join(format!(".local/share/icons/hicolor/{size}x{size}/apps"));
            let _ = std::fs::create_dir_all(&idir);
            let _ = scaled_clevos(size, FleetDot::None, false).save(idir.join("clevos.png"));
        }
        let _ = Command::new("gtk-update-icon-cache")
            .args(["-f", "-t"])
            .arg(home.join(".local/share/icons/hicolor"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let path_str = |p: &Path| {
        if p.is_file() {
            p.display().to_string()
        } else {
            String::new()
        }
    };
    (path_str(&normal), path_str(&attention))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_doc_rejects_empty() {
        let doc = MenuDoc::default();
        assert!(!menu_acceptable(&doc));
    }

    #[test]
    fn menu_doc_accepts_hook_shape() {
        let raw = r#"{
          "tooltip": "ClevOS",
          "attention": false,
          "inbox_unread": 2,
          "items": [
            {"label": "Open Inbox", "action": "open", "url": "https://clevos.app/inbox/"},
            {"type": "separator"},
            {"type": "label", "label": "Fleet  3/3 nodes", "enabled": false},
            {"label": "Quit", "action": "quit"}
          ]
        }"#;
        let doc: MenuDoc = serde_json::from_str(raw).unwrap();
        assert!(menu_acceptable(&doc));
        assert_eq!(doc.inbox_unread, 2);
        assert_eq!(doc.items.len(), 4);
    }

    #[test]
    fn deep_link_rewrites_fleet_dir_json_path() {
        assert_eq!(
            shell_deep_link("https://clevos.app/fleet/", false),
            "https://clevos.app/inbox/index.html?view=fleet"
        );
        assert_eq!(
            shell_deep_link("https://clevos.app/fleet/", true),
            "https://clevos.app/inbox/index.html?view=fleet&fs=1"
        );
        assert_eq!(
            shell_deep_link("https://clevos.app/inbox/?box=clevertree.net", false),
            "https://clevos.app/?open=inbox&box=clevertree.net"
        );
    }

    #[test]
    fn fleet_dot_from_status() {
        let mut doc = MenuDoc::default();
        assert_eq!(doc.fleet_dot(), FleetDot::None);
        doc.attention = true;
        assert_eq!(doc.fleet_dot(), FleetDot::Error);
        doc.fleet_status = "ok".into();
        assert_eq!(doc.fleet_dot(), FleetDot::Ok);
        doc.fleet_status = "offline".into();
        assert_eq!(doc.fleet_dot(), FleetDot::Offline);
    }

    #[test]
    fn notifier_waits_for_two_refreshes() {
        let mut n = FleetNotifier::default();
        let mut doc = MenuDoc {
            fleet_status: "error".into(),
            refreshed_at: "t1".into(),
            ..Default::default()
        };
        n.observe(&doc);
        assert_eq!(n.announced, None);
        n.observe(&doc);
        assert_eq!(n.announced, None, "same refresh must not count twice");
        doc.refreshed_at = "t2".into();
        n.observe(&doc);
        assert_eq!(n.announced, Some(FleetDot::Error));
    }

    #[test]
    fn menu_doc_accepts_music_actions() {
        let raw = r#"{
          "tooltip": "ClevOS",
          "items": [
            {"label": "Previous", "action": "music_prev"},
            {"label": "Play/Pause", "action": "music_toggle"},
            {"label": "Next", "action": "music_next"},
            {"label": "Open Music", "action": "music_open"},
            {"label": "Quit", "action": "quit"}
          ]
        }"#;
        let doc: MenuDoc = serde_json::from_str(raw).unwrap();
        assert!(menu_acceptable(&doc));
        assert!(doc
            .items
            .iter()
            .any(|i| i.action.eq_ignore_ascii_case("music_toggle")));
    }
}
