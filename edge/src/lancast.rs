use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ct_music_core::{lan, schedule, sync};
use ct_music_lan::{mono_ms, CastHub, Link, Server};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    schedule: PathBuf,
    media_root: PathBuf,
    media_origin: String,
    host: String,
    name: String,
    fallback: String,
    playlists: BTreeMap<String, Vec<Media>>,
}

#[derive(Deserialize)]
struct Media {
    id: String,
    title: String,
    path: PathBuf,
    duration_ms: i64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn media_type(path: &Path) -> Option<(&'static str, &'static str)> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => Some(("video/mp4", "movie")),
        "mp3" => Some(("audio/mpeg", "track")),
        "flac" => Some(("audio/flac", "track")),
        "ogg" => Some(("audio/ogg", "track")),
        "m4a" => Some(("audio/mp4", "track")),
        "wav" => Some(("audio/wav", "track")),
        _ => None,
    }
}

pub struct Station {
    config: Config,
    schedule: Vec<schedule::ScheduleBlock>,
    files: BTreeMap<String, PathBuf>,
    streams: Mutex<usize>,
}

impl Station {
    pub fn load(path: &Path) -> io::Result<Arc<Self>> {
        let config: Config = serde_json::from_reader(File::open(path)?)?;
        let schedule = schedule::parse_day_schedule(&fs::read_to_string(&config.schedule)?);
        if schedule.is_empty()
            || schedule
                .windows(2)
                .any(|pair| pair[0].minutes == pair[1].minutes)
            || schedule.iter().any(|slot| {
                slot.action != "play"
                    || !slot.stop.is_empty()
                    || slot
                        .playlists
                        .iter()
                        .any(|list| !list.src.strip_prefix("local:").is_some_and(valid_id))
            })
        {
            return Err(invalid("LANcast needs unique local daily play slots"));
        }
        let local_origin = config
            .media_origin
            .strip_prefix("http://")
            .or_else(|| config.media_origin.strip_prefix("https://"));
        if !local_origin.is_some_and(|address| {
            !address.is_empty()
                && address
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".-:".contains(&byte))
        }) || !valid_id(&config.host)
            || config.name.is_empty()
            || config.name.len() > 100
        {
            return Err(invalid("Invalid media origin or station identity"));
        }
        if !config
            .playlists
            .get(&config.fallback)
            .is_some_and(|rows| !rows.is_empty())
        {
            return Err(invalid("Set a local fallback playlist"));
        }
        let mut files = BTreeMap::new();
        for item in config.playlists.values().flatten() {
            if !valid_id(&item.id)
                || item.title.is_empty()
                || item.title.len() > 300
                || !(1..=86_400_000).contains(&item.duration_ms)
                || media_type(&item.path).is_none()
                || !item
                    .path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(invalid("Invalid LANcast media entry"));
            }
            let existing = files.insert(item.id.clone(), item.path.clone());
            if existing.is_some_and(|path| path != item.path) {
                return Err(invalid("A media ID refers to multiple paths"));
            }
        }
        if config.playlists.values().any(|rows| rows.len() > 512) {
            return Err(invalid("LANcast playlists may contain up to 512 entries"));
        }
        Ok(Arc::new(Self {
            config,
            schedule,
            files,
            streams: Mutex::new(0),
        }))
    }

    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        let http = Server::start(Arc::new(CastHub::default()))?;
        // Scheduled programming is read-only. The shared Link still answers clock pings.
        let link = Link::open(|_| {})?;
        let station = self.clone();
        std::thread::Builder::new()
            .name("relay-lancast".into())
            .spawn(move || station.run(http, link))?;
        Ok(())
    }

    fn path(&self, relative: &Path) -> Option<PathBuf> {
        let root = self.config.media_root.canonicalize().ok()?;
        let path = root.join(relative).canonicalize().ok()?;
        (path.starts_with(&root) && path.is_file()).then_some(path)
    }

    fn queue(&self, slot: &schedule::ScheduleBlock, day: i64) -> Vec<lan::QueueTrack> {
        let as_tracks = |rows: &[Media]| {
            rows.iter()
                .filter_map(|row| {
                    self.path(&row.path)?;
                    let (_, kind) = media_type(&row.path)?;
                    Some(lan::QueueTrack {
                        id: row.id.clone(),
                        title: row.title.clone(),
                        url: format!("{}/lancast/media/{}", self.config.media_origin, row.id),
                        dur: row.duration_ms,
                        content_kind: kind.into(),
                        ..Default::default()
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut choices = slot
            .playlists
            .iter()
            .filter_map(|list| self.config.playlists.get(list.src.strip_prefix("local:")?))
            .map(|rows| as_tracks(rows))
            .filter(|rows| !rows.is_empty())
            .collect::<Vec<_>>();

        if choices.is_empty() {
            return as_tracks(&self.config.playlists[&self.config.fallback]);
        }
        let choice = if slot.random {
            day.rem_euclid(choices.len() as i64) as usize
        } else {
            0
        };
        choices.swap_remove(choice)
    }

    fn run(&self, http: Server, link: Link) {
        let mut previous = None;
        let mut queue = lan::Queue::default();
        let mut checked = -30_000;
        loop {
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let tick = mono_ms();
            let (day, millis) = clock(wall);
            let slot = &self.schedule
                [schedule::live_slot(&self.schedule, (millis / 60_000) as u32).unwrap()];
            let start = i64::from(slot.minutes) * 60_000;
            let slot_day = day - i64::from(millis < start);
            let key = (slot_day, slot.minutes);
            let elapsed = (millis - start).rem_euclid(86_400_000);
            let mut queue_changed = false;
            if previous != Some(key) || tick - checked >= 30_000 {
                checked = tick;
                let tracks = self.queue(slot, slot_day);
                if previous != Some(key) || queue.tracks != tracks {
                    queue.gen = wall.max(queue.gen + 1);
                    queue.title = format!("{} · {}", self.config.name, slot.at);
                    queue.tracks = tracks;
                    queue_changed = true;
                }
                previous = Some(key);
            }
            let current = position(&queue.tracks, elapsed);
            let index = current.map_or(0, |(index, _)| index as i64);
            if queue_changed || queue.index != index {
                queue.index = index;
                http.set_queue(&queue);
            }
            let mut state = lan::State {
                host: self.config.host.clone(),
                name: self.config.name.clone(),
                mode: "sync".into(),
                idx: index,
                at: tick,
                qgen: queue.gen,
                slot: slot.at.clone(),
                ..Default::default()
            };
            if let Some((index, pos)) = current {
                let track = &queue.tracks[index];
                state.url = track.url.clone();
                state.title = track.title.clone();
                state.content_kind = track.content_kind.clone();
                state.pos = pos;
                state.started_at = wall - pos;
                state.playing = true;
            }
            link.broadcast(&state.to_json());
            std::thread::sleep(Duration::from_millis(lan::ANNOUNCE_MS as u64));
        }
    }

    pub fn serve(
        &self,
        mut out: TcpStream,
        id: &str,
        method: &str,
        range: Option<&str>,
    ) -> io::Result<()> {
        if !matches!(method, "GET" | "HEAD") {
            return reply(&mut out, "405 Method Not Allowed", "");
        }
        if !sync::is_lan_addr(out.peer_addr()?.ip()) {
            return reply(&mut out, "404 Not Found", "");
        }
        let Some(path) = self.files.get(id).and_then(|path| self.path(path)) else {
            return reply(&mut out, "404 Not Found", "");
        };
        let mut file = File::open(&path)?;
        let size = file.metadata()?.len();
        if size == 0 {
            return reply(&mut out, "404 Not Found", "");
        }
        let (start, end, status) = match range {
            None => (0, size - 1, "200 OK"),
            Some(range) => match byte_range(range, size) {
                Some((start, end)) => (start, end, "206 Partial Content"),
                None => {
                    return reply(
                        &mut out,
                        "416 Range Not Satisfiable",
                        &format!("Content-Range: bytes */{size}\r\n"),
                    )
                }
            },
        };
        let mut count = self
            .streams
            .lock()
            .map_err(|_| io::Error::other("media counter unavailable"))?;
        if *count >= 6 {
            return reply(&mut out, "503 Service Unavailable", "");
        }
        *count += 1;
        drop(count);
        let result = (|| {
            let len = end - start + 1;
            let mime = media_type(&self.files[id]).expect("validated media type").0;
            let content_range = if range.is_some() {
                format!("Content-Range: bytes {start}-{end}/{size}\r\n")
            } else {
                String::new()
            };
            out.set_write_timeout(Some(Duration::from_secs(15)))?;
            write!(out, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\n{content_range}Connection: close\r\n\r\n")?;
            if method == "GET" {
                file.seek(SeekFrom::Start(start))?;
                io::copy(&mut file.take(len), &mut out)?;
            }
            Ok(())
        })();
        *self
            .streams
            .lock()
            .map_err(|_| io::Error::other("media counter unavailable"))? -= 1;
        result
    }
}

fn reply(out: &mut TcpStream, status: &str, extra: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn byte_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let count = end.parse::<u64>().ok()?.min(size);
        return (count > 0).then(|| (size - count, size - 1));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

fn clock(epoch_ms: i64) -> (i64, i64) {
    let seconds = (epoch_ms / 1000) as libc::time_t;
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut local) }.is_null() {
        return (epoch_ms / 86_400_000, epoch_ms.rem_euclid(86_400_000));
    }
    // Convert the local clock to a calendar day and milliseconds since local midnight.
    let within = i64::from(local.tm_hour * 3600 + local.tm_min * 60 + local.tm_sec);
    let day = (epoch_ms / 1000 + local.tm_gmtoff as i64 - within).div_euclid(86_400);
    (day, within * 1000 + epoch_ms % 1000)
}

fn position(tracks: &[lan::QueueTrack], elapsed: i64) -> Option<(usize, i64)> {
    let total = tracks.iter().map(|track| track.dur).sum::<i64>();
    if total == 0 {
        return None;
    }
    let mut pos = elapsed.rem_euclid(total);
    for (index, track) in tracks.iter().enumerate() {
        if pos < track.dur {
            return Some((index, pos));
        }
        pos -= track.dur;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_advances_and_repeats_in_the_same_slot() {
        let tracks = [
            lan::QueueTrack {
                dur: 8_000,
                ..Default::default()
            },
            lan::QueueTrack {
                dur: 12_000,
                content_kind: "movie".into(),
                ..Default::default()
            },
            lan::QueueTrack {
                dur: 5_000,
                ..Default::default()
            },
        ];
        assert_eq!(position(&tracks, 0), Some((0, 0)));
        assert_eq!(position(&tracks, 8_001), Some((1, 1)));
        assert_eq!(position(&tracks, 20_100), Some((2, 100)));
        assert_eq!(position(&tracks, 25_200), Some((0, 200)));
        assert_eq!(position(&[], 999), None);
    }

    #[test]
    fn seek_ranges_are_bounded() {
        assert_eq!(byte_range("bytes=8-40", 16), Some((8, 15)));
        assert_eq!(byte_range("bytes=-4", 16), Some((12, 15)));
        assert_eq!(byte_range("bytes=16-", 16), None);
        assert_eq!(byte_range("bytes=0-1,8-9", 16), None);
        assert_eq!(byte_range("bytes=-0", 16), None);
    }
}
