//! Private staging and catalog publication for passkey-approved Music imports.
use super::mcp_taste::{music_add_track, McpCaller};
use crate::{
    clevos_auth::{now_secs, random_bytes},
    git::repo::read_file_from_repo,
    types::AppState,
};
use anyhow::{anyhow, ensure, Result};
use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path as FsPath, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub const REPO: &str = "clevos-music";
pub const BRANCH: &str = "main";
pub const TOOLS: [&str; 4] = [
    "music_import_sources",
    "music_import_prepare",
    "music_import_batch",
    "music_import_status",
];
const MAX_AUDIO: u64 = 100 * 1024 * 1024;
const TICKET_SECS: u64 = 600;
const STAGED_SECS: u64 = 86_400;
static CONTROL: Mutex<()> = Mutex::new(());

enum MediaStorage {
    Remote { url: reqwest::Url, key: String },
    StagingDisk(PathBuf),
}

struct Config {
    staging: PathBuf,
    storage: MediaStorage,
    cdn: reqwest::Url,
}

fn https_setting(name: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(&std::env::var(name).ok()?).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().ends_with('/'))
    .then_some(url)
}

impl Config {
    fn load() -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        let staging = PathBuf::from(std::env::var("RELAY_MUSIC_IMPORT_STAGING").ok()?);
        let metadata = fs::symlink_metadata(&staging).ok()?;
        if !staging.is_absolute()
            || !metadata.is_dir()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return None;
        }
        let cdn = https_setting("RELAY_MUSIC_IMPORT_CDN_URL")?;
        let storage = if std::env::var("RELAY_MUSIC_STAGING").as_deref() == Ok("1") {
            let path = PathBuf::from(std::env::var("RELAY_MUSIC_IMPORT_LOCAL_MEDIA_DIR").ok()?);
            if cdn.as_str() != "https://music-stage.pub1.relaygateway.net/media/"
                || !path.is_absolute()
                || !fs::symlink_metadata(&path).ok()?.is_dir()
            {
                return None;
            }
            MediaStorage::StagingDisk(path)
        } else {
            let key = std::env::var("RELAY_MUSIC_IMPORT_STORAGE_KEY").ok()?;
            if key.is_empty() {
                return None;
            }
            MediaStorage::Remote {
                url: https_setting("RELAY_MUSIC_IMPORT_STORAGE_URL")?,
                key,
            }
        };
        Some(Self {
            staging,
            storage,
            cdn,
        })
    }
}

pub fn enabled(repo: &str, branch: &str) -> bool {
    repo == REPO && branch == BRANCH && Config::load().is_some()
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Audio {
    content_type: String,
    size: u64,
    sha256: String,
    duration_ms: u64,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Metadata {
    title: String,
    artist: String,
    album: String,
    album_artist: Option<String>,
    disc: Option<u32>,
    track: Option<u32>,
    year: Option<u32>,
}

#[derive(Deserialize, Serialize)]
struct Stage {
    owner: String,
    id: String,
    receipt: String,
    issued: u64,
    audio: Audio,
    metadata: Metadata,
}

fn lower_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn import_id(value: &Value) -> Result<&str> {
    let id = value
        .as_str()
        .ok_or_else(|| anyhow!("import_id required"))?;
    ensure!(
        id.len() == 36
            && id
                .split('-')
                .zip([8, 4, 4, 4, 12])
                .all(|(part, len)| lower_hex(part, len))
            && id.bytes().filter(|b| *b == b'-').count() == 4,
        "invalid import_id"
    );
    Ok(id)
}

fn ext(content_type: &str) -> Option<&'static str> {
    Some(match content_type {
        "audio/mpeg" => "mp3",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/wav" => "wav",
        "audio/ogg" => "ogg",
        _ => return None,
    })
}

fn matches_audio(content_type: &str, data: &[u8]) -> bool {
    match content_type {
        "audio/mpeg" => {
            data.starts_with(b"ID3")
                || data
                    .get(..2)
                    .is_some_and(|h| h[0] == 0xff && h[1] & 0xe6 >= 0xe2)
        }
        "audio/flac" => data.starts_with(b"fLaC"),
        "audio/mp4" => data.get(4..8) == Some(b"ftyp"),
        "audio/aac" => data
            .get(..2)
            .is_some_and(|h| h[0] == 0xff && h[1] & 0xf6 == 0xf0),
        "audio/wav" => data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE"),
        "audio/ogg" => data.starts_with(b"OggS") && data.windows(7).any(|w| w == b"\x01vorbis"),
        _ => false,
    }
}

fn load<T: serde::de::DeserializeOwned>(path: &FsPath) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn save<T: Serialize>(path: &FsPath, value: &T) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", hex::encode(random_bytes(12))));
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let bytes = serde_json::to_vec(value)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let result = fs::rename(&temp, path);
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(result?)
}

impl Stage {
    fn index_path(dir: &FsPath, owner: &str, id: &str) -> PathBuf {
        let key = hex::encode(Sha256::digest(format!("{owner}:{id}")));
        dir.join(format!("{key}.index"))
    }

    fn ticket_path(dir: &FsPath, receipt: &str) -> PathBuf {
        // The raw capability must not appear in filenames or the catalog.
        dir.join(format!("{}.ticket", hex::encode(Sha256::digest(receipt))))
    }

    fn audio_path(&self, dir: &FsPath) -> PathBuf {
        Self::ticket_path(dir, &self.receipt).with_extension("audio")
    }

    fn current(dir: &FsPath, owner: &str, id: &str) -> Option<Self> {
        let stage: Self = load(&Self::index_path(dir, owner, id))?;
        (stage.owner == owner && stage.id == id).then_some(stage)
    }

    fn media_path(&self) -> Result<String> {
        let extension =
            ext(&self.audio.content_type).ok_or_else(|| anyhow!("unsupported audio"))?;
        Ok(format!("imports/{}.{extension}", self.audio.sha256))
    }
}

fn prepare(state: &AppState, config: &Config, owner: &str, args: &Value) -> Result<Value> {
    let id = import_id(&args["import_id"])?;
    let audio: Audio = serde_json::from_value(args["audio"].clone())?;
    let metadata: Metadata = serde_json::from_value(args["metadata"].clone())?;
    ensure!(
        audio.size > 0
            && audio.size <= MAX_AUDIO
            && lower_hex(&audio.sha256, 64)
            && audio.duration_ms > 0
            && ext(&audio.content_type).is_some(),
        "invalid audio metadata"
    );
    for tag in [&metadata.title, &metadata.artist, &metadata.album] {
        let tag = tag.trim();
        ensure!(
            !tag.is_empty()
                && tag.chars().count() <= 240
                && !tag.chars().any(char::is_control)
                && !matches!(
                    tag.to_ascii_lowercase().as_str(),
                    "unknown" | "unknown artist" | "unknown album" | "unknown title"
                ),
            "title, artist and album are required"
        );
    }
    if let Some(tag) = &metadata.album_artist {
        ensure!(
            tag.chars().count() <= 240 && !tag.chars().any(char::is_control),
            "invalid album artist"
        );
    }
    let now = now_secs().max(0) as u64;
    let dir = &config.staging;
    if let Some(previous) = Stage::current(dir, owner, id) {
        ensure!(
            previous.audio == audio && previous.metadata == metadata,
            "import ID was used for different content"
        );
        if let Some(track) = catalog_id(state, &previous) {
            return Ok(json!({"status":"indexed", "ref":format!("{REPO}:{track}")}));
        }
        if previous.audio_path(dir).is_file() {
            return Ok(json!({"status":"uploaded", "receipt":previous.receipt}));
        }
        if now <= previous.issued + TICKET_SECS {
            return Ok(upload_required(&previous));
        }
    }
    // Limit outstanding tickets and remove only stale private files owned by this feature.
    let mut pending = 0;
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let Some(kind) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !matches!(kind, "ticket" | "audio" | "part") {
            continue;
        }
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > STAGED_SECS)
        {
            let _ = fs::remove_file(&path);
        } else if kind == "ticket" {
            pending += 1;
        }
    }
    ensure!(pending < 20, "music staging is full");
    let stage = Stage {
        owner: owner.into(),
        id: id.into(),
        receipt: hex::encode(random_bytes(32)),
        issued: now,
        audio,
        metadata,
    };
    save(&Stage::ticket_path(dir, &stage.receipt), &stage)?;
    save(&Stage::index_path(dir, owner, id), &stage)?;
    Ok(upload_required(&stage))
}

fn upload_required(stage: &Stage) -> Value {
    json!({
        "status":"upload_required", "receipt":stage.receipt,
        "upload_url":"/api/music-import/upload"
    })
}

pub async fn upload(State(state): State<AppState>, headers: HeaderMap, body: Body) -> StatusCode {
    let Some(receipt) = headers
        .get("X-Relay-Upload-Receipt")
        .and_then(|value| value.to_str().ok())
    else {
        return StatusCode::NOT_FOUND;
    };
    if !crate::helpers::host_is_node_ops_api(state.node_fqdn.as_deref(), &headers)
        || !lower_hex(receipt, 64)
    {
        return StatusCode::NOT_FOUND;
    }
    let Some(config) = Config::load() else {
        return StatusCode::NOT_FOUND;
    };
    let Some(stage): Option<Stage> = load(&Stage::ticket_path(&config.staging, receipt)) else {
        return StatusCode::NOT_FOUND;
    };
    let now = now_secs().max(0) as u64;
    if stage.issued + TICKET_SECS < now {
        return StatusCode::GONE;
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|n| n.parse::<u64>().ok())
        != Some(stage.audio.size)
        || headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            != Some(stage.audio.content_type.as_str())
    {
        return StatusCode::BAD_REQUEST;
    }
    let destination = stage.audio_path(&config.staging);
    if destination.is_file() {
        return StatusCode::NO_CONTENT;
    }
    // One writer per ticket. The temporary file is private and never advertised to the CDN.
    let temp = destination.with_extension("part");
    let Ok(mut file) = tokio::fs::OpenOptions::new()
        .mode(0o600)
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
    else {
        return StatusCode::CONFLICT;
    };
    let result = tokio::time::timeout(Duration::from_secs(230), async {
        use futures_util::StreamExt;
        let mut stream = body.into_data_stream();
        let mut hash = Sha256::new();
        let mut len = 0;
        let mut prefix = Vec::with_capacity(512);
        while let Some(chunk) = stream.next().await {
            let data = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
            len += data.len() as u64;
            if len > stage.audio.size {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            prefix.extend_from_slice(&data[..data.len().min(512 - prefix.len())]);
            file.write_all(&data)
                .await
                .map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
            hash.update(&data);
        }
        if len != stage.audio.size
            || hex::encode(hash.finalize()) != stage.audio.sha256
            || !matches_audio(&stage.audio.content_type, &prefix)
        {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        file.sync_all()
            .await
            .map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        tokio::fs::rename(&temp, destination)
            .await
            .map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await;
    let _ = tokio::fs::remove_file(temp).await;
    result
        .unwrap_or(Err(StatusCode::REQUEST_TIMEOUT))
        .unwrap_or_else(|status| status)
}

fn catalog_id(state: &AppState, stage: &Stage) -> Option<u64> {
    let meta = read_file_from_repo(
        &state.repo_path.join(format!("{REPO}.git")),
        BRANCH,
        &format!("data/import-{}/meta.yaml", stage.audio.sha256),
    )
    .ok()?;
    let metadata: serde_yaml::Value = serde_yaml::from_slice(&meta).ok()?;
    if metadata["content_sha256"].as_str() != Some(&stage.audio.sha256) {
        return None;
    }
    metadata["id"].as_u64()
}

fn publish_status(
    state: &AppState,
    client: &reqwest::blocking::Client,
    config: &Config,
    stage: &Stage,
) -> Result<Value> {
    let Some(track) = catalog_id(state, stage) else {
        return Ok(json!({"import_id":stage.id, "status":"queued"}));
    };
    let repository = state.repo_path.join(format!("{REPO}.git"));
    let indexed = crate::git::search_plugins::run_plugin_ordered(
        crate::git::search_plugins::PLUGIN_SQLITE,
        &repository,
        BRANCH,
        "index",
        Some(&json!({"id":track.to_string()})),
        None,
        Some(1),
        Default::default(),
    )
    .is_ok_and(|rows| !rows.is_empty());
    let playable = indexed
        && client
            .head(config.cdn.join(&stage.media_path()?)?)
            .send()
            .is_ok_and(|reply| reply.status().is_success());
    Ok(json!({
        "import_id":stage.id, "ref":format!("{REPO}:{track}"),
        "status":if playable { "available" } else { "indexed" }
    }))
}

fn publish_media(config: &Config, client: &reqwest::blocking::Client, stage: &Stage) -> Result<()> {
    let source = stage.audio_path(&config.staging);
    let path = stage.media_path()?;
    match &config.storage {
        MediaStorage::Remote { url, key } => {
            let audio = fs::File::open(source)?;
            let pushed = client
                .put(url.join(&path)?)
                .header("AccessKey", key)
                .header(header::CONTENT_TYPE, &stage.audio.content_type)
                .header(header::CONTENT_LENGTH, stage.audio.size)
                .body(reqwest::blocking::Body::sized(audio, stage.audio.size))
                .send()?;
            ensure!(
                pushed.status().is_success(),
                "media storage did not accept this upload"
            );
        }
        MediaStorage::StagingDisk(root) => {
            use std::os::unix::fs::OpenOptionsExt;
            let target = root.join(path);
            let temp = config
                .staging
                .join(format!("{}.publish", hex::encode(random_bytes(16))));
            let result = (|| -> Result<()> {
                let mut input = fs::File::open(source)?;
                let mut output = fs::OpenOptions::new()
                    .mode(0o644)
                    .write(true)
                    .create_new(true)
                    .open(&temp)?;
                std::io::copy(&mut input, &mut output)?;
                output.sync_all()?;
                fs::rename(&temp, target)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temp);
            }
            result?;
        }
    }
    Ok(())
}

fn finalize(
    state: &AppState,
    config: &Config,
    client: &reqwest::blocking::Client,
    stage: &Stage,
    caller: &McpCaller,
) -> Result<Value> {
    let audio_path = stage.audio_path(&config.staging);
    if catalog_id(state, stage).is_none() {
        publish_media(config, client, stage)?;
        let path = stage.media_path()?;
        let args = json!({
            "key":format!("import-{}", stage.audio.sha256), "title":stage.metadata.title,
            "artist":stage.metadata.artist, "album":stage.metadata.album, "album_artist":stage.metadata.album_artist,
            "disc":stage.metadata.disc, "track":stage.metadata.track, "year":stage.metadata.year,
            "path":path, "availability":"available", "duration_ms":stage.audio.duration_ms,
            "content_sha256":stage.audio.sha256
        });
        music_add_track(state, REPO, BRANCH, &args, caller)
            .map_err(|_| anyhow!("catalog commit could not be confirmed"))?;
    }
    let _ = fs::remove_file(audio_path);
    let _ = fs::remove_file(Stage::ticket_path(&config.staging, &stage.receipt));
    publish_status(state, client, config, stage)
}

pub fn call(state: &AppState, tool: &str, args: &Value, caller: &McpCaller) -> Result<Value> {
    let _lock = CONTROL
        .lock()
        .map_err(|_| anyhow!("import temporarily unavailable"))?;
    let config = Config::load().ok_or_else(|| anyhow!("import temporarily unavailable"))?;
    let owner = caller
        .account
        .as_deref()
        .ok_or_else(|| anyhow!("authorization_required"))?;
    if tool == TOOLS[0] {
        return Ok(json!({"sources":[{"id":REPO,"label":"Clevertree Music"}]}));
    }
    ensure!(args["source_id"] == REPO, "unapproved source");
    if tool == TOOLS[1] {
        return prepare(state, &config, owner, args);
    }
    let list = args[if tool == TOOLS[2] {
        "items"
    } else {
        "import_ids"
    }]
    .as_array()
    .filter(|items| (1..=10).contains(&items.len()))
    .ok_or_else(|| anyhow!("one to ten imports required"))?;
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?;
    let mut results = Vec::with_capacity(list.len());
    for entry in list {
        let id = import_id(if tool == TOOLS[2] {
            &entry["import_id"]
        } else {
            entry
        })?;
        let Some(stage) = Stage::current(&config.staging, owner, id) else {
            results.push(json!({"import_id":id,"status":"rejected"}));
            continue;
        };
        if tool == TOOLS[2] {
            if entry["receipt"].as_str() != Some(&stage.receipt)
                || (!stage.audio_path(&config.staging).is_file()
                    && catalog_id(state, &stage).is_none())
            {
                results.push(json!({"import_id":id,"status":"rejected"}));
                continue;
            }
            // Recover a committed import by its durable hash key before attempting any new write.
            results.push(finalize(state, &config, &client, &stage, caller)?);
        } else {
            results.push(publish_status(state, &client, &config, &stage)?);
        }
    }
    Ok(json!({"items":results}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_import_ids_and_upload_tickets_are_scoped() {
        let temp = tempfile::tempdir().unwrap();
        let state = AppState {
            repo_path: temp.path().into(),
            serve_context: crate::types::ServeContext::BareFleet,
            static_paths: Vec::new(),
            node_fqdn: None,
            relay_server_id: None,
            authorized_repos: None,
            parked_domains: None,
            features_manifest: None,
            git_ensure_bare_enabled: false,
            web_assets_repo: None,
            web_assets_branch: BRANCH.into(),
        };
        let config = Config {
            staging: temp.path().to_owned(),
            storage: MediaStorage::StagingDisk(temp.path().to_owned()),
            cdn: "https://cdn.example.test/".parse().unwrap(),
        };
        let id = "01234567-89ab-4def-8123-456789abcdef";
        let mut args = json!({
            "import_id":id, "metadata":{"title":"Fixture","artist":"Test artist","album":"Test album"},
            "audio":{"content_type":"audio/wav","sha256":"a".repeat(64),"size":44,"duration_ms":1}
        });
        let first = prepare(&state, &config, "owner", &args).unwrap();
        assert_eq!(first["upload_url"], "/api/music-import/upload");
        assert_eq!(
            prepare(&state, &config, "owner", &args).unwrap()["receipt"],
            first["receipt"]
        );
        assert!(Stage::current(temp.path(), "other", id).is_none());
        let other = prepare(&state, &config, "other", &args).unwrap();
        assert_ne!(other["receipt"], first["receipt"]);
        args["metadata"]["title"] = json!("Changed title");
        assert!(prepare(&state, &config, "owner", &args).is_err());
        args["import_id"] = json!("../../outside");
        assert!(prepare(&state, &config, "owner", &args).is_err());
    }

    #[test]
    fn mismatched_audio_headers_fail_validation() {
        assert!(matches_audio("audio/wav", b"RIFF0000WAVE"));
        assert!(!matches_audio("audio/wav", b"RIFF0000WEBP"));
        assert!(!matches_audio("audio/flac", b"ID3"));
    }
}
