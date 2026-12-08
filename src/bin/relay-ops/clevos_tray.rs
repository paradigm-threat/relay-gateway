//! ClevOS StatusNotifier tray — menu rendered from tip client hook cache.
//!
//! Background refresh runs `hooks/client/tray-menu.mjs` (inbox + MCP cycle).
//! `menu()` / click handlers read only the cache — zero network delay.

use ksni::{Handle, Icon, ToolTip, TrayMethods};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// ClevOS brand mark (A-M01) — not the legacy Relay glyph.
const CLEVOS_ICON_PNG: &[u8] = include_bytes!("../../../media/clevos-mark-dark-192.png");
const TRAY_SIZES: [u32; 2] = [32, 48];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MenuDoc {
    #[serde(default)]
    pub tooltip: String,
    #[serde(default)]
    pub attention: bool,
    #[serde(default)]
    pub inbox_unread: usize,
    #[serde(default)]
    pub items: Vec<MenuItemDoc>,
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
}

impl ClevosTray {
    fn new(shell_url: String, cache: Cache) -> Self {
        let (icon_path, attention_icon_path) = ensure_clevos_icon_files(false, false);
        Self {
            shell_url,
            cache,
            icon_path,
            attention_icon_path,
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
        if d.attention || d.inbox_unread > 0 {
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
        clevos_pixmaps(d.attention && d.inbox_unread == 0, d.inbox_unread > 0)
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
        let d = self.cache.get();
        if d.inbox_unread > 0 {
            open_shell(&join_url(&self.shell_url, "/inbox/"));
        } else {
            open_shell(&join_url(&self.shell_url, "/fleet/"));
        }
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
                    activate: Box::new(move |_| open_shell(&url)),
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
                        activate: Box::new(move |_| open_shell(&url)),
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

fn open_shell(url: &str) {
    // Prefer Chromium --app= fullscreen (Profile C); fall back to xdg-open.
    let app = format!("--app={url}");
    for bin in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
    ] {
        let mut c = Command::new(bin);
        c.arg(&app).arg("--start-fullscreen");
        if c.spawn().is_ok() {
            return;
        }
    }
    let _ = Command::new("xdg-open").arg(url).spawn();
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

fn resolve_hook() -> PathBuf {
    if let Ok(p) = std::env::var("CLEVOS_TRAY_MENU_HOOK") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return pb;
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    for c in [
        PathBuf::from("/home/ari/dev/relay/relay-os/tips/clevos-home/hooks/client/tray-menu.mjs"),
        home.join(".clevos/home/hooks/client/tray-menu.mjs"),
        home.join(".local/share/clevos/hooks/tray-menu.mjs"),
    ] {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("/home/ari/dev/relay/relay-os/tips/clevos-home/hooks/client/tray-menu.mjs")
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
        i.action.eq_ignore_ascii_case("open") || i.action.eq_ignore_ascii_case("quit")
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
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let doc = cache.get();
        let (icon, attention) =
            ensure_clevos_icon_files(doc.attention && doc.inbox_unread == 0, doc.inbox_unread > 0);
        handle
            .update(|t| {
                t.icon_path = icon.clone();
                t.attention_icon_path = attention.clone();
            })
            .await;
    }
}

fn clevos_icon_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("clevos"))
}

fn source_clevos_rgba() -> &'static image::RgbaImage {
    static SRC: OnceLock<image::RgbaImage> = OnceLock::new();
    SRC.get_or_init(|| {
        image::load_from_memory(CLEVOS_ICON_PNG)
            .expect("media/clevos-mark-dark-192.png")
            .to_rgba8()
    })
}

fn scaled_clevos(n: u32, error: bool, inbox: bool) -> image::RgbaImage {
    let src = source_clevos_rgba();
    let (w, h) = src.dimensions();
    let inner = (n * 7 / 8).max(1);
    let scale = inner as f32 / w.max(h) as f32;
    let nw = ((w as f32 * scale).round() as u32).clamp(1, n);
    let nh = ((h as f32 * scale).round() as u32).clamp(1, n);
    let resized = image::imageops::resize(src, nw, nh, image::imageops::FilterType::Lanczos3);
    // Transparent panel so the ClevOS mark sits cleanly in the StatusNotifier tray.
    let mut img = image::RgbaImage::from_pixel(n, n, image::Rgba([0, 0, 0, 0]));
    let ox = i64::from((n - nw) / 2);
    let oy = i64::from((n - nh) / 2);
    image::imageops::overlay(&mut img, &resized, ox, oy);
    if inbox {
        overlay_dot(&mut img, true, [64, 140, 255, 255]);
    }
    if error {
        overlay_dot(&mut img, false, [220, 40, 40, 255]);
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

fn pixmap_size(n: u32, error: bool, inbox: bool) -> Icon {
    let img = scaled_clevos(n, error, inbox);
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

fn clevos_pixmaps(error: bool, inbox: bool) -> Vec<Icon> {
    TRAY_SIZES
        .iter()
        .map(|&n| pixmap_size(n, error, inbox))
        .collect()
}

fn ensure_clevos_icon_files(error: bool, inbox: bool) -> (String, String) {
    let Some(dir) = clevos_icon_dir() else {
        return (String::new(), String::new());
    };
    let _ = std::fs::create_dir_all(&dir);
    let normal = dir.join("tray.png");
    let attention = dir.join("tray-attention.png");
    let _ = scaled_clevos(64, error, inbox).save(&normal);
    let _ = scaled_clevos(64, error, inbox).save(&attention);
    // Also publish theme name `clevos` for hosts that prefer icon_name.
    if let Some(home) = dirs::home_dir() {
        for size in [32u32, 48, 64, 128] {
            let idir = home.join(format!(".local/share/icons/hicolor/{size}x{size}/apps"));
            let _ = std::fs::create_dir_all(&idir);
            let _ = scaled_clevos(size, false, false).save(idir.join("clevos.png"));
        }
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
}
