use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpStream};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ct_music_core::{lan, schedule, shuffle, sync};
use ct_music_lan::{mono_ms, CastHub, Event, Link, Server};
use serde::{Deserialize, Serialize};

use crate::synthesis::{Broadcast, Worker};
use crate::synthesis_worker::{is_nintendo_source, is_source, NSF_UNRESOLVED_STOP_MS};

/// Matches `MAX_TRACKS` in `tools/featured-radio.py`.
const MAX_PLAYLIST: usize = 20_000;
const MAX_CALENDAR_DAY: usize = 512;
/// Receivers stop reading `/queue` at 2 MB, so a long lineup is served in part.
const WINDOW: usize = 200;
const WINDOW_BEHIND: usize = 50;
const WINDOW_EDGE: usize = 20;
/// 2026-12-31. Rotations count forward from this station day.
const ROTATION_START: i64 = 20_818;

/// Programs share their songs, so holding several days of a long playlist stays small.
type Track = Arc<lan::QueueTrack>;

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
    // Optional on-air calendar for overflow dates. Replay still uses calendar.
    #[serde(default)]
    scheduled_calendar: BTreeMap<String, Vec<Media>>,
    scheduled_calendar_from: Option<String>,
    #[serde(default)]
    song_controllers: Vec<IpAddr>,
    #[serde(default)]
    schedule_controllers: Vec<IpAddr>,
    #[serde(default)]
    media_receivers: Vec<IpAddr>,
    account_control: Option<crate::account_control::Config>,
    #[serde(default)]
    live_synthesis: bool,
    /// Test stations can use other LAN ports, which keeps them invisible to normal receivers.
    #[serde(default = "discovery_port")]
    discovery_port: u16,
    #[serde(default = "queue_port")]
    queue_port: u16,
}

fn discovery_port() -> u16 {
    lan::PORT
}

fn queue_port() -> u16 {
    lan::CAST_PORT
}

#[derive(Deserialize)]
struct Media {
    id: String,
    title: String,
    path: PathBuf,
    duration_ms: i64,
    #[serde(default)]
    subsong: u32,
    #[serde(default)]
    chip_fade_ms: Option<u32>,
    /// The queue entry, built at load. Absent when this station cannot play the source.
    #[serde(skip)]
    track: Option<Track>,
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
        "webm" => Some(("video/webm", "movie")),
        "mp3" => Some(("audio/mpeg", "track")),
        "flac" => Some(("audio/flac", "track")),
        "ogg" => Some(("audio/ogg", "track")),
        "m4a" => Some(("audio/mp4", "track")),
        "wav" => Some(("audio/wav", "track")),
        _ => None,
    }
}

/// The same-day viewing time available to a scheduled once lineup.
fn once_budget(slot: &schedule::ScheduleBlock) -> Option<i64> {
    let (hour, minute) = slot.stop.split_once(':')?;
    if slot.action != "once" || hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let hour = hour.parse::<u32>().ok().filter(|hour| *hour < 24)?;
    let minute = minute.parse::<u32>().ok().filter(|minute| *minute < 60)?;
    let stop = hour * 60 + minute;
    (stop > slot.minutes).then(|| i64::from(stop - slot.minutes) * 60_000)
}

#[derive(Deserialize)]
pub struct ControlRequest {
    host: String,
    generation: i64,
    #[serde(flatten)]
    action: Action,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Play { slot: u32, date: Option<String> },
    Select { index: usize },
    Next,
    Previous,
    Seek { index: usize, position_ms: i64 },
    SeekBy { index: usize, delta_ms: i64 },
}

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

struct Control {
    request: ControlRequest,
    reply: SyncSender<u16>,
    deadline: Instant,
    peer: IpAddr,
    expected_index: Option<usize>,
}

impl Action {
    /// Receivers count from the start of the served window and may only pick a song in it.
    fn in_lineup(self, window: &Range<usize>) -> Self {
        let place = |index| if index < window.len() { window.start + index } else { usize::MAX };
        match self {
            Action::Select { index } => Action::Select { index: place(index) },
            Action::Seek { index, position_ms } => Action::Seek { index: place(index), position_ms },
            Action::SeekBy { index, delta_ms } => Action::SeekBy { index: place(index), delta_ms },
            action => action,
        }
    }
}

impl Control {
    fn check(&self, now: Instant, generation: i64, queue_changed: bool) -> Result<(), u16> {
        if now >= self.deadline {
            Err(503)
        } else if queue_changed || self.request.generation != generation {
            Err(409)
        } else {
            Ok(())
        }
    }
}

struct Replay {
    tracks: Vec<Track>,
    title: String,
    duration: i64,
}

const DAY_MS: i64 = 86_400_000;

struct GuideInput {
    wall_ms: i64,
    replay: Option<(Arc<Replay>, i64, i64)>,
}

#[derive(Serialize, PartialEq)]
struct GuideRow {
    title: String,
    starts_at_ms: i64,
    ends_at_ms: Option<i64>,
    local_date: String,
    end_local_date: Option<String>,
    start_offset_minutes: i64,
    end_offset_minutes: Option<i64>,
    on_now: bool,
    estimated_start: bool,
    estimated_end: bool,
    delay: Option<&'static str>,
    movies: Vec<String>,
    replay: bool,
}

impl GuideRow {
    fn new(title: &str, start: i64, movies: Vec<String>, finite: bool) -> Self {
        let (day, _) = clock(start);
        Self {
            title: title.into(),
            starts_at_ms: start,
            ends_at_ms: None,
            local_date: civil_date(day, true),
            end_local_date: None,
            start_offset_minutes: utc_offset_minutes(start),
            end_offset_minutes: None,
            on_now: false,
            estimated_start: false,
            estimated_end: finite,
            delay: None,
            movies,
            replay: false,
        }
    }

    fn finish(&mut self, end: i64) {
        self.ends_at_ms = Some(end);
        self.end_local_date = Some(civil_date(clock(end).0, true));
        self.end_offset_minutes = Some(utc_offset_minutes(end));
    }

    fn delayed(&mut self, reason: &'static str) {
        self.estimated_start = true;
        self.delay = Some(reason);
    }
}

#[derive(Default)]
struct Guide {
    generated_at_ms: i64,
    revision: i64,
    programs: Vec<GuideRow>,
}

fn movie_titles(tracks: &[Track]) -> Vec<String> {
    tracks
        .iter()
        .filter(|track| track.content_kind == "movie")
        .map(|track| track.title.clone())
        .collect()
}

pub struct Station {
    config: Config,
    schedule: Vec<schedule::ScheduleBlock>,
    files: BTreeMap<String, PathBuf>,
    streams: Mutex<usize>,
    broadcast: Arc<Broadcast>,
    subsongs: BTreeMap<String, u32>,
    chip_fades: BTreeMap<String, Option<u32>>,
    control: Mutex<Option<SyncSender<Control>>>,
    guide: Mutex<Guide>,
    time_zone: Option<String>,
    availability: Availability,
}

/// Which files were missing when last checked. Checking happens off the playback thread.
#[derive(Default)]
struct Availability {
    missing: Mutex<Arc<HashSet<String>>>,
    /// Changes whenever `missing` does.
    revision: AtomicU64,
    /// Media IDs in the served window.
    nearby: Mutex<Vec<String>>,
}

impl Station {
    pub fn load(path: &Path) -> io::Result<Arc<Self>> {
        let mut config: Config = serde_json::from_reader(io::BufReader::new(File::open(path)?))?;
        let schedule = schedule::parse_day_schedule(&fs::read_to_string(&config.schedule)?);
        if schedule.is_empty()
            || schedule
                .windows(2)
                .any(|pair| pair[0].minutes == pair[1].minutes)
            || schedule.iter().enumerate().any(|(index, slot)| {
                !matches!(slot.action.as_str(), "play" | "mix" | "once" | "draw")
                    || (slot.action == "once"
                        && (slot.playlists.len() < 2 || (!slot.random && slot.playlists.len() != 2)))
                    || (!slot.stop.is_empty()
                        && once_budget(slot).is_none_or(|budget| {
                            schedule.get(index + 1).is_some_and(|next| {
                                i64::from(next.minutes - slot.minutes) * 60_000 < budget
                            })
                        }))
                    || slot
                        .playlists
                        .iter()
                        .any(|list| !list.src.strip_prefix("local:").is_some_and(valid_id))
                    || (slot.rotate
                        && slot
                            .playlists
                            .iter()
                            .skip(usize::from(slot.action == "once"))
                            .any(|list| list.src == "local:year-catalog"))
            })
        {
            return Err(invalid(
                "LANcast needs unique local daily slots. A once slot needs a lead playlist and one fallback, or multiple fallbacks with pick=random. An optional once stop must follow its start and must not pass the next slot. The year catalog cannot rotate.",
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
            .is_some_and(|rows| !rows.is_empty() && rows.iter().all(|row| !is_source(&row.path)))
        {
            return Err(invalid("Set a local fallback playlist"));
        }
        if config.account_control.is_some()
            && (!config.song_controllers.is_empty() || !config.schedule_controllers.is_empty())
        {
            return Err(invalid("Clear legacy controller lists when enabling account control"));
        }
        for controllers in [
            &config.song_controllers,
            &config.schedule_controllers,
            &config.media_receivers,
        ] {
            if controllers.len() > 32
                || controllers
                    .iter()
                    .any(|ip| !matches!(ip, IpAddr::V4(addr) if addr.is_private()))
            {
                return Err(invalid(
                    "LANcast controllers must be private IPv4 addresses",
                ));
            }
        }
        if !config.scheduled_calendar.is_empty()
            && config
                .scheduled_calendar_from
                .as_deref()
                .is_none_or(|date| {
                    date.len() != 10
                        || date.get(4..5) != Some("-")
                        || !date
                            .get(..4)
                            .is_some_and(|year| year.bytes().all(|byte| byte.is_ascii_digit()))
                        || !date.get(5..).is_some_and(crate::valid_month_day)
                })
        {
            return Err(invalid(
                "A scheduled calendar requires a YYYY-MM-DD start date",
            ));
        }
        if config
            .scheduled_calendar
            .keys()
            .any(|key| !crate::valid_month_day(key))
        {
            return Err(invalid("Scheduled calendar keys must be MM-DD"));
        }
        let mut files = BTreeMap::new();
        let mut subsongs = BTreeMap::new();
        let mut chip_fades = BTreeMap::new();
        for item in config
            .playlists
            .values()
            .chain(config.calendar.values())
            .chain(config.scheduled_calendar.values())
            .flatten()
        {
            if !valid_id(&item.id)
                || item.title.is_empty()
                || item.title.len() > 300
                || !(1..=86_400_000).contains(&item.duration_ms)
                    && !(item.duration_ms == 0 && !config.media_receivers.is_empty())
                || (media_type(&item.path).is_none() && !is_source(&item.path))
                || (is_source(&item.path) && item.duration_ms == 0)
                || (item.subsong != 0 && !is_nintendo_source(&item.path))
                || item.chip_fade_ms.is_some_and(|fade| {
                    !is_nintendo_source(&item.path) || i64::from(fade) > item.duration_ms
                })
                || !item
                    .path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(invalid("Invalid LANcast media entry"));
            }
            let existing = files.insert(item.id.clone(), item.path.clone());
            let previous_subsong = subsongs.insert(item.id.clone(), item.subsong);
            let previous_fade = chip_fades.insert(item.id.clone(), item.chip_fade_ms);
            if existing.is_some_and(|path| path != item.path)
                || previous_subsong.is_some_and(|subsong| subsong != item.subsong)
                || previous_fade.is_some_and(|fade| fade != item.chip_fade_ms)
            {
                return Err(invalid("A media ID refers to different sources, subsongs, or fades"));
            }
        }
        if config.discovery_port == 0 || config.queue_port == 0 {
            return Err(invalid("LANcast ports must not be zero"));
        }
        if config.playlists.values().any(|rows| rows.len() > MAX_PLAYLIST) {
            return Err(invalid("LANcast playlists may contain up to 20,000 entries"));
        }
        if config
            .calendar
            .values()
            .chain(config.scheduled_calendar.values())
            .any(|rows| rows.len() > MAX_CALENDAR_DAY)
            || config.calendar.len() > 366
            || config.scheduled_calendar.len() > 366
        {
            return Err(invalid("A LANcast calendar may contain up to 366 days of 512 entries"));
        }
        let (origin, live) = (config.media_origin.clone(), config.live_synthesis);
        for row in config
            .playlists
            .values_mut()
            .chain(config.calendar.values_mut())
            .chain(config.scheduled_calendar.values_mut())
            .flatten()
        {
            if is_nintendo_source(&row.path) && row.duration_ms >= NSF_UNRESOLVED_STOP_MS {
                eprintln!("LANcast held back {}: Nintendo source needs a verified playback duration", row.id);
                continue;
            }
            row.track = row.queue_track(&origin, live).map(Arc::new);
        }
        let station = Self {
            config,
            schedule,
            files,
            subsongs,
            chip_fades,
            streams: Mutex::new(0),
            broadcast: Arc::new(Broadcast::default()),
            control: Mutex::new(None),
            guide: Mutex::new(Guide::default()),
            time_zone: std::env::var("TZ").ok().or_else(|| {
                let path = fs::read_link("/etc/localtime").ok()?;
                Some(path.to_str()?.split_once("zoneinfo/")?.1.into())
            }),
            availability: Availability::default(),
        };
        station.check_files(station.files.keys());
        Ok(Arc::new(station))
    }

    /// Note which of these media IDs have a readable file. True when anything changed.
    fn check_files<'a>(&self, ids: impl IntoIterator<Item = &'a String>) -> bool {
        let before = self.missing();
        let mut missing = HashSet::clone(&before);
        let root = self.config.media_root.canonicalize().ok();
        for id in ids {
            let present = root.as_ref().zip(self.files.get(id)).is_some_and(|(root, path)| {
                root.join(path).canonicalize().is_ok_and(|path| path.starts_with(root) && path.is_file())
            });
            if present {
                missing.remove(id);
            } else if !missing.contains(id) {
                missing.insert(id.clone());
            }
        }
        if missing == *before {
            return false;
        }
        *self.availability.missing.lock().unwrap() = Arc::new(missing);
        self.availability.revision.fetch_add(1, Ordering::Release);
        true
    }

    fn missing(&self) -> Arc<HashSet<String>> {
        self.availability.missing.lock().unwrap().clone()
    }

    /// Recheck the songs around the playhead every 30 seconds and the whole library every 10 minutes,
    /// or at once when a nearby file came or went (the media disk may have been unmounted).
    fn watch_files(&self) {
        for round in 1u64.. {
            std::thread::sleep(Duration::from_secs(30));
            let nearby = self.availability.nearby.lock().unwrap().clone();
            if self.check_files(&nearby) || round % 20 == 0 {
                self.check_files(self.files.keys());
            }
        }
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
        let http = Server::start_on(Arc::new(CastHub::default()), self.config.queue_port)?;
        let controllers = self.config.song_controllers.clone();
        let (commands, receiver) = mpsc::sync_channel(8);
        let link = Link::open_on(self.config.discovery_port, move |event| {
            if let Event::Cmd(cmd, from) = event {
                if matches!(cmd, lan::Cmd::Next | lan::Cmd::Prev) && controllers.contains(&from) {
                    let _ = commands.try_send(cmd);
                }
            }
        })?;
        let (control, requests) = mpsc::sync_channel(4);
        *self
            .control
            .lock()
            .map_err(|_| io::Error::other("control unavailable"))? = Some(control);
        let (guide, snapshots) = mpsc::sync_channel(1);
        let station = self.clone();
        std::thread::Builder::new()
            .name("relay-lancast-guide".into())
            .spawn(move || station.update_guides(snapshots))?;
        if let Some(config) = &self.config.account_control {
            if let Err(error) = crate::account_control::start(config, self.clone()) {
                eprintln!("LANcast account control unavailable: {error}");
            }
        }
        let station = self.clone();
        std::thread::Builder::new()
            .name("relay-lancast-files".into())
            .spawn(move || station.watch_files())?;
        let station = self.clone();
        std::thread::Builder::new()
            .name("relay-lancast".into())
            .spawn(move || station.run(http, link, receiver, requests, guide))?;
        Ok(())
    }

    pub fn has_media_audience(&self) -> bool {
        !self.config.media_receivers.is_empty()
    }

    pub fn media_allowed(&self, peer: IpAddr) -> bool {
        sync::is_lan_addr(peer)
            && (!self.has_media_audience() || self.config.media_receivers.contains(&peer))
    }

    pub fn media_playlist(&self, group: &str) -> Option<String> {
        let rows = self.config.playlists.get(group)?;
        let mut playlist = String::from("#EXTM3U\n");
        let mut any = false;
        for row in rows {
            if is_source(&row.path) { continue; }
            let Some(path) = self.path(&row.path) else {
                continue;
            };
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            let title = row.title.replace(['\r', '\n'], " ");
            playlist.push_str(&format!(
                "#EXTINF:{},{}\n/lancast/media/{}.{}\n",
                if row.duration_ms > 0 {
                    (row.duration_ms + 999) / 1000
                } else {
                    -1
                },
                title,
                row.id,
                ext
            ));
            any = true;
        }
        any.then_some(playlist)
    }

    pub fn control_allowed(&self, peer: IpAddr) -> bool {
        self.config.schedule_controllers.contains(&peer)
    }

    pub fn catalog(&self, peer: IpAddr, date: Option<&str>) -> serde_json::Value {
        let (day, _) = clock(wall_ms());
        let today = calendar_date(day);
        let date = date.unwrap_or(&today);
        let programs: Vec<_> = self
            .schedule
            .iter()
            .filter_map(|slot| {
                let replay = self.replay(slot.minutes, Some(date), day)?;
                Some(serde_json::json!({
                    "slot": slot.minutes, "time": slot.at, "title": replay.title,
                    "items": replay.tracks.iter().take(MAX_CALENDAR_DAY).map(|item| &item.title).collect::<Vec<_>>(),
                    "total": replay.tracks.len()
                }))
            })
            .collect();
        serde_json::json!({
            "host": self.config.host, "today": today, "allowed": self.control_allowed(peer),
            "date": date, "programs": programs
        })
    }

    pub fn submit(&self, peer: IpAddr, request: ControlRequest) -> u16 {
        if !self.control_allowed(peer) {
            return 403;
        }
        self.enqueue_control(peer, request, None)
    }

    pub(crate) fn account_control(
        &self,
        peer: IpAddr,
        account: &str,
        station: String,
        generation: i64,
        index: usize,
        action: crate::account_control::Action,
    ) -> u16 {
        let Some(config) = &self.config.account_control else { return 403 };
        if account != config.owner {
            return 403;
        }
        let action = match action {
            crate::account_control::Action::Next => Action::Next,
            crate::account_control::Action::Previous => Action::Previous,
            crate::account_control::Action::Seek { position_ms } => Action::Seek { index, position_ms },
        };
        self.enqueue_control(peer, ControlRequest { host: station, generation, action }, Some(index))
    }

    pub(crate) fn station_id(&self) -> &str {
        &self.config.host
    }

    fn enqueue_control(&self, peer: IpAddr, request: ControlRequest, expected_index: Option<usize>) -> u16 {
        if request.host != self.config.host {
            return 409;
        }
        let (reply, status) = mpsc::sync_channel(1);
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        let pending = Control {
            request,
            reply,
            deadline,
            peer,
            expected_index,
        };
        let sent = self.control.lock().ok().is_some_and(|control| {
            control
                .as_ref()
                .is_some_and(|tx| tx.try_send(pending).is_ok())
        });
        if !sent {
            return 503;
        }
        status
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(503)
    }

    fn replay(&self, minutes: u32, date: Option<&str>, day: i64) -> Option<Replay> {
        let slot = self.schedule.iter().find(|slot| slot.minutes == minutes)?;
        let uses_calendar = slot.playlists.iter().any(|p| p.src == "local:year-catalog");
        let resolved_date = if uses_calendar {
            let date = date?;
            let rows = self.config.calendar.get(date)?;
            if rows.is_empty() || self.tracks(rows, &self.missing()).len() != rows.len() {
                return None;
            }
            Some(date)
        } else {
            if !slot.playlists.iter().any(|p| {
                p.src
                    .strip_prefix("local:")
                    .and_then(|id| self.config.playlists.get(id))
                    .is_some_and(|rows| !self.tracks(rows, &self.missing()).is_empty())
            }) {
                return None;
            }
            None
        };
        let program = self.program_for_date(
            slot,
            resolved_date.unwrap_or(""),
            day,
            &self.config.calendar,
        );
        let (mut tracks, title) = if slot.action == "once" {
            (program.intro, program.title)
        } else {
            (program.after, program.after_title)
        };
        if slot.rotate && slot.action != "once" {
            // A replay plays its lineup once. A rotating list can be weeks long, so stop after one slot.
            let mut left = self.slot_length(slot);
            let count = tracks.iter().take_while(|track| { let play = left > 0; left -= track.dur; play }).count();
            tracks.truncate(count);
        }
        let duration = tracks.iter().map(|item| item.dur).sum();
        (duration > 0).then(|| Replay {
            tracks,
            title: resolved_date.map_or_else(|| title.clone(), |date| format!("{title} · {date}")),
            duration,
        })
    }

    fn path(&self, relative: &Path) -> Option<PathBuf> {
        let root = self.config.media_root.canonicalize().ok()?;
        let path = root.join(relative).canonicalize().ok()?;
        (path.starts_with(&root) && path.is_file()).then_some(path)
    }

    /// The playable rows. This never touches the disk.
    fn tracks<'a>(&self, rows: impl IntoIterator<Item = &'a Media>, missing: &HashSet<String>) -> Vec<Track> {
        rows.into_iter()
            .filter(|row| !missing.contains(&row.id))
            .filter_map(|row| row.track.clone())
            .collect()
    }

    /// How long a slot is on the air on a normal day.
    fn slot_length(&self, slot: &schedule::ScheduleBlock) -> i64 {
        let next = self
            .schedule
            .iter()
            .find(|next| next.minutes > slot.minutes)
            .or(self.schedule.first())
            .map_or(slot.minutes, |next| next.minutes);
        let minutes = (i64::from(next) - i64::from(slot.minutes)).rem_euclid(24 * 60);
        (if minutes == 0 { 24 * 60 } else { minutes }) * 60_000
    }

    /// Where each playlist of a `rotate` slot starts on `day`, or `None` for a list that does not rotate.
    /// Every list has one fixed shuffled order. Playing the earlier days forward gives today's place, so
    /// restarts, the guide and the player agree without saved state. Song skips do not move it.
    fn rotation<'a>(&'a self, slot: &'a schedule::ScheduleBlock, day: i64) -> Vec<Option<Turns<'a>>> {
        let lead = usize::from(slot.action == "once");
        let mut lists: Vec<Option<Turns>> = slot
            .playlists
            .iter()
            .enumerate()
            .map(|(index, list)| {
                let id = list.src.strip_prefix("local:").unwrap_or_default();
                let rows = self.config.playlists.get(id).filter(|_| slot.rotate && index >= lead)?;
                rows.iter().any(|row| row.track.is_some()).then(|| Turns {
                    rows,
                    order: shuffle::shuffle_order(rows.len(), seed(&self.config.host, id, slot.minutes), None),
                    start: 0,
                })
            })
            .collect();
        let active: Vec<usize> = (0..lists.len()).filter(|&index| lists[index].is_some()).collect();
        if active.is_empty() {
            return lists;
        }
        for past in ROTATION_START..day {
            let mut left = self.slot_length(slot);
            if lead == 1 {
                left -= self.scheduled_intro(slot, past);
            }
            let chosen = if slot.action == "mix" {
                active.clone()
            } else {
                vec![active[self.choice(slot, past, active.len())]]
            };
            let mut played = vec![0; lists.len()];
            let mut first = true;
            for (list, turn, row) in take_turns(&lists, &chosen) {
                // The song cut off by the next slot opens the following day, unless it was the only one.
                if left <= 0 || !first && row.duration_ms > left {
                    break;
                }
                first = false;
                left -= row.duration_ms;
                played[list] = turn + 1;
            }
            for (list, played) in lists.iter_mut().zip(played) {
                if let Some(list) = list {
                    list.start = (list.start + played) % list.rows.len();
                }
            }
        }
        lists
    }

    /// Planned length of a once slot's lead program.
    fn scheduled_intro(&self, slot: &schedule::ScheduleBlock, day: i64) -> i64 {
        let id = slot.playlists[0].src.strip_prefix("local:").unwrap_or_default();
        let rows = if id == "year-catalog" {
            self.calendar(day).get(&calendar_date(day))
        } else {
            self.config.playlists.get(id)
        };
        let mut left = once_budget(slot).unwrap_or(i64::MAX);
        let mut length = 0;
        for row in rows.into_iter().flatten().filter(|row| row.track.is_some()) {
            if row.duration_ms <= left {
                left -= row.duration_ms;
                length += row.duration_ms;
            }
        }
        length
    }

    /// The one playlist a slot uses on `day` when it does not mix them.
    fn choice(&self, slot: &schedule::ScheduleBlock, day: i64, count: usize) -> usize {
        if slot.action == "draw" || slot.action == "once" && slot.random {
            station_draw(&self.config.host, day, slot.minutes, count)
        } else if slot.random {
            day.rem_euclid(count as i64) as usize
        } else {
            0
        }
    }

    fn calendar(&self, day: i64) -> &BTreeMap<String, Vec<Media>> {
        let alternate_active = self
            .config
            .scheduled_calendar_from
            .as_deref()
            .is_some_and(|start| civil_date(day, true).as_str() >= start);
        if alternate_active && self.config.scheduled_calendar.contains_key(&calendar_date(day)) {
            &self.config.scheduled_calendar
        } else {
            &self.config.calendar
        }
    }

    fn program(&self, slot: &schedule::ScheduleBlock, day: i64) -> Program {
        let date = calendar_date(day);
        let mut program = self.program_for_date(slot, &date, day, self.calendar(day));
        if let Some(mut remaining) = once_budget(slot) {
            program.intro.retain(|track| {
                if track.dur > remaining {
                    return false;
                }
                remaining -= track.dur;
                true
            });
        }
        program
    }

    fn program_for_date(
        &self,
        slot: &schedule::ScheduleBlock,
        date: &str,
        day: i64,
        calendar: &BTreeMap<String, Vec<Media>>,
    ) -> Program {
        let missing = self.missing();
        let mut choices = slot
            .playlists
            .iter()
            .zip(self.rotation(slot, day))
            .map(|(list, rotation)| {
                let id = list.src.strip_prefix("local:").unwrap_or_default();
                let entries = if id == "year-catalog" {
                    calendar.get(date)
                } else {
                    self.config.playlists.get(id)
                };
                let tracks = match (rotation, entries) {
                    (Some(turns), _) => self.tracks((0..turns.rows.len()).map(|turn| turns.at(turn)), &missing),
                    (None, Some(rows)) => self.tracks(rows, &missing),
                    (None, None) => Vec::new(),
                };
                (list.title.clone(), tracks)
            })
            .collect::<Vec<_>>();
        let fallback = || self.tracks(&self.config.playlists[&self.config.fallback], &missing);
        if slot.action == "once" {
            let (title, intro) = choices.remove(0);
            choices.retain(|(_, rows)| !rows.is_empty());
            let (after_title, after) = if choices.is_empty() {
                ("Local fallback".into(), fallback())
            } else {
                choices.swap_remove(self.choice(slot, day, choices.len()))
            };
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
            let mut seen = HashSet::new();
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
            choices.swap_remove(self.choice(slot, day, choices.len()))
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

    pub fn forecast(&self) -> Option<String> {
        let guide = self.guide.lock().unwrap();
        let now = guide.generated_at_ms;
        (now > 0 && (wall_ms() - now).abs() <= 60_000).then(|| {
            serde_json::json!({
                "version": 1,
                "host": self.config.host,
                "station": self.config.name,
                "generated_at_ms": now,
                "horizon_end_ms": now + DAY_MS,
                "utc_offset_minutes": utc_offset_minutes(now),
                "time_zone": self.time_zone,
                "revision": guide.revision,
                "programs": guide.programs,
            })
            .to_string()
        })
    }

    fn project(
        &self,
        now: i64,
        replay: Option<(&Replay, i64, i64)>,
        cached: &mut BTreeMap<(i64, usize), Program>,
    ) -> Vec<GuideRow> {
        let horizon = now + DAY_MS;
        let mut rows: Vec<GuideRow> = Vec::new();
        // Walk wall-clock minutes (slot granularity) and exact finite-program
        // completions. Resolving the station clock at each probe preserves DST jumps.
        let mut time = now - DAY_MS;
        let mut previous = None;
        while time <= horizon + DAY_MS {
            let (day, millis) = clock(time);
            let (index, slot_day, elapsed) = self.timing(day, millis, cached);
            let slot = &self.schedule[index];
            let program = cached
                .entry((slot_day, index))
                .or_insert_with(|| self.program(slot, slot_day));
            let (tracks, title, offset) = program.at(elapsed);
            let finite = elapsed < program.intro_duration();
            let key = (slot_day, index, finite);
            if previous != Some(key) {
                let previous_finite = rows.last().is_some_and(|row| row.estimated_end);
                if let Some(row) = rows.last_mut() {
                    row.finish(time);
                }
                if time >= horizon {
                    break;
                }
                let start = if previous.is_none() {
                    time - offset
                } else {
                    time
                };
                let mut row = GuideRow::new(
                    title,
                    start,
                    if finite {
                        movie_titles(tracks)
                    } else {
                        Vec::new()
                    },
                    finite,
                );
                let slot_start = slot_day * DAY_MS + i64::from(slot.minutes) * 60_000;
                let civil = day * DAY_MS + millis;
                if previous_finite && (civil > slot_start || slot.action == "once" && !finite) {
                    row.delayed("movies");
                }
                rows.push(row);
                previous = Some(key);
            }
            let next_minute = time + 60_000 - millis.rem_euclid(60_000);
            time = if finite {
                next_minute.min(time + program.intro_duration() - elapsed)
            } else {
                next_minute
            };
        }

        if let Some((program, start, end)) = replay.filter(|(_, _, end)| *end > now) {
            rows.retain(|row| row.ends_at_ms.is_none_or(|finish| finish > end));
            if let Some(next) = rows.first_mut().filter(|row| row.starts_at_ms < end) {
                let (day, _) = clock(end);
                next.starts_at_ms = end;
                next.local_date = civil_date(day, true);
                next.start_offset_minutes = utc_offset_minutes(end);
                next.delayed("replay");
            }
            let mut row = GuideRow::new(&program.title, start, movie_titles(&program.tracks), true);
            row.finish(end);
            row.replay = true;
            rows.insert(0, row);
        }
        rows.retain(|row| row.starts_at_ms < horizon && row.ends_at_ms.is_none_or(|end| end > now));
        if let Some(active) = rows.first_mut() {
            active.on_now = active.starts_at_ms <= now;
        }
        rows
    }

    fn update_guides(&self, snapshots: Receiver<GuideInput>) {
        let mut cached = BTreeMap::new();
        let mut cached_for = None;
        for input in snapshots {
            let wall = input.wall_ms;
            let current = Some((clock(wall).0, self.availability.revision.load(Ordering::Acquire)));
            if cached_for != current {
                cached_for = current;
                cached.clear();
            }
            let replay = input
                .replay
                .as_ref()
                .map(|(program, start, end)| (&**program, *start, *end));
            let programs = self.project(wall, replay, &mut cached);
            let mut guide = self.guide.lock().unwrap();
            if guide.programs != programs {
                guide.revision = wall.max(guide.revision + 1);
                guide.programs = programs;
            }
            guide.generated_at_ms = wall;
        }
    }

    fn run(
        &self,
        http: Server,
        link: Link,
        commands: Receiver<lan::Cmd>,
        requests: Receiver<Control>,
        guide_updates: SyncSender<GuideInput>,
    ) {
        let guide_port =
            self.config
                .media_origin
                .split_once("://")
                .and_then(|(scheme, address)| match address.rsplit_once(':') {
                    Some((_, port)) => port.parse::<u16>().ok().filter(|port| *port != 0),
                    None => Some(if scheme == "https" { 443 } else { 80 }),
                });
        let mut previous = None;
        let mut queue = lan::Queue::default();
        let mut lineup: Vec<Track> = Vec::new();
        let mut window = 0..0;
        let mut cached_for = None;
        let mut cached = BTreeMap::new();
        let mut override_at: Option<(i64, i64)> = None;
        let mut replay: Option<(Arc<Replay>, i64, i64)> = None;
        let mut replay_started = 0;
        let mut last_guide_at = None;
        let mut last_replay_anchor = None;
        let mut pending_publish: Option<SyncSender<u16>> = None;
        let mut render: Option<(Worker, String, i64, i64)> = None;
        let mut stream_id = 0u64;
        let mut failed = HashSet::new();
        let mut fallback_slot = None;
        loop {
            let wall = wall_ms();
            let tick = mono_ms();
            let (day, millis) = clock(wall);
            let current = Some((day, self.availability.revision.load(Ordering::Acquire)));
            if cached_for != current {
                cached_for = current;
                cached.clear();
            }
            let (index, slot_day, elapsed) = self.timing(day, millis, &mut cached);
            let slot = &self.schedule[index];
            let key = (slot_day, slot.minutes);
            let program = cached
                .entry((slot_day, index))
                .or_insert_with(|| self.program(slot, slot_day));
            let (tracks, title, offset) = program.at(elapsed);
            let fallback = (fallback_slot == Some(key)).then(|| self.tracks(
                &self.config.playlists[&self.config.fallback], &self.missing()
            ));
            let (tracks, title) = match &fallback {
                Some(rows) => (rows.as_slice(), "Local fallback"),
                None => (tracks, title),
            };
            let finished = replay
                .as_ref()
                .is_some_and(|(program, at, point)| replay_finished(program, *at, *point, tick));
            if finished {
                replay = None;
                previous = None;
            }
            let (key, tracks, title, offset) = match &replay {
                Some((program, at, point)) => (
                    (-1, 0),
                    program.tracks.as_slice(),
                    format!("{} · {}", self.config.name, program.title),
                    point + tick - at,
                ),
                None => (
                    key,
                    tracks,
                    format!("{} · {} · {}", self.config.name, slot.at, title),
                    offset,
                ),
            };
            let queue_changed =
                previous != Some(key) || lineup != tracks || queue.title != title;
            if queue_changed {
                // A file that came or went elsewhere in the same playlist must not move the playhead.
                let resumed = (previous == Some(key) && replay.is_none() && queue.title == title)
                    .then(|| resume_song(&lineup, tracks, override_at.map_or(offset, |(at, point)| point + (tick - at))))
                    .flatten();
                queue.gen = wall.max(queue.gen + 1);
                queue.title = title;
                lineup = tracks.to_vec();
                override_at = resumed.map(|point| (tick, point));
                if resumed.is_none() {
                    render = None;
                    failed.clear();
                }
            }
            previous = Some(key);
            let mut current = position(
                &lineup,
                override_at.map_or(offset, |(at, point)| point + (tick - at)),
            );
            // At a schedule boundary a receiver may still be showing the previous queue.
            // Discard those commands, then accept at most one change per announcement.
            let cmd = commands.try_iter().take(8).last();
            if !queue_changed {
                if let (Some(cmd), Some((index, _))) = (cmd, current) {
                    if let Some((target, start)) = navigate_song(&lineup, index, cmd) {
                        if let Some((_, at, point)) = replay.as_mut() {
                            (*at, *point) = (tick, start);
                        } else {
                            override_at = Some((tick, start));
                        }
                        current = Some((target, 0));
                    }
                }
            }
            let next_control = if pending_publish.is_none() {
                requests.try_recv().ok()
            } else {
                None
            };
            if let Some(control) = next_control {
                let check = control.check(Instant::now(), queue.gen, queue_changed);
                let Control {
                    request,
                    reply,
                    deadline,
                    peer,
                    expected_index,
                } = control;
                let status = if let Err(code) = check {
                    code
                } else if expected_index.is_some_and(|index| current.map(|(current, _)| current) != Some(index.saturating_add(window.start))) {
                    409
                } else {
                    match request.action {
                        Action::Play { slot, date } => {
                            let program = self.replay(slot, date.as_deref(), day);
                            if Instant::now() >= deadline {
                                503
                            } else if let Some(program) = program {
                                eprintln!("LANcast replay receiver={peer} slot={slot} date={date:?} generation={}", queue.gen);
                                replay_started = wall;
                                replay = Some((Arc::new(program), mono_ms(), 0));
                                previous = None;
                                pending_publish = Some(reply);
                                continue;
                            } else {
                                404
                            }
                        }
                        action => {
                            if let Some((index, pos, point)) =
                                control_position(&lineup, current, action.in_lineup(&window), replay.is_some())
                            {
                                eprintln!("LANcast navigation receiver={peer} generation={} index={index} position_ms={pos}", queue.gen);
                                if let Some((_, at, start)) = replay.as_mut() {
                                    (*at, *start) = (tick, point);
                                } else {
                                    override_at = Some((tick, point));
                                }
                                current = Some((index, pos));
                                200
                            } else {
                                409
                            }
                        }
                    }
                };
                if status == 200 {
                    pending_publish = Some(reply);
                } else {
                    let _ = reply.try_send(status);
                }
            }
            let mut cast = None;
            if let Some((index, pos)) = current {
                let track = &lineup[index];
                let source = self.files.get(&track.id).filter(|path| is_source(path));
                if let Some(source) = source {
                    let restart = render.as_ref().is_none_or(|(_, id, at, from)| {
                        *id != track.id || (pos - (*from + tick - *at)).abs() > 350
                    });
                    if restart && !failed.contains(&track.id) {
                        drop(render.take());
                        stream_id = stream_id.wrapping_add(1);
                        render = self.path(source).and_then(|path| {
                            Worker::start(self.broadcast.clone(), stream_id, &path,
                                self.subsongs[&track.id], pos, track.dur, self.chip_fades[&track.id]).map_err(|error| {
                                eprintln!("LANcast could not start synthesis for {}: {error}", track.id);
                            }).ok()
                        }).map(|worker| (worker, track.id.clone(), tick, pos));
                    }
                    let status = if failed.contains(&track.id) {
                        Err("track already failed in this program")
                    } else {
                        render.as_mut().ok_or("source missing or worker could not start")
                            .and_then(|(worker, _, _, _)| worker.status().map(|ready| (worker.id, ready)))
                    };
                    match status {
                        Ok((id, ready)) => cast = Some((id, ready)),
                        Err(reason) => {
                            if failed.insert(track.id.clone()) {
                                eprintln!("LANcast skipped {}: {reason}", track.id);
                            }
                            render = None;
                            if let Some(start) = after_failed_track(&lineup, index, &failed) {
                                if let Some((_, at, point)) = replay.as_mut() {
                                    (*at, *point) = (tick, start);
                                } else {
                                    override_at = Some((tick, start));
                                }
                            } else if replay.is_some() {
                                replay = None;
                                previous = None;
                            } else {
                                fallback_slot = Some(key);
                            }
                            continue;
                        }
                    }
                } else {
                    render = None;
                }
            } else {
                render = None;
            }
            let playing = current.map_or(0, |(index, _)| index);
            let moved = queue_window(lineup.len(), playing, &window);
            let window_changed = queue_changed || moved != window;
            if window_changed {
                window = moved;
                if !queue_changed {
                    queue.gen = wall.max(queue.gen + 1);
                }
                queue.tracks = lineup[window.clone()].iter().map(|track| lan::QueueTrack::clone(track)).collect();
                let partial = window.len() < lineup.len();
                queue.offset = if partial { window.start as i64 } else { 0 };
                queue.total = if partial { lineup.len() as i64 } else { 0 };
                *self.availability.nearby.lock().unwrap() = queue.tracks.iter().map(|track| track.id.clone()).collect();
            }
            let index = (playing - window.start) as i64;
            if window_changed || queue.index != index {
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
                let track = &lineup[index];
                state.url = track.url.clone();
                state.title = track.title.clone();
                state.content_kind = track.content_kind.clone();
                state.pos = pos;
                state.started_at = wall - pos;
                state.playing = true;
                if let Some((id, ready)) = cast {
                    state.mode = "cast".into();
                    state.cast = format!("{}/lancast/live.aac?stream={id}", self.config.media_origin);
                    state.playing = ready;
                }
            }
            let anchor = replay.as_ref().map(|(_, at, point)| (*at, *point));
            if last_guide_at.is_none_or(|at| tick - at >= 15_000)
                || anchor != last_replay_anchor
                || queue_changed
            {
                let playing = replay.as_ref().map(|(program, at, point)| {
                    (
                        program.clone(),
                        replay_started,
                        wall + program.duration - (point + tick - at),
                    )
                });
                // Probing future media can block on NAS I/O. The forecast worker
                // owns that work and the playback loop never waits for it.
                if guide_updates
                    .try_send(GuideInput {
                        wall_ms: wall,
                        replay: playing,
                    })
                    .is_ok()
                {
                    last_guide_at = Some(tick);
                    last_replay_anchor = anchor;
                }
            }
            let mut message = state.to_value();
            message["v"] = 2.into();
            message["t"] = "state".into();
            if let Some(port) = guide_port {
                message["guide_port"] = port.into();
                message["guide_revision"] = self.guide.lock().unwrap().revision.into();
                if !self.config.schedule_controllers.is_empty() {
                    message["schedule_port"] = port.into();
                    message["relative_control"] = true.into();
                    message["relative_seek"] = true.into();
                }
            }
            link.broadcast(&message.to_string());
            if let Some(reply) = pending_publish.take() {
                let _ = reply.try_send(200);
            }
            std::thread::sleep(Duration::from_millis(lan::ANNOUNCE_MS as u64));
        }
    }

    pub fn serve_live(&self, mut out: TcpStream, method: &str, query: &str) -> io::Result<()> {
        if !matches!(method, "GET" | "HEAD") {
            return reply(&mut out, "405 Method Not Allowed", "");
        }
        if !self.config.live_synthesis || !self.media_allowed(out.peer_addr()?.ip()) {
            return reply(&mut out, "404 Not Found", "");
        }
        let Some(id) = query.strip_prefix("stream=").and_then(|value| value.parse().ok()) else {
            return reply(&mut out, "400 Bad Request", "");
        };
        self.broadcast.serve(out, id, method)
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
        if !self.media_allowed(out.peer_addr()?.ip()) {
            return reply(&mut out, "404 Not Found", "");
        }
        let Some(path) = self.files.get(id).and_then(|path| self.path(path)) else {
            return reply(&mut out, "404 Not Found", "");
        };
        if is_source(&path) {
            return reply(&mut out, "404 Not Found", "");
        }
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

impl Media {
    fn queue_track(&self, origin: &str, live_synthesis: bool) -> Option<lan::QueueTrack> {
        let (url, kind) = if is_source(&self.path) {
            if !live_synthesis { return None; }
            (String::new(), "track")
        } else {
            (format!("{origin}/lancast/media/{}", self.id), media_type(&self.path)?.1)
        };
        Some(lan::QueueTrack {
            id: self.id.clone(),
            title: self.title.clone(),
            url,
            dur: self.duration_ms,
            content_kind: kind.into(),
            ..Default::default()
        })
    }
}

/// One playlist in its fixed shuffled order, starting where the previous day stopped.
struct Turns<'a> {
    rows: &'a [Media],
    order: Vec<usize>,
    start: usize,
}

impl<'a> Turns<'a> {
    fn at(&self, turn: usize) -> &'a Media {
        &self.rows[self.order[(self.start + turn) % self.order.len()]]
    }
}

/// Songs from the chosen lists in equal turns, each song once: `(list, turn, song)`. A list that runs
/// out leaves its turns to the others. This is the order a mix slot plays.
fn take_turns<'a, 'b>(
    lists: &'b [Option<Turns<'a>>],
    chosen: &'b [usize],
) -> impl Iterator<Item = (usize, usize, &'a Media)> + 'b {
    let longest = chosen.iter().filter_map(|&list| lists[list].as_ref()).map(|list| list.rows.len()).max();
    let mut seen = HashSet::new();
    (0..longest.unwrap_or_default())
        .flat_map(move |turn| chosen.iter().map(move |&list| (list, turn)))
        .filter_map(|(list, turn)| {
            let turns = lists[list].as_ref().filter(|turns| turn < turns.rows.len())?;
            Some((list, turn, turns.at(turn)))
        })
        .filter(move |(_, _, row)| row.track.is_some() && seen.insert(row.id.as_str()))
}

fn seed(host: &str, list: &str, minutes: u32) -> u32 {
    host.bytes()
        .chain([0])
        .chain(list.bytes())
        .chain(minutes.to_le_bytes())
        .fold(0x811c_9dc5, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193))
}

/// The part of the lineup to serve. It stays put until the playhead nears an edge, because receivers
/// download the queue again each time it moves.
fn queue_window(songs: usize, playing: usize, window: &Range<usize>) -> Range<usize> {
    if songs <= WINDOW {
        return 0..songs;
    }
    let fits = window.len() == WINDOW && window.end <= songs && window.contains(&playing);
    if fits
        && (window.start == 0 || playing - window.start >= WINDOW_EDGE)
        && (window.end == songs || window.end - playing > WINDOW_EDGE)
    {
        return window.clone();
    }
    let start = playing.saturating_sub(WINDOW_BEHIND).min(songs - WINDOW);
    start..start + WINDOW
}

/// Where the song playing in `before` continues in `after`. Movies keep their scheduled clock.
fn resume_song(before: &[Track], after: &[Track], elapsed: i64) -> Option<i64> {
    if before.iter().chain(after).any(|track| track.content_kind != "track") {
        return None;
    }
    let (index, pos) = position(before, elapsed)?;
    let target = after.iter().position(|track| track.id == before[index].id)?;
    Some(after[..target].iter().map(|track| track.dur).sum::<i64>() + pos)
}

#[derive(Default)]
struct Program {
    intro: Vec<Track>,
    after: Vec<Track>,
    title: String,
    after_title: String,
}

impl Program {
    fn intro_duration(&self) -> i64 {
        self.intro.iter().map(|track| track.dur).sum()
    }

    fn at(&self, elapsed: i64) -> (&[Track], &str, i64) {
        let duration = self.intro_duration();
        if elapsed < duration {
            (&self.intro, &self.title, elapsed)
        } else {
            (&self.after, &self.after_title, elapsed - duration)
        }
    }
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn replay_finished(replay: &Replay, at: i64, start: i64, now: i64) -> bool {
    start + now - at >= replay.duration
}

fn control_position(
    tracks: &[Track],
    current: Option<(usize, i64)>,
    action: Action,
    once: bool,
) -> Option<(usize, i64, i64)> {
    let (index, pos) = match action {
        Action::Next | Action::Previous => {
            let index = current?.0;
            let looping_songs = !once && tracks.iter().all(|track| track.content_kind == "track");
            let target = match action {
                Action::Next if index + 1 < tracks.len() => index + 1,
                Action::Next if looping_songs => 0,
                Action::Next => return None,
                Action::Previous if index > 0 => index - 1,
                Action::Previous if looping_songs => tracks.len().checked_sub(1)?,
                _ => 0,
            };
            (target, 0)
        }
        Action::Select { index } => (index, 0),
        Action::Seek { index, position_ms } if current?.0 == index => (index, position_ms),
        Action::SeekBy { index, delta_ms }
            if current?.0 == index && (-60_000..=60_000).contains(&delta_ms) =>
        {
            let end = tracks.get(index)?.dur.checked_sub(1)?;
            (index, (current?.1 + delta_ms).clamp(0, end))
        }
        _ => return None,
    };
    if !(0..tracks.get(index)?.dur).contains(&pos) {
        return None;
    }
    Some((
        index,
        pos,
        tracks[..index].iter().map(|item| item.dur).sum::<i64>() + pos,
    ))
}

fn utc_offset_minutes(epoch_ms: i64) -> i64 {
    let (day, millis) = clock(epoch_ms);
    (day * DAY_MS + millis - epoch_ms) / 60_000
}

// The guide, the live schedule and restarts must agree on the same station-day choice.
fn station_draw(host: &str, day: i64, minutes: u32, count: usize) -> usize {
    let mut value = 0xcbf29ce484222325u64;
    for byte in host.bytes().chain(day.to_le_bytes()).chain(minutes.to_le_bytes()) {
        value = (value ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((value ^ (value >> 31)) % count as u64) as usize
}

fn calendar_date(day: i64) -> String {
    civil_date(day, false)
}

fn civil_date(day: i64, include_year: bool) -> String {
    let seconds = (day * 86_400) as _;
    let mut date: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&seconds, &mut date) }.is_null() {
        return String::new();
    }
    if include_year {
        format!(
            "{:04}-{:02}-{:02}",
            date.tm_year + 1900,
            date.tm_mon + 1,
            date.tm_mday
        )
    } else {
        format!("{:02}-{:02}", date.tm_mon + 1, date.tm_mday)
    }
}

fn navigate_song(tracks: &[Track], index: usize, cmd: lan::Cmd) -> Option<(usize, i64)> {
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

fn after_failed_track(
    tracks: &[Track], index: usize, failed: &HashSet<String>,
) -> Option<i64> {
    let next = (1..tracks.len()).map(|step| (index + step) % tracks.len())
        .find(|next| !failed.contains(&tracks[*next].id))?;
    Some(tracks[..next].iter().map(|track| track.dur).sum())
}

fn position(tracks: &[Track], elapsed: i64) -> Option<(usize, i64)> {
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
    fn shared_playhead_selects_and_seeks_movies_without_reordering() {
        let tracks = [
            lan::QueueTrack {
                dur: 500,
                content_kind: "movie".into(),
                ..Default::default()
            },
            lan::QueueTrack {
                dur: 800,
                content_kind: "movie".into(),
                ..Default::default()
            },
        ]
        .map(Arc::new);
        assert_eq!(
            control_position(&tracks, Some((1, 700)), Action::Select { index: 0 }, true),
            Some((0, 0, 0))
        );
        assert_eq!(
            control_position(
                &tracks,
                Some((1, 700)),
                Action::Seek {
                    index: 1,
                    position_ms: 0
                },
                true
            ),
            Some((1, 0, 500))
        );
        assert_eq!(
            control_position(
                &tracks,
                Some((0, 0)),
                Action::Seek {
                    index: 1,
                    position_ms: 0
                },
                true
            ),
            None
        );
        assert_eq!(
            control_position(
                &tracks,
                Some((1, 0)),
                Action::Seek {
                    index: 1,
                    position_ms: 800
                },
                true
            ),
            None
        );
        assert_eq!(
            control_position(&tracks, Some((0, 0)), Action::Next, true),
            Some((1, 0, 500))
        );
        assert_eq!(
            control_position(&tracks, Some((1, 0)), Action::Next, true),
            None
        );
        assert_eq!(
            control_position(&tracks, Some((0, 100)), Action::Previous, true),
            Some((0, 0, 0))
        );
        let replay = Replay {
            tracks: tracks.to_vec(),
            title: "Movies".into(),
            duration: 1300,
        };
        assert!(!replay_finished(&replay, 10000, 500, 10799));
        assert!(replay_finished(&replay, 10000, 500, 10800));
    }

    #[test]
    fn relative_seek_uses_host_position_and_stays_in_current_item() {
        let tracks = [
            lan::QueueTrack {
                dur: 90_000,
                ..Default::default()
            },
            lan::QueueTrack {
                dur: 110_000,
                ..Default::default()
            },
        ]
        .map(Arc::new);
        let by = |i, delta_ms| Action::SeekBy { index: i, delta_ms };
        assert_eq!(
            control_position(&tracks, Some((1, 45_000)), by(1, 30_000), true),
            Some((1, 75_000, 165_000))
        );
        assert_eq!(
            control_position(&tracks, Some((1, 105_000)), by(1, 30_000), true),
            Some((1, 109_999, 199_999))
        );
        assert_eq!(
            control_position(&tracks, Some((1, 5_000)), by(1, -30_000), true),
            Some((1, 0, 90_000))
        );
        assert_eq!(
            control_position(&tracks, Some((1, 10_000)), by(0, 30_000), true),
            None
        );
        assert_eq!(
            control_position(&tracks, Some((1, 10_000)), by(1, i64::MIN), true),
            None
        );
    }

    #[test]
    fn delayed_control_never_applies_after_timeout_or_queue_change() {
        let (reply, _result) = mpsc::sync_channel(1);
        let now = Instant::now();
        let control = Control {
            request: ControlRequest {
                host: "test".into(),
                generation: 12,
                action: Action::Select { index: 0 },
            },
            reply,
            deadline: now + CONTROL_TIMEOUT,
            peer: "10.0.0.2".parse().unwrap(),
            expected_index: None,
        };
        assert_eq!(control.check(now, 12, false), Ok(()));
        assert_eq!(control.check(now, 13, false), Err(409));
        assert_eq!(control.check(now, 12, true), Err(409));
        assert_eq!(control.check(now + CONTROL_TIMEOUT, 12, false), Err(503));
    }

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn guide_fixture(calendar_date: &str, duration: i64) -> (Fixture, Arc<Station>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static FIXTURES: AtomicUsize = AtomicUsize::new(0);
        let id = FIXTURES.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "relay-guide-{}-{}-{id}",
            std::process::id(),
            wall_ms()
        ));
        fs::create_dir(&dir).unwrap();
        let fixture = Fixture(dir.clone());
        fs::write(dir.join("ready.mp4"), []).unwrap();
        fs::write(dir.join("fallback.mp3"), []).unwrap();
        let schedule = dir.join("day.md");
        fs::write(&schedule, r#"<ct-schedule at="10:00"><ct-playlist title="Morning" src="local:fallback"></ct-playlist></ct-schedule><ct-schedule at="18:00" action="once"><ct-playlist title="Movies" src="local:year-catalog"></ct-playlist><ct-playlist title="Music" src="local:fallback"></ct-playlist></ct-schedule><ct-schedule at="23:00"><ct-playlist title="Sleep" src="local:fallback"></ct-playlist></ct-schedule>"#).unwrap();
        let row = |id: &str, path: &str| serde_json::json!({ "id": id, "title": id, "path": path, "duration_ms": duration });
        let ready = row("ready", "ready.mp4");
        let config = dir.join("config.json");
        fs::write(&config, serde_json::json!({
            "schedule": schedule, "media_root": dir, "media_origin": "http://10.0.0.1:8088",
            "host": "test", "name": "Test", "fallback": "fallback",
            "playlists": {"fallback": [row("fallback", "fallback.mp3")]},
            "calendar": {"12-22": [], "12-23": [ready.clone(), row("missing", "missing.mp4")], (calendar_date): [ready]},
            "song_controllers": ["10.0.0.2"], "schedule_controllers": ["10.0.0.3"]
        }).to_string()).unwrap();
        (fixture, Station::load(&config).unwrap())
    }

    #[test]
    fn private_media_playlists_are_scoped_and_hide_file_paths() {
        let (fixture, _) = guide_fixture(&calendar_date(clock(wall_ms()).0), 600_000);
        let path = fixture.0.join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["media_receivers"] = serde_json::json!(["10.0.0.50"]);
        config["playlists"]["fallback"][0]["duration_ms"] = 0.into();
        fs::write(&path, config.to_string()).unwrap();
        let station = Station::load(&path).unwrap();
        assert!(station.media_allowed("10.0.0.50".parse().unwrap()));
        assert!(!station.media_allowed("10.0.0.51".parse().unwrap()));
        assert!(!station.media_allowed("127.0.0.1".parse().unwrap()));
        assert_eq!(
            station.media_playlist("fallback").as_deref(),
            Some("#EXTM3U\n#EXTINF:-1,fallback\n/lancast/media/fallback.mp3\n")
        );
        fs::remove_file(fixture.0.join("fallback.mp3")).unwrap();
        assert!(station.media_playlist("fallback").is_none());
    }

    #[test]
    fn stale_nintendo_duration_is_excluded_from_the_live_schedule() {
        let (fixture, _) = guide_fixture(&calendar_date(clock(wall_ms()).0), 600_000);
        let config_path = fixture.0.join("config.json");
        let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["live_synthesis"] = true.into();
        config["playlists"]["nintendo"] = serde_json::json!([
            {"id":"stale","title":"Stale","path":"stale.NSF","duration_ms":600_000},
            {"id":"valid","title":"Valid","path":"valid.nsfe","duration_ms":42_000,"chip_fade_ms":2_000}
        ]);
        fs::write(fixture.0.join("stale.NSF"), []).unwrap();
        fs::write(fixture.0.join("valid.nsfe"), []).unwrap();
        fs::write(&config_path, config.to_string()).unwrap();
        let station = Station::load(&config_path).unwrap();
        let rows = &station.config.playlists["nintendo"];
        assert!(rows[0].track.is_none());
        assert_eq!(rows[1].track.as_ref().unwrap().dur, 42_000);
        assert_eq!(station.chip_fades["valid"], Some(2_000));
        assert_eq!(station.config.playlists["fallback"][0].track.as_ref().unwrap().dur, 600_000);
    }

    #[test]
    fn ambient_draw_keeps_playlists_separate_and_works_after_movies() {
        let day = clock(wall_ms()).0;
        let (fixture, _) = guide_fixture(&calendar_date(day), 90_000);
        fs::write(fixture.0.join("chip.spc"), []).unwrap();
        let config_path = fixture.0.join("config.json");
        let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["playlists"]["chip"] = serde_json::json!([
            {"id":"chip","title":"Chip","path":"chip.spc","duration_ms":42_000}
        ]);
        config["live_synthesis"] = true.into();
        fs::write(&config_path, config.to_string()).unwrap();
        fs::write(fixture.0.join("day.md"), r#"
            <ct-schedule at="10:00" action="draw">
              <ct-playlist title="Ambient" src="local:fallback"/>
              <ct-playlist title="Chip" src="local:chip"/>
            </ct-schedule>
            <ct-schedule at="18:00" action="once" pick="random">
              <ct-playlist title="Movies" src="local:year-catalog"/>
              <ct-playlist title="Ambient" src="local:fallback"/>
              <ct-playlist title="Chip" src="local:chip"/>
            </ct-schedule>
        "#).unwrap();
        let station = Station::load(&config_path).unwrap();
        let mut selected = std::collections::HashSet::new();
        for sample in day..day + 16 {
            for slot in &station.schedule {
                let program = station.program(slot, sample);
                assert_eq!(program.after.len(), 1);
                assert_eq!(program.after, station.program(slot, sample).after);
                selected.insert(program.after_title);
            }
        }
        assert_eq!(selected, ["Ambient".to_owned(), "Chip".to_owned()].into());
        assert_eq!(station.program(&station.schedule[1], day).intro.len(), 1);

        config["live_synthesis"] = false.into();
        fs::write(config_path, config.to_string()).unwrap();
        let disabled = Station::load(&fixture.0.join("config.json")).unwrap();
        assert_eq!(disabled.program(&disabled.schedule[0], day).after[0].id, "fallback");
    }

    #[test]
    fn an_overloaded_track_advances_without_retrying_failed_tracks() {
        let rows = [
            lan::QueueTrack { id: "first".into(), dur: 4000, ..Default::default() },
            lan::QueueTrack { id: "second".into(), dur: 5000, ..Default::default() },
            lan::QueueTrack { id: "third".into(), dur: 6000, ..Default::default() },
        ]
        .map(Arc::new);
        assert_eq!(after_failed_track(&rows, 0, &["first".into()].into()), Some(4000));
        assert_eq!(after_failed_track(&rows, 0, &["first".into(), "second".into()].into()), Some(9000));
        assert_eq!(after_failed_track(&rows, 0, &["first".into(), "second".into(), "third".into()].into()), None);
    }

    #[test]
    fn scheduled_movies_fit_bedtime_without_shortening_manual_replay() {
        let day = clock(wall_ms()).0 + 1;
        let date = calendar_date(day);
        let (fixture, _) = guide_fixture(&date, 90_000);
        let config_path = fixture.0.join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let rows: Vec<_> = [120, 190, 180]
            .into_iter()
            .enumerate()
            .map(|(index, minutes)| {
                let id = format!("movie-{index}");
                let path = format!("{id}.mp4");
                fs::write(fixture.0.join(&path), []).unwrap();
                serde_json::json!({"id":id,"title":id,"path":path,"duration_ms":minutes * 60_000})
            })
            .collect();
        config["calendar"][&date] = rows.into();
        fs::write(&config_path, config.to_string()).unwrap();
        let path = fixture.0.join("day.md");
        let original = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            original.replace(
                "at=\"18:00\" action=\"once\"",
                "at=\"18:00\" action=\"once\" stop=\"23:00\"",
            ),
        )
        .unwrap();
        let station = Station::load(&config_path).unwrap();
        let program = station.program(&station.schedule[1], day);
        assert_eq!(movie_titles(&program.intro), ["movie-0", "movie-2"]);
        assert_eq!(program.intro_duration(), 5 * 3_600_000);
        let mut cache = BTreeMap::new();
        assert_eq!(station.timing(day, 23 * 3_600_000, &mut cache), (2, day, 0));
        assert_eq!(
            station.replay(1080, Some(&date), day).unwrap().tracks.len(),
            3
        );
        let civil_start = day * DAY_MS + 18 * 3_600_000;
        let start = civil_start - 60_000 * utc_offset_minutes(civil_start);
        let guide = station.project(start, None, &mut cache);
        assert_eq!(guide[0].movies, ["movie-0", "movie-2"]);
        assert_eq!(guide[0].ends_at_ms, Some(start + 5 * 3_600_000));
        assert_eq!(guide[1].title, "Sleep");
        for invalid in ["23:01", "18:00", "24:00", "later"] {
            fs::write(
                &path,
                original.replace(
                    "at=\"18:00\" action=\"once\"",
                    &format!("at=\"18:00\" action=\"once\" stop=\"{invalid}\""),
                ),
            )
            .unwrap();
            assert!(Station::load(&config_path).is_err(), "{invalid}");
        }
    }

    #[test]
    fn scheduled_calendar_keeps_past_and_manual_lineups_after_activation() {
        let before = clock(wall_ms()).0;
        let after = before + 1;
        let before_key = calendar_date(before);
        let after_key = calendar_date(after);
        let (fixture, _) = guide_fixture(&before_key, 120_000);
        let path = fixture.0.join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let original = config["calendar"][&before_key].clone();
        config["calendar"][&after_key] = original.clone();
        config["scheduled_calendar_from"] = civil_date(after, true).into();
        config["scheduled_calendar"][&before_key] = serde_json::json!([]);
        config["scheduled_calendar"][&after_key] = serde_json::json!([]);
        fs::write(&path, config.to_string()).unwrap();
        let station = Station::load(&path).unwrap();
        let movie_slot = &station.schedule[1];
        assert_eq!(
            movie_titles(&station.program(movie_slot, before).intro),
            ["ready"]
        );
        assert!(station.program(movie_slot, after).intro.is_empty());
        assert_eq!(
            movie_titles(
                &station
                    .replay(1080, Some(&after_key), after)
                    .unwrap()
                    .tracks
            ),
            ["ready"]
        );
    }

    #[test]
    fn guide_projects_overnight_movies_and_replay_from_the_same_station() {
        // Choose a date relative to the test clock, several days from today's transitions.
        let day = clock(wall_ms()).0 + 3;
        let civil_start = day * DAY_MS + 18 * 3_600_000;
        let start = civil_start - 60_000 * utc_offset_minutes(civil_start);
        let duration = 7 * 3_600_000 + 12_345;
        let (fixture, station) = guide_fixture(&calendar_date(day), duration);
        let mut cache = BTreeMap::new();
        let guide = station.project(start, None, &mut cache);
        let movies = &guide[0];
        assert_eq!(movies.title, "Movies");
        assert_eq!(movies.movies, ["ready"]);
        assert_eq!(movies.starts_at_ms, start);
        let end = start + duration;
        assert_eq!(movies.ends_at_ms, Some(end));
        assert_ne!(movies.end_local_date.as_ref(), Some(&movies.local_date));
        assert_eq!(guide[1].title, "Sleep");
        assert_eq!(guide[1].starts_at_ms, end);
        assert_eq!(guide[1].delay, Some("movies"));

        let replay = station
            .replay(1080, Some(&calendar_date(day)), day)
            .unwrap();
        let short_end = start + 30_001;
        let interrupted = station.project(start, Some((&replay, start, short_end)), &mut cache);
        assert!(interrupted[0].replay && interrupted[0].on_now);
        assert_eq!(interrupted[0].ends_at_ms, Some(short_end));
        assert_eq!(interrupted[1].starts_at_ms, short_end);
        assert_eq!(interrupted[1].title, "Movies");
        assert_eq!(interrupted[1].delay, Some("replay"));

        fs::remove_file(fixture.0.join("ready.mp4")).unwrap();
        assert!(station.check_files(station.files.keys()));
        assert!(!station.check_files(station.files.keys()), "only a change counts");
        cache.clear();
        let guide = station.project(start, None, &mut cache);
        assert_eq!(guide[0].title, "Music");
        assert!(guide.iter().all(|row| row.movies.is_empty()));
        assert_eq!(guide[1].title, "Sleep");
        assert_eq!(guide[1].delay, None);
    }

    #[test]
    fn guide_http_route_is_read_only_and_discloses_no_media_paths() {
        let now = wall_ms();
        let (fixture, station) = guide_fixture(&calendar_date(clock(now).0), 600_000);
        let programs = station.project(now, None, &mut BTreeMap::new());
        *station.guide.lock().unwrap() = Guide {
            generated_at_ms: now,
            revision: 3,
            programs,
        };
        let request = |method: &str, path: &str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            write!(
                client,
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\n\r\n",
                listener.local_addr().unwrap()
            )
            .unwrap();
            let (stream, _) = listener.accept().unwrap();
            crate::handle(stream, &fixture.0, Some(&station), false).unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            reply
        };
        let reply = request("GET", "/lancast/forecast");
        let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"));
        assert!(headers.contains("Cache-Control: no-store"));
        assert!(headers.contains("Access-Control-Allow-Origin: null"));
        let data: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(data["horizon_end_ms"], now + DAY_MS);
        assert_eq!(data["revision"], 3);
        assert!(!body.contains("ready.mp4") && !body.contains("media_origin"));
        assert!(request("POST", "/lancast/forecast").starts_with("HTTP/1.1 405"));
        assert!(request("POST", "/lancast/control").starts_with("HTTP/1.1 403"));
        station.guide.lock().unwrap().generated_at_ms -= 61_000;
        assert!(request("GET", "/lancast/forecast").starts_with("HTTP/1.1 503"));
    }

    #[test]
    fn guide_preserves_wall_time_through_the_next_dst_transition() {
        let now = wall_ms();
        let initial_offset = utc_offset_minutes(now);
        let Some(after) = (1..=370)
            .map(|day| now + day * DAY_MS)
            .find(|&time| utc_offset_minutes(time) != initial_offset)
        else {
            return;
        };
        let transition = (after - DAY_MS..=after)
            .step_by(60_000)
            .find(|&time| utc_offset_minutes(time) != initial_offset)
            .unwrap();
        let start = transition - 8 * 3_600_000;
        let (_fixture, station) = guide_fixture("", 60_000);
        let programs = station.project(start, None, &mut BTreeMap::new());
        let crossing = programs
            .iter()
            .find(|row| {
                row.starts_at_ms < transition && row.ends_at_ms.is_some_and(|end| end > transition)
            })
            .unwrap();
        assert_eq!(crossing.start_offset_minutes, initial_offset);
        assert_eq!(
            crossing.end_offset_minutes,
            Some(utc_offset_minutes(transition))
        );
    }

    #[test]
    fn replay_only_lists_complete_approved_calendar_days() {
        let (_fixture, station) = guide_fixture("12-24", 20_000);
        for date in ["12-22", "12-23"] {
            assert!(station.replay(1080, Some(date), 0).is_none());
        }
        let replay = station.replay(1080, Some("12-24"), 0).unwrap();
        assert_eq!(replay.tracks.len(), 1);
        assert_eq!(replay.tracks[0].id, "ready");
        assert!(station.replay(1081, Some("12-24"), 0).is_none());
        assert!(!station.control_allowed("10.0.0.2".parse().unwrap()));
        assert!(station.control_allowed("10.0.0.3".parse().unwrap()));
    }

    #[test]
    fn control_wire_format_keeps_queue_generation_and_target() {
        let request: ControlRequest = serde_json::from_str(
            r#"{"host":"test","generation":1798305332022,"action":"seek","index":1,"position_ms":0}"#
        ).unwrap();
        assert_eq!(request.generation, 1798305332022);
        assert!(matches!(
            request.action,
            Action::Seek {
                index: 1,
                position_ms: 0
            }
        ));
        assert!(serde_json::from_str::<ControlRequest>(
            r#"{"host":"test","generation":2,"action":"enqueue","url":"https://example.invalid"}"#
        )
        .is_err());
    }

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
        ]
        .map(Arc::new);
        assert_eq!(position(&tracks, 0), Some((0, 0)));
        assert_eq!(position(&tracks, 8_001), Some((1, 1)));
        assert_eq!(position(&tracks, 20_100), Some((2, 100)));
        assert_eq!(position(&tracks, 25_200), Some((0, 200)));
        assert_eq!(position(&[], 999), None);
    }

    #[test]
    fn evening_movies_run_once_then_ambient_without_waiting_for_a_new_slot() {
        let track = |id: &str, dur| Arc::new(lan::QueueTrack {
            id: id.into(),
            dur,
            ..Default::default()
        });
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
    fn account_control_rejects_a_wrong_owner_before_queueing() {
        let config = serde_json::from_value(serde_json::json!({
            "schedule": "/unused", "media_root": "/unused",
            "media_origin": "http://10.0.0.109:8088", "host": "station", "name": "Station",
            "fallback": "ambient", "playlists": {},
            "account_control": {
                "owner": "station-owner", "bind": "127.0.0.1:18954",
                "certificate": "/unused/cert", "key": "/unused/key",
            },
        })).unwrap();
        let station = Station {
            config,
            schedule: Vec::new(),
            files: BTreeMap::new(),
            subsongs: BTreeMap::new(),
            chip_fades: BTreeMap::new(),
            broadcast: Arc::new(Broadcast::default()),
            streams: Mutex::new(0),
            control: Mutex::new(None),
            guide: Mutex::new(Guide { generated_at_ms: 0, revision: 0, programs: Vec::new() }),
            time_zone: None,
            availability: Availability::default(),
        };
        let source = "10.0.0.55".parse().unwrap();
        assert!(!station.control_allowed(source));
        assert_eq!(
            station.account_control(source, "other-owner", "station".into(), 1, 0, crate::account_control::Action::Next),
            403,
        );
        assert_eq!(
            station.account_control(source, "station-owner", "ghost-station".into(), 1, 0, crate::account_control::Action::Next),
            409,
        );
        assert_eq!(
            station.account_control(source, "station-owner", "station".into(), 1, 0, crate::account_control::Action::Next),
            503,
            "a verified matching owner reaches the control queue",
        );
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
                scheduled_calendar: BTreeMap::new(),
                scheduled_calendar_from: None,
                song_controllers: Vec::new(),
                schedule_controllers: Vec::new(),
                media_receivers: Vec::new(),
                account_control: None,
                live_synthesis: false,
                discovery_port: discovery_port(),
                queue_port: queue_port(),
            },
            schedule: schedule::parse_day_schedule(
                r#"<ct-schedule at="18:00" action="once"><ct-playlist src="local:year-catalog"></ct-playlist><ct-playlist src="local:ambient"></ct-playlist></ct-schedule>
                   <ct-schedule at="23:00"><ct-playlist src="local:sleep"></ct-playlist></ct-schedule>"#,
            ),
            files: BTreeMap::new(),
            subsongs: BTreeMap::new(),
            chip_fades: BTreeMap::new(),
            broadcast: Arc::new(Broadcast::default()),
            streams: Mutex::new(0),
            control: Mutex::new(None),
            guide: Mutex::new(Guide::default()),
            time_zone: std::env::var("TZ").ok().or_else(|| {
                let path = fs::read_link("/etc/localtime").ok()?;
                Some(path.to_str()?.split_once("zoneinfo/")?.1.into())
            }),
            availability: Availability::default(),
        };
        let hour = 3_600_000;
        let minute = 60_000;
        let mut cached = BTreeMap::new();
        cached.insert(
            (8, 0),
            Program {
                intro: vec![Arc::new(lan::QueueTrack {
                    dur: 6 * hour + 20 * minute,
                    ..Default::default()
                })],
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
        let song = |dur| Arc::new(lan::QueueTrack {
            dur,
            content_kind: "track".into(),
            ..Default::default()
        });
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
        Arc::make_mut(&mut mixed[1]).content_kind = "movie".into();
        assert_eq!(navigate_song(&mixed, 0, lan::Cmd::Next), None);
        assert_eq!(navigate_song(&mixed, 1, lan::Cmd::Next), None);
    }

    fn song(id: &str, dur: i64) -> Track {
        Arc::new(lan::QueueTrack { id: id.into(), dur, content_kind: "track".into(), ..Default::default() })
    }

    #[test]
    fn a_long_lineup_is_served_as_a_window_that_moves_only_near_its_edge() {
        assert_eq!(queue_window(0, 0, &(0..0)), 0..0);
        assert_eq!(queue_window(200, 199, &(0..0)), 0..200);
        let songs = 10_000;
        let (mut window, mut moves) = (0..0, 0);
        for playing in 0..songs {
            let next = queue_window(songs, playing, &window);
            assert!(next.contains(&playing) && next.len() == WINDOW && next.end <= songs);
            assert!(next.end == songs || next.end - playing > WINDOW_EDGE, "room for the next songs");
            assert!(next.start == 0 || playing - next.start >= WINDOW_EDGE, "room for earlier songs");
            moves += usize::from(next != window);
            window = next;
        }
        assert!(moves < 90, "{moves} moves");
        assert_eq!(window, 9_800..10_000);
        assert_eq!(queue_window(songs, 0, &window), 0..200, "the lineup wraps");
        assert_eq!(queue_window(100, 10, &window), 0..100, "a shorter lineup");
    }

    #[test]
    fn receivers_control_songs_by_their_place_in_the_window() {
        let lineup: Vec<Track> = (0..1_000).map(|id| song(&id.to_string(), 1_000)).collect();
        let current = Some((455, 200));
        let at = |action: Action| control_position(&lineup, current, action.in_lineup(&(405..605)), false);
        assert_eq!(at(Action::Select { index: 60 }), Some((465, 0, 465_000)));
        assert_eq!(at(Action::Seek { index: 50, position_ms: 700 }), Some((455, 700, 455_700)));
        assert_eq!(at(Action::SeekBy { index: 50, delta_ms: 300 }), Some((455, 500, 455_500)));
        assert_eq!(at(Action::Seek { index: 455, position_ms: 0 }), None);
        assert_eq!(at(Action::Select { index: 200 }), None, "outside the window");
        assert_eq!(at(Action::Select { index: usize::MAX }), None);
        assert_eq!(at(Action::Next), Some((456, 0, 456_000)));
    }

    #[test]
    fn a_file_change_elsewhere_keeps_the_current_song() {
        let before = [song("a", 5_000), song("b", 5_000), song("c", 5_000)];
        let after = [before[1].clone(), before[2].clone()];
        assert_eq!(resume_song(&before, &after, 12_000), Some(7_000));
        assert_eq!(resume_song(&before, &after, 2_000), None, "the current song is gone");
        let mut movies = before.clone();
        Arc::make_mut(&mut movies[0]).content_kind = "movie".into();
        assert_eq!(resume_song(&movies, &after, 12_000), None);
    }

    /// `(name, songs, minutes each)`. Files are left out, so load marks them missing and the tests clear that.
    fn rotating_station(slots: &str, lists: &[(&str, usize, i64)]) -> io::Result<(Fixture, Arc<Station>)> {
        let (fixture, _) = guide_fixture("12-24", 60_000);
        let path = fixture.0.join("config.json");
        let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        for (name, songs, minutes) in lists {
            config["playlists"][*name] = (0..*songs)
                .map(|n| serde_json::json!({
                    "id": format!("{name}-{n}"), "title": format!("{name} {n}"),
                    "path": format!("{name}-{n}.mp3"), "duration_ms": minutes * 60_000,
                }))
                .collect();
        }
        fs::write(&path, config.to_string())?;
        fs::write(fixture.0.join("day.md"), slots)?;
        let station = Station::load(&path)?;
        *station.availability.missing.lock().unwrap() = Arc::default();
        Ok((fixture, station))
    }

    /// Songs that finish before the next slot starts.
    fn aired(station: &Station, slot: usize, day: i64) -> Vec<String> {
        let slot = &station.schedule[slot];
        let program = station.program(slot, day);
        let mut left = station.slot_length(slot) - program.intro_duration();
        program.after.iter()
            .take_while(|track| { left -= track.dur; left >= 0 })
            .map(|track| track.id.clone())
            .collect()
    }

    const CASUAL: &str = r#"
        <ct-schedule at="13:00" action="mix" rotate="daily">
          <ct-playlist title="Casual" src="local:casual"/><ct-playlist title="Remix" src="local:remix"/>
          <ct-playlist title="Tiny" src="local:tiny"/>
        </ct-schedule>
        <ct-schedule at="17:00"><ct-playlist title="Sleep" src="local:fallback"/></ct-schedule>"#;

    #[test]
    fn a_rotating_mix_plays_every_song_before_repeating_any() {
        let (_fixture, station) = rotating_station(CASUAL, &[("casual", 61, 4), ("remix", 700, 4), ("tiny", 2, 4)]).unwrap();
        let mut history = Vec::new();
        for day in ROTATION_START..ROTATION_START + 30 {
            let today = aired(&station, 0, day);
            assert_eq!(today.len(), 60, "4 hours of 4-minute songs");
            assert_eq!(today, aired(&station, 0, day), "a restart picks the same songs");
            assert_eq!(today.iter().filter(|id| id.starts_with("tiny")).count(), 2, "once a day each");
            assert_eq!(today.iter().collect::<HashSet<_>>().len(), 60);
            assert!(today.iter().filter(|id| id.starts_with("casual")).count() >= 29, "equal turns");
            history.extend(today);
        }
        for (list, songs) in [("casual", 61), ("remix", 700)] {
            let plays: Vec<_> = history.iter().filter(|id| id.starts_with(list)).collect();
            assert!(plays.len() > songs, "{list} covers more than one round");
            for round in plays.windows(songs) {
                assert_eq!(round.iter().collect::<HashSet<_>>().len(), songs, "{list} repeated early");
            }
        }
    }

    #[test]
    fn slots_without_rotate_still_start_at_their_first_song() {
        let slots = CASUAL.replace(r#" rotate="daily""#, "");
        let (_fixture, station) = rotating_station(&slots, &[("casual", 9, 4), ("remix", 9, 4), ("tiny", 2, 4)]).unwrap();
        for day in [ROTATION_START, ROTATION_START + 9] {
            assert_eq!(aired(&station, 0, day)[..4], ["casual-0", "remix-0", "tiny-0", "casual-1"]);
        }
    }

    #[test]
    fn a_rotating_draw_and_the_music_after_movies_continue_across_days() {
        let slots = r#"
            <ct-schedule at="10:00" action="draw" rotate="daily">
              <ct-playlist title="Ambient" src="local:ambient"/><ct-playlist title="Chip" src="local:chip"/>
            </ct-schedule>
            <ct-schedule at="18:00" action="once" pick="random" rotate="daily">
              <ct-playlist title="Movies" src="local:year-catalog"/>
              <ct-playlist title="Ambient" src="local:ambient"/><ct-playlist title="Chip" src="local:chip"/>
            </ct-schedule>
            <ct-schedule at="23:00"><ct-playlist title="Sleep" src="local:fallback"/></ct-schedule>"#;
        let (_fixture, station) = rotating_station(slots, &[("ambient", 163, 5), ("chip", 48, 3)]).unwrap();
        for slot in [0, 1] {
            let mut last = BTreeMap::new();
            for day in ROTATION_START..ROTATION_START + 20 {
                let program = station.program(&station.schedule[slot], day);
                let today = aired(&station, slot, day);
                if let Some(next) = last.get(&program.after_title) {
                    assert_eq!(&program.after[0].id, next, "{} day {day}", program.after_title);
                }
                // A short list loops within the slot, so it starts the next day where it began.
                let next = program.after[today.len() % program.after.len()].id.clone();
                last.insert(program.after_title, next);
            }
            assert_eq!(last.len(), 2, "both lists were drawn");
        }
    }

    #[test]
    fn a_song_longer_than_its_slot_does_not_stop_the_rotation() {
        let slots = r#"<ct-schedule at="13:00" rotate="daily"><ct-playlist title="Long" src="local:long"/></ct-schedule>
            <ct-schedule at="14:00"><ct-playlist title="Sleep" src="local:fallback"/></ct-schedule>"#;
        let (_fixture, station) = rotating_station(slots, &[("long", 3, 90)]).unwrap();
        let first: HashSet<_> = (0..3)
            .map(|day| station.program(&station.schedule[0], ROTATION_START + day).after[0].id.clone())
            .collect();
        assert_eq!(first.len(), 3);
    }

    #[test]
    fn long_playlists_load_quickly_and_the_limits_hold() {
        let (_fixture, station) = rotating_station(CASUAL, &[("casual", 300, 4), ("remix", 10_500, 4), ("tiny", 2, 4)]).unwrap();
        let started = Instant::now();
        let program = station.program(&station.schedule[0], ROTATION_START + 3 * 365);
        assert_eq!(program.after.len(), 10_802);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let replay = station.replay(13 * 60, None, ROTATION_START).unwrap();
        assert_eq!(replay.duration, 4 * 3_600_000, "a replay is one slot long");
        assert!(rotating_station(CASUAL, &[("remix", MAX_PLAYLIST, 4)]).is_ok());
        assert!(rotating_station(CASUAL, &[("remix", MAX_PLAYLIST + 1, 4)]).is_err());
        let catalog = r#"<ct-schedule at="13:00" action="mix" rotate="daily"><ct-playlist src="local:year-catalog"/></ct-schedule>"#;
        assert!(rotating_station(catalog, &[]).is_err());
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
