use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ct_music_core::{lan, schedule, sync};
use ct_music_lan::{mono_ms, CastHub, Event, Link, Server};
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
    #[serde(default)]
    calendar: BTreeMap<String, Vec<Media>>,
    #[serde(default)]
    song_controllers: Vec<IpAddr>,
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
                !matches!(slot.action.as_str(), "play" | "mix" | "once")
                    || (slot.action == "once" && slot.playlists.len() != 2)
                    || !slot.stop.is_empty()
                    || slot
                        .playlists
                        .iter()
                        .any(|list| !list.src.strip_prefix("local:").is_some_and(valid_id))
            })
        {
            return Err(invalid(
                "LANcast needs unique local daily slots and two playlists for a once slot",
            ));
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
        if config.song_controllers.len() > 32
            || config
                .song_controllers
                .iter()
                .any(|ip| !matches!(ip, IpAddr::V4(addr) if addr.is_private()))
        {
            return Err(invalid("Song controllers must be private IPv4 addresses"));
        }
        let mut files = BTreeMap::new();
        for item in config
            .playlists
            .values()
            .chain(config.calendar.values())
            .flatten()
        {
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
        if config
            .playlists
            .values()
            .chain(config.calendar.values())
            .any(|rows| rows.len() > 512)
            || config.calendar.len() > 366
        {
            return Err(invalid("LANcast playlists may contain up to 512 entries"));
        }
        Ok(Arc::new(Self {
            config,
            schedule,
            files,
            streams: Mutex::new(0),
        }))
    }

    pub fn preview(&self, time: &str) -> io::Result<serde_json::Value> {
        let (hour, minute) = time
            .split_once(':')
            .ok_or_else(|| invalid("Expected HH:MM"))?;
        let hour = hour
            .parse::<u32>()
            .ok()
            .filter(|h| *h < 24)
            .ok_or_else(|| invalid("Invalid hour"))?;
        let minute = minute
            .parse::<u32>()
            .ok()
            .filter(|m| *m < 60)
            .ok_or_else(|| invalid("Invalid minute"))?;
        let minutes = hour * 60 + minute;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let (day, _) = clock(now);
        let mut cached = BTreeMap::new();
        let (slot, slot_day, offset) = self.timing(day, i64::from(minutes) * 60_000, &mut cached);
        let program = cached
            .entry((slot_day, slot))
            .or_insert_with(|| self.program(&self.schedule[slot], slot_day));
        let (tracks, title, offset) = program.at(offset);
        let current = position(tracks, offset).map(|(i, _)| &tracks[i]);
        Ok(serde_json::json!({
            "time": time, "slot": self.schedule[slot].at, "program": title,
            "track": current.map(|item| &item.title),
            "kind": current.map(|item| &item.content_kind),
            "tracks": tracks.len(),
            "once_minutes": program.intro.iter().map(|item| item.dur).sum::<i64>() / 60_000
        }))
    }

    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        let http = Server::start(Arc::new(CastHub::default()))?;
        let controllers = self.config.song_controllers.clone();
        let (commands, receiver) = mpsc::sync_channel(8);
        let link = Link::open(move |event| {
            if let Event::Cmd(cmd, from) = event {
                if matches!(cmd, lan::Cmd::Next | lan::Cmd::Prev) && controllers.contains(&from) {
                    let _ = commands.try_send(cmd);
                }
            }
        })?;
        let station = self.clone();
        std::thread::Builder::new()
            .name("relay-lancast".into())
            .spawn(move || station.run(http, link, receiver))?;
        Ok(())
    }

    fn path(&self, relative: &Path) -> Option<PathBuf> {
        let root = self.config.media_root.canonicalize().ok()?;
        let path = root.join(relative).canonicalize().ok()?;
        (path.starts_with(&root) && path.is_file()).then_some(path)
    }

    fn tracks(&self, rows: &[Media]) -> Vec<lan::QueueTrack> {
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
            .collect()
    }

    fn program(&self, slot: &schedule::ScheduleBlock, day: i64) -> Program {
        let mut choices = slot
            .playlists
            .iter()
            .map(|list| {
                let id = list.src.strip_prefix("local:").unwrap_or_default();
                let entries = if id == "year-catalog" {
                    self.config.calendar.get(&calendar_date(day))
                } else {
                    self.config.playlists.get(id)
                };
                (
                    list.title.clone(),
                    entries.map_or_else(Vec::new, |rows| self.tracks(rows)),
                )
            })
            .collect::<Vec<_>>();
        let fallback = || self.tracks(&self.config.playlists[&self.config.fallback]);
        if slot.action == "once" {
            let (after_title, mut after) = choices.pop().unwrap();
            let (title, intro) = choices.pop().unwrap();
            if after.is_empty() {
                after = fallback();
            }
            return Program {
                intro,
                after,
                title,
                after_title,
            };
        }

        choices.retain(|(_, rows)| !rows.is_empty());
        let (title, after) = if choices.is_empty() {
            ("Local fallback".into(), fallback())
        } else if slot.action == "mix" && choices.len() > 1 {
            let title = choices
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            let mut merged = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let longest = choices
                .iter()
                .map(|(_, rows)| rows.len())
                .max()
                .unwrap_or_default();
            for index in 0..longest {
                for (_, rows) in &choices {
                    if let Some(row) = rows.get(index).filter(|row| seen.insert(row.id.clone())) {
                        merged.push(row.clone());
                    }
                }
            }
            (title, merged)
        } else {
            let choice = if slot.random {
                day.rem_euclid(choices.len() as i64) as usize
            } else {
                0
            };
            choices.swap_remove(choice)
        };
        Program {
            after,
            after_title: title,
            ..Default::default()
        }
    }

    /// Use the normal wall-clock slot except while the most recent once program is still playing.
    /// When it overruns, the scheduled successor starts at position zero after the last movie.
    fn timing(
        &self,
        day: i64,
        millis: i64,
        cached: &mut BTreeMap<(i64, usize), Program>,
    ) -> (usize, i64, i64) {
        let minutes = (millis / 60_000) as u32;
        let index = schedule::live_slot(&self.schedule, minutes).unwrap();
        let slot = &self.schedule[index];
        let slot_day = day - i64::from(minutes < slot.minutes);
        let now = day * 86_400_000 + millis;
        let start = slot_day * 86_400_000 + i64::from(slot.minutes) * 60_000;
        let recent = self
            .schedule
            .iter()
            .rposition(|s| s.action == "once" && s.minutes <= minutes)
            .map(|i| (day, i))
            .or_else(|| {
                self.schedule
                    .iter()
                    .rposition(|s| s.action == "once")
                    .map(|i| (day - 1, i))
            });
        if let Some((movie_day, movie_index)) = recent {
            let movie_slot = &self.schedule[movie_index];
            let movie_start = movie_day * 86_400_000 + i64::from(movie_slot.minutes) * 60_000;
            if movie_start < start {
                let movie = cached
                    .entry((movie_day, movie_index))
                    .or_insert_with(|| self.program(movie_slot, movie_day));
                let movie_end =
                    movie_start + movie.intro.iter().map(|track| track.dur).sum::<i64>();
                if now < movie_end {
                    return (movie_index, movie_day, now - movie_start);
                }
                return (index, slot_day, now - start.max(movie_end));
            }
        }
        (index, slot_day, now - start)
    }

    fn run(&self, http: Server, link: Link, commands: Receiver<lan::Cmd>) {
        let mut previous = None;
        let mut queue = lan::Queue::default();
        let mut checked = -30_000;
        let mut cached = BTreeMap::new();
        let mut override_at: Option<(i64, i64)> = None;
        loop {
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let tick = mono_ms();
            let (day, millis) = clock(wall);
            if tick - checked >= 30_000 {
                checked = tick;
                cached.clear();
            }
            let (index, slot_day, elapsed) = self.timing(day, millis, &mut cached);
            let slot = &self.schedule[index];
            let key = (slot_day, slot.minutes);
            let program = cached
                .entry((slot_day, index))
                .or_insert_with(|| self.program(slot, slot_day));
            let (tracks, title, offset) = program.at(elapsed);
            let title = format!("{} · {} · {}", self.config.name, slot.at, title);
            let queue_changed =
                previous != Some(key) || queue.tracks != tracks || queue.title != title;
            if queue_changed {
                queue.gen = wall.max(queue.gen + 1);
                queue.title = title;
                queue.tracks = tracks.to_vec();
                override_at = None;
            }
            previous = Some(key);
            let mut current = position(
                &queue.tracks,
                override_at.map_or(offset, |(at, point)| point + (tick - at)),
            );
            // At a schedule boundary a receiver may still be showing the previous queue.
            // Discard those commands, then accept at most one change per announcement.
            let cmd = commands.try_iter().take(8).last();
            if !queue_changed {
                if let (Some(cmd), Some((index, _))) = (cmd, current) {
                    if let Some((target, start)) = navigate_song(&queue.tracks, index, cmd) {
                        override_at = Some((tick, start));
                        current = Some((target, 0));
                    }
                }
            }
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
    let seconds = (epoch_ms / 1000) as _;
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut local) }.is_null() {
        return (epoch_ms / 86_400_000, epoch_ms.rem_euclid(86_400_000));
    }
    // Convert the local clock to a calendar day and milliseconds since local midnight.
    let within = i64::from(local.tm_hour * 3600 + local.tm_min * 60 + local.tm_sec);
    let day = (epoch_ms / 1000 + local.tm_gmtoff as i64 - within).div_euclid(86_400);
    (day, within * 1000 + epoch_ms % 1000)
}

#[derive(Default)]
struct Program {
    intro: Vec<lan::QueueTrack>,
    after: Vec<lan::QueueTrack>,
    title: String,
    after_title: String,
}

impl Program {
    fn at(&self, elapsed: i64) -> (&[lan::QueueTrack], &str, i64) {
        let duration: i64 = self.intro.iter().map(|track| track.dur).sum();
        if elapsed < duration {
            (&self.intro, &self.title, elapsed)
        } else {
            (&self.after, &self.after_title, elapsed - duration)
        }
    }
}

fn calendar_date(day: i64) -> String {
    let seconds = (day * 86_400) as _;
    let mut date: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&seconds, &mut date) }.is_null() {
        return String::new();
    }
    format!("{:02}-{:02}", date.tm_mon + 1, date.tm_mday)
}

fn navigate_song(tracks: &[lan::QueueTrack], index: usize, cmd: lan::Cmd) -> Option<(usize, i64)> {
    if tracks.len() < 2 || tracks.get(index)?.content_kind != "track" {
        return None;
    }
    let target = match cmd {
        lan::Cmd::Next => (index + 1) % tracks.len(),
        lan::Cmd::Prev => index.checked_sub(1).unwrap_or(tracks.len() - 1),
        _ => return None,
    };
    if tracks[target].content_kind != "track" {
        return None;
    }
    Some((target, tracks[..target].iter().map(|item| item.dur).sum()))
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
    fn evening_movies_run_once_then_ambient_without_waiting_for_a_new_slot() {
        let track = |id: &str, dur| lan::QueueTrack {
            id: id.into(),
            dur,
            ..Default::default()
        };
        let program = Program {
            intro: vec![track("first", 8_000), track("second", 11_000)],
            after: vec![track("ambient", 25_000)],
            title: "Movies".into(),
            after_title: "Ambient".into(),
        };
        let (tracks, _, offset) = program.at(8_001);
        assert_eq!(position(tracks, offset), Some((1, 1)));
        let (tracks, title, offset) = program.at(19_001);
        assert_eq!(
            (&tracks[0].id[..], title, offset),
            ("ambient", "Ambient", 1)
        );
        let no_movies = Program {
            intro: Vec::new(),
            ..program
        };
        let (tracks, _, _) = no_movies.at(0);
        assert_eq!(tracks[0].id, "ambient");
    }

    #[test]
    fn calendar_keys_use_the_civil_date() {
        assert_eq!(calendar_date(0), "01-01");
        assert_eq!(calendar_date(365), "01-01");
        assert_eq!(calendar_date(31), "02-01");
    }

    #[test]
    fn movies_can_overrun_bedtime_and_midnight_without_repeating() {
        let station = Station {
            config: Config {
                schedule: PathBuf::new(),
                media_root: PathBuf::new(),
                media_origin: String::new(),
                host: String::new(),
                name: String::new(),
                fallback: String::new(),
                playlists: BTreeMap::new(),
                calendar: BTreeMap::new(),
                song_controllers: Vec::new(),
            },
            schedule: schedule::parse_day_schedule(
                r#"<ct-schedule at="18:00" action="once"><ct-playlist src="local:year-catalog"></ct-playlist><ct-playlist src="local:ambient"></ct-playlist></ct-schedule>
                   <ct-schedule at="23:00"><ct-playlist src="local:sleep"></ct-playlist></ct-schedule>"#,
            ),
            files: BTreeMap::new(),
            streams: Mutex::new(0),
        };
        let hour = 3_600_000;
        let minute = 60_000;
        let mut cached = BTreeMap::new();
        cached.insert(
            (8, 0),
            Program {
                intro: vec![lan::QueueTrack {
                    dur: 6 * hour + 20 * minute,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        assert_eq!(station.timing(8, 23 * hour, &mut cached), (0, 8, 5 * hour));
        assert_eq!(
            station.timing(9, 19 * minute, &mut cached),
            (0, 8, 6 * hour + 19 * minute)
        );
        assert_eq!(station.timing(9, 20 * minute, &mut cached), (1, 8, 0));
        assert_eq!(station.timing(9, 21 * minute, &mut cached), (1, 8, minute));
    }

    #[test]
    fn receiver_navigation_selects_existing_songs_without_editing_the_queue() {
        let song = |dur| lan::QueueTrack {
            dur,
            content_kind: "track".into(),
            ..Default::default()
        };
        let tracks = vec![song(7_000), song(9_000), song(10_000)];
        let original = tracks.clone();
        assert_eq!(navigate_song(&tracks, 0, lan::Cmd::Next), Some((1, 7_000)));
        assert_eq!(navigate_song(&tracks, 0, lan::Cmd::Prev), Some((2, 16_000)));
        assert_eq!(navigate_song(&tracks, 2, lan::Cmd::Next), Some((0, 0)));
        assert_eq!(navigate_song(&tracks, 0, lan::Cmd::Jump(2)), None);
        assert_eq!(
            navigate_song(
                &tracks,
                0,
                lan::Cmd::Seek {
                    index: 0,
                    generation: 1,
                    position_ms: 50
                }
            ),
            None
        );
        assert_eq!(tracks, original);
        let mut mixed = original;
        mixed[1].content_kind = "movie".into();
        assert_eq!(navigate_song(&mixed, 0, lan::Cmd::Next), None);
        assert_eq!(navigate_song(&mixed, 1, lan::Cmd::Next), None);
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
