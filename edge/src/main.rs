//! Minimal static file HTTP for clevos hub (NobiServ).
//! Serves a directory root (typically a git checkout updated by sync-fetch).
//! Relay edge profile for static tips and optional scheduled LANcast.

mod account_control;
mod chip;
mod lancast;
mod song_assets;
mod synthesis_worker;
mod synthesis;

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::thread;

fn main() {
    if env::args_os().nth(1).is_some_and(|arg| arg == "--synthesis-worker") {
        if let Err(error) = synthesis_worker::run() {
            eprintln!("LANcast synthesis worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    let mut args = env::args().skip(1);
    let mut station_config = env::var_os("RELAY_EDGE_LANCAST_CONFIG").map(PathBuf::from);
    let mut previews = Vec::new();
    let mut media_only = false;
    let mut root = PathBuf::from(".");
    let mut bind = "0.0.0.0:8088".to_string();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" => root = PathBuf::from(args.next().expect("--root PATH")),
            "--lancast-config" => {
                station_config = Some(PathBuf::from(args.next().expect("--lancast-config PATH")))
            }
            "--lancast-media-only" => media_only = true,
            "--lancast-preview" => previews.push(args.next().expect("--lancast-preview HH:MM")),
            "--bind" => bind = args.next().expect("--bind ADDR"),
            "-h" | "--help" => {
                eprintln!("clevos-blobd --root DIR [--bind 0.0.0.0:8088] [--lancast-config FILE] [--lancast-preview HH:MM]");
                return;
            }
            other => panic!("unknown arg: {other}"),
        }
    }
    if !previews.is_empty() {
        let path = station_config
            .as_deref()
            .expect("preview needs a LANcast configuration");
        let station = lancast::Station::load(path).expect("load LANcast configuration");
        for time in previews {
            println!("{}", station.preview(&time).expect("preview schedule"));
        }
        return;
    }
    let root = fs::canonicalize(&root).unwrap_or(root);
    eprintln!("clevos-blobd root={} bind={}", root.display(), bind);
    let listener = TcpListener::bind(&bind).expect("bind");
    let station = if media_only {
        let path = station_config
            .as_deref()
            .expect("media-only mode requires a station config");
        let station = lancast::Station::load(path).expect("load media-only configuration");
        assert!(
            station.has_media_audience(),
            "media-only mode requires media_receivers"
        );
        Some(station)
    } else {
        station_config
            .as_deref()
            .and_then(|path| match lancast::Station::load(path) {
                Ok(station) => match station.start() {
                    Ok(()) => {
                        eprintln!("Relay LANcast is enabled");
                        Some(station)
                    }
                    Err(error) => {
                        eprintln!("Relay LANcast could not start: {error}");
                        None
                    }
                },
                Err(error) => {
                    eprintln!("Relay LANcast configuration error: {error}");
                    None
                }
            })
    };
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let root = root.clone();
                let station = station.clone();
                thread::spawn(move || {
                    if let Err(e) = handle(s, &root, station.as_deref(), media_only) {
                        eprintln!("request error: {e}");
                    }
                });
            }
            Err(e) => eprintln!("accept: {e}"),
        }
    }
}

fn handle(
    mut stream: TcpStream,
    root: &Path,
    station: Option<&lancast::Station>,
    media_only: bool,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut buf = [0u8; 8192];
    let mut n = 0;
    while n < buf.len() && !buf[..n].windows(4).any(|part| part == b"\r\n\r\n") {
        let read = stream.read(&mut buf[n..])?;
        if read == 0 {
            return Ok(());
        }
        n += read;
    }
    if !buf[..n].windows(4).any(|part| part == b"\r\n\r\n") {
        return respond(&mut stream, 400, "text/plain", b"request headers too large");
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let line = req.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    if let Some(query) = path.strip_prefix("/lancast/live.aac?") {
        if !media_only {
            if let Some(station) = station {
                return station.serve_live(stream, method, query);
            }
        }
        return respond(&mut stream, 404, "text/plain", b"not found");
    }
    if media_only {
        let station = station.expect("media-only station was loaded");
        if !station.media_allowed(stream.peer_addr()?.ip()) {
            return respond(&mut stream, 404, "text/plain", b"not found");
        }
        if let Some(group) = path
            .strip_prefix("/lancast/playlist/")
            .and_then(|name| name.strip_suffix(".m3u"))
        {
            let Some(playlist) = station.media_playlist(group) else {
                return respond(&mut stream, 404, "text/plain", b"not found");
            };
            return match method {
                "GET" => respond(&mut stream, 200, "audio/x-mpegurl", playlist.as_bytes()),
                "HEAD" => {
                    respond_headers(&mut stream, 200, "audio/x-mpegurl", playlist.len(), true)
                }
                _ => respond(&mut stream, 405, "text/plain", b"method not allowed"),
            };
        }
        if !path.starts_with("/lancast/media/") {
            return respond(&mut stream, 404, "text/plain", b"not found");
        }
    }
    if let Some((route, query)) = path
        .strip_prefix("/lancast/")
        .map(|rest| rest.split_once('?').unwrap_or((rest, "")))
    {
        if matches!(route, "forecast" | "programs" | "control") {
            let Some(station) = station else {
                return respond(&mut stream, 404, "text/plain", b"not found");
            };
            let peer = stream.peer_addr()?.ip();
            if !ct_music_core::sync::is_lan_addr(peer) {
                return respond(&mut stream, 404, "text/plain", b"not found");
            }
            match (method, route) {
                ("GET", "forecast") if query.is_empty() => {
                    let Some(guide) = station.forecast() else {
                        return respond(&mut stream, 503, "text/plain", b"guide unavailable");
                    };
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: null\r\nConnection: close\r\n\r\n",
                        guide.len(),
                    )?;
                    return stream.write_all(guide.as_bytes());
                }
                ("GET", "programs") => {
                    let date = if query.is_empty() {
                        None
                    } else {
                        query.strip_prefix("date=")
                    };
                    if !query.is_empty() && !date.is_some_and(valid_month_day) {
                        return respond(&mut stream, 400, "text/plain", b"expected date=MM-DD");
                    }
                    return respond(
                        &mut stream,
                        200,
                        "application/json",
                        station.catalog(peer, date).to_string().as_bytes(),
                    );
                }
                ("POST", "control") if query.is_empty() => {
                    if !station.control_allowed(peer) {
                        return respond(&mut stream, 403, "text/plain", b"receiver not approved");
                    }
                    let sep = buf[..n]
                        .windows(4)
                        .position(|part| part == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    let mut lengths = req
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.is_empty())
                        .filter_map(|line| line.split_once(':'))
                        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
                    let length = lengths
                        .next()
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
                    let json = req
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.is_empty())
                        .filter_map(|line| line.split_once(':'))
                        .any(|(name, value)| {
                            name.eq_ignore_ascii_case("content-type")
                                && value.trim().eq_ignore_ascii_case("application/json")
                        });
                    let browser_or_chunked = req
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.is_empty())
                        .filter_map(|line| line.split_once(':'))
                        .any(|(name, _)| {
                            ["origin", "transfer-encoding"]
                                .iter()
                                .any(|header| name.eq_ignore_ascii_case(header))
                        });
                    let Some(length) = length.filter(|len| {
                        (1..=1024).contains(len)
                            && lengths.next().is_none()
                            && json
                            && !browser_or_chunked
                            && n - sep <= *len
                    }) else {
                        return respond(&mut stream, 400, "text/plain", b"invalid control request");
                    };
                    let mut body = vec![0; length];
                    body[..n - sep].copy_from_slice(&buf[sep..n]);
                    stream.read_exact(&mut body[n - sep..])?;
                    let Ok(request) = serde_json::from_slice(&body) else {
                        return respond(&mut stream, 400, "text/plain", b"invalid control action");
                    };
                    let code = station.submit(peer, request);
                    return respond(
                        &mut stream,
                        code,
                        "text/plain",
                        if code == 200 {
                            b"accepted"
                        } else {
                            b"control declined"
                        },
                    );
                }
                _ => return respond(&mut stream, 405, "text/plain", b"method not allowed"),
            }
        }
    }
    if let Some(id) = path
        .split('?')
        .next()
        .unwrap_or("/")
        .strip_prefix("/lancast/media/")
    {
        if let Some(station) = station {
            let range = req
                .lines()
                .skip(1)
                .take_while(|line| !line.is_empty())
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("range"))
                .map(|(_, value)| value.trim());
            let id = if media_only {
                id.split_once('.').map_or(id, |(id, _)| id)
            } else {
                id
            };
            return station.serve(stream, id, method, range);
        }
        return respond(&mut stream, 404, "text/plain", b"not found");
    }
    if method != "GET" && method != "HEAD" {
        return respond(&mut stream, 405, "text/plain", b"method not allowed");
    }
    let rel = path.split('?').next().unwrap_or("/");
    let rel = percent_decode(rel);
    let file = safe_join(root, &rel);
    let file = match file {
        Some(p) => p,
        None => return respond(&mut stream, 400, "text/plain", b"bad path"),
    };
    let path = if file.is_dir() {
        let idx = file.join("index.html");
        if idx.is_file() {
            idx
        } else {
            return respond(&mut stream, 404, "text/plain", b"not found");
        }
    } else {
        file
    };
    if !path.is_file() {
        return respond(&mut stream, 404, "text/plain", b"not found");
    }
    let data = fs::read(&path)?;
    let ctype = content_type(&path);
    if method == "HEAD" {
        return respond_headers(&mut stream, 200, ctype, data.len(), true);
    }
    respond(&mut stream, 200, ctype, &data)
}

fn valid_month_day(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b'-'
        || [0, 1, 3, 4]
            .into_iter()
            .any(|index| !bytes[index].is_ascii_digit())
    {
        return false;
    }
    let month = date[..2].parse::<usize>().unwrap();
    let day = date[3..].parse::<u8>().unwrap();
    [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
        .get(month.wrapping_sub(1))
        .is_some_and(|last| (1..=*last).contains(&day))
}

fn safe_join(root: &Path, url_path: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    let trimmed = url_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(out);
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => return None,
        }
    }
    let canon = fs::canonicalize(&out).ok()?;
    if canon.starts_with(root) {
        Some(canon)
    } else {
        None
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (from_hex(b[i + 1]), from_hex(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "md" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "pls" => "audio/x-scpls",
        "m3u" | "m3u8" => "application/vnd.apple.mpegurl",
        _ => "application/octet-stream",
    }
}

fn respond(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    respond_headers(stream, code, ctype, body.len(), false)?;
    stream.write_all(body)?;
    Ok(())
}

fn respond_headers(
    stream: &mut TcpStream,
    code: u16,
    ctype: &str,
    len: usize,
    headers_only: bool,
) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let hdr = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {len}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n"
    );
    stream.write_all(hdr.as_bytes())?;
    let _ = headers_only;
    Ok(())
}
