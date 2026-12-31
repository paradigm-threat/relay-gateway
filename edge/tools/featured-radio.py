#!/usr/bin/env python3
"""Relay Edge public audio station. Media is pre-encoded and provisioned locally."""

import argparse
from io import BytesIO
from base64 import b64decode
from binascii import Error as Base64Error
from bisect import bisect_right
from copy import copy
from dataclasses import dataclass, field, replace
from datetime import datetime, time as local_time, timedelta
from functools import lru_cache
from hashlib import sha256
from hmac import compare_digest
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ipaddress import ip_address
import json
import logging
import os
from pathlib import Path
from queue import Empty, Full, Queue
from random import Random
import re
from selectors import DefaultSelector, EVENT_READ
from socket import SHUT_RD
import subprocess
from threading import Event, Lock, Thread
from typing import Optional
from urllib.parse import unquote
import time
import wave
from zoneinfo import ZoneInfo


MAX_METADATA = 8 * 1024 * 1024
MAX_TRACKS = 20_000
ID = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,127}\Z")
LOG = logging.getLogger("relay-radio")


def read_text(path):
    with path.open("rb") as stream:
        raw = stream.read(MAX_METADATA + 1)
    if len(raw) > MAX_METADATA:
        raise ValueError("station metadata exceeds size limit")
    return raw.decode("utf-8-sig")


def read_json(path):
    return json.loads(read_text(path))


@dataclass(frozen=True)
class Track:
    id: str
    title: str
    file: Path
    duration_ms: int


def approved_tracks(path, media_root):
    """An independent local approval list maps exact source references to local files."""
    data = read_json(path)
    if not isinstance(data, dict) or data.get("schema") != "relay.radio-clearance.v1":
        raise ValueError("invalid broadcast clearance document")
    tracks = data.get("tracks")
    if not isinstance(tracks, dict) or len(tracks) > MAX_TRACKS:
        raise ValueError("invalid broadcast clearance tracks")
    approved = {}
    ids = {}
    root = media_root.resolve(strict=True)
    for source, spec in tracks.items():
        if (
            not source or "\n" in source or "\r" in source or not isinstance(spec, dict)
            or not isinstance(spec.get("id"), str) or not ID.fullmatch(spec["id"])
            or not isinstance(spec.get("title"), str) or not 1 <= len(spec["title"]) <= 240
            or type(spec.get("duration_ms")) is not int or not 1000 <= spec["duration_ms"] <= 86_400_000
            or not isinstance(spec.get("file"), str)
        ):
            raise ValueError("invalid broadcast clearance entry")
        relative = Path(spec["file"])
        if relative.is_absolute() or ".." in relative.parts or relative.suffix.lower() != ".mp3":
            raise ValueError("broadcast media must be a relative MP3 path")
        file = (root / relative).resolve()
        if root not in file.parents:
            raise ValueError("broadcast media escapes the approved root")
        source_format = Path(unquote(source.partition("#")[0].partition("?")[0])).suffix.lower()
        if source_format in {".nsf", ".nsfe"} and spec["duration_ms"] >= 600_000:
            LOG.warning("Holding back %s because its Nintendo playback duration is unresolved", spec["id"])
            continue
        track = Track(spec["id"], spec["title"], file, spec["duration_ms"])
        if ids.setdefault(track.id, track) != track:
            raise ValueError("conflicting broadcast track IDs")
        if file.is_file():
            approved[source] = track
    return approved


def featured_sources(snapshot):
    """Resolve only repo-curated featured IDs, via the publisher's local M3U exports."""
    snapshot = snapshot.resolve(strict=True)
    manifest = read_json(snapshot / "featured.json")
    featured = manifest.get("featured") if isinstance(manifest, dict) else None
    if not isinstance(featured, list) or not featured:
        raise ValueError("missing featured playlists")
    sources = set()
    ids = set()
    for item in featured:
        playlist_id = item.get("id") if isinstance(item, dict) else None
        if not isinstance(playlist_id, str) or not ID.fullmatch(playlist_id) or playlist_id in ids:
            raise ValueError("invalid or duplicate featured playlist ID")
        ids.add(playlist_id)
        playlist = (snapshot / "playlists" / (playlist_id + ".m3u")).resolve(strict=True)
        if snapshot not in playlist.parents:
            raise ValueError("featured playlist escapes its revision")
        for line in read_text(playlist).splitlines():
            source = line.strip()
            if source and not source.startswith("#"):
                sources.add(source)
                if len(sources) > MAX_TRACKS:
                    raise ValueError("featured catalog is too large")
    return sorted(sources)


@dataclass(frozen=True)
class Rotation:
    revision: str
    anchor_ms: int
    tracks: tuple
    crossfade_ms: int = 0
    duration: int = field(init=False, compare=False)
    _lock: Lock = field(default_factory=Lock, compare=False, repr=False)
    _cycles: dict = field(default_factory=dict, compare=False, repr=False)

    def __post_init__(self):
        object.__setattr__(self, "duration", sum(track.duration_ms - self.crossfade_ms for track in self.tracks))

    def _shuffle(self, cycle):
        order = list(self.tracks)
        # With two tracks, a shuffle can only alternate without a boundary repeat.
        Random(f"{self.revision}:{0 if len(order) == 2 else cycle}").shuffle(order)
        return order

    def _order(self, cycle):
        with self._lock:
            if cycle not in self._cycles:
                order = self._shuffle(cycle)
                if cycle > 0 and len(order) > 2 and order[0] == self._shuffle(cycle - 1)[-1]:
                    order[0], order[1] = order[1], order[0]
                ends = []
                for track in order:
                    ends.append((ends[-1] if ends else 0) + track.duration_ms - self.crossfade_ms)
                self._cycles[cycle] = (order, ends)
                if len(self._cycles) > 2:
                    del self._cycles[next(iter(self._cycles))]
            return self._cycles[cycle]

    def view(self, now_ms):
        cycle, elapsed = divmod(max(0, now_ms - self.anchor_ms), self.duration)
        order, ends = self._order(cycle)
        index = bisect_right(ends, elapsed)
        start = ends[index - 1] if index else 0
        following = order[index + 1] if index + 1 < len(order) else self._order(cycle + 1)[0][0]
        return order[index], following, elapsed - start, now_ms + ends[index] - elapsed


    def outgoing(self, now_ms, offset_ms):
        if offset_ms >= self.crossfade_ms or now_ms - offset_ms <= self.anchor_ms:
            return None
        return self.view(now_ms - offset_ms - 1)[0]


@dataclass(frozen=True)
class Slot:
    start: local_time
    name: str
    tracks: tuple
    fade_ms: int


def scheduled_slots(path, clearance, featured, default_fade, ambient_game=()):
    config = read_json(path)
    if not isinstance(config, dict) or config.get("schema") != "relay.radio-daily.v1":
        raise ValueError("invalid daily radio schedule")
    zone = ZoneInfo(config["timezone"])
    programs = config["programs"]
    slots = []
    if not 1 <= len(config["slots"]) <= 48:
        raise ValueError("invalid daily radio slot count")
    for slot in config["slots"]:
        start = slot["start"]
        if not re.fullmatch(r"(?:[01][0-9]|2[0-3]):[0-5][0-9]", start):
            raise ValueError("invalid daily radio start")
        name = slot["program"]
        if not isinstance(name, str) or not ID.fullmatch(name):
            raise ValueError("invalid daily radio program")
        program = programs[name]
        sources = program["sources"]
        if sources == "featured":
            tracks = featured
        elif isinstance(sources, list) and all(isinstance(item, str) for item in sources):
            tracks = tuple(dict.fromkeys(clearance[item] for item in sources if item in clearance))
        else:
            raise ValueError("invalid radio program sources")
        if program.get("include_ambient_game") is True:
            tracks = tuple(dict.fromkeys((*tracks, *ambient_game)))
        fade = program.get("crossfade_ms", default_fade)
        if type(fade) is not int or not 0 <= fade <= 30_000:
            raise ValueError(f"invalid crossfade for {name}")
        if not tracks and program.get("allow_empty") is not True:
            raise ValueError(f"missing cleared recordings for {name}")
        fade = min(fade, min((track.duration_ms // 2 for track in tracks), default=0))
        slots.append(Slot(local_time.fromisoformat(start), name, tracks, fade))
    slots.sort(key=lambda slot: slot.start)
    if len({slot.start for slot in slots}) != len(slots):
        raise ValueError("duplicate daily radio start")
    return zone, tuple(slots)


@dataclass(frozen=True)
class DailyRotation:
    revision: str
    anchor_ms: int
    zone: ZoneInfo
    slots: tuple

    @property
    def tracks(self):
        return tuple(dict.fromkeys(track for slot in self.slots for track in slot.tracks))

    @lru_cache(maxsize=32)
    def _day(self, day):
        return tuple(
            (round(datetime.combine(day, slot.start, self.zone).timestamp() * 1000), slot)
            for slot in self.slots
        )

    @lru_cache(maxsize=32)
    def _rotation(self, start, slot):
        return Rotation(f"{self.revision}:{slot.name}:{start}", start, slot.tracks, slot.fade_ms)

    def program(self, now):
        day = datetime.fromtimestamp(now / 1000, self.zone).date()
        starts = self._day(day)
        elapsed = [entry for entry in starts if entry[0] <= now]
        future = [entry for entry in starts if entry[0] > now]
        start, slot = elapsed[-1] if elapsed else self._day(day - timedelta(days=1))[-1]
        end, next_slot = future[0] if future else self._day(day + timedelta(days=1))[0]
        return start, slot, end, next_slot

    def view(self, now):
        start, slot, end, next_slot = self.program(now)
        if not slot.tracks:
            return None, None, 0, end
        track, following, offset, next_change = self._rotation(start, slot).view(now)
        if next_change >= end:
            following = self._rotation(end, next_slot).view(end)[0] if next_slot.tracks else None
        return track, following, offset, min(next_change, end)

    def mix(self, now, offset):
        start, slot, _, _ = self.program(now)
        rotation = self._rotation(start, slot)
        if now - offset != start:
            return rotation.outgoing(now, offset), slot.fade_ms
        # A listener joining just after a program change hears the outgoing
        # recording at the boundary position, even if it was cut short.
        previous_start, previous_slot, _, _ = self.program(start - 1)
        if not previous_slot.tracks:
            return None, slot.fade_ms
        outgoing, _, previous_offset, _ = self._rotation(previous_start, previous_slot).view(start - 1)
        fade = min(max(slot.fade_ms, previous_slot.fade_ms), outgoing.duration_ms - previous_offset - 1,
                   min(track.duration_ms - slot.fade_ms for track in slot.tracks))
        if offset >= fade:
            return None, slot.fade_ms
        return replace(outgoing, duration_ms=previous_offset + 1 + fade), fade


def ffmpeg_command(ffmpeg, track, offset_ms, duration_ms, outgoing=None, crossfade_ms=0, encode=False):
    common = [ffmpeg, "-nostdin", "-loglevel", "error"]
    input_format = ["-protocol_whitelist", "file,pipe", "-f", "mp3"]
    output = ["-f", "mp3", "-write_xing", "0", "-id3v2_version", "0", "pipe:1"]
    offset = offset_ms / 1000
    duration = duration_ms / 1000
    if outgoing is None:
        codec = ["-ar", "44100", "-ac", "2", "-c:a", "libmp3lame", "-b:a", "128k"] if encode else ["-c:a", "copy"]
        return (common + ["-re", "-ss", str(offset)] + input_format + ["-i", str(track.file)]
                + ["-map", "0:a:0", "-t", str(duration)] + codec + output)

    fade = crossfade_ms / 1000
    tail = (outgoing.duration_ms - crossfade_ms) / 1000
    audio_format = "aformat=sample_fmts=fltp:sample_rates=44100:channel_layouts=stereo"
    # Start the pair at the original overlap boundary, then trim to the playhead
    # so a listener arriving halfway through hears the correct fade levels.
    timeline = (
        f"[0:a]{audio_format},apad=whole_dur={fade},atrim=duration={fade},asetpts=PTS-STARTPTS[tail];"
        f"[1:a]{audio_format},asetpts=PTS-STARTPTS[head];"
        f"[tail][head]acrossfade=d={fade}:c1=tri:c2=tri,"
        f"atrim=start={offset}:duration={duration},asetpts=PTS-STARTPTS,arealtime[mix]"
    )
    return (common + ["-ss", str(tail), "-t", str(fade)] + input_format + ["-i", str(outgoing.file)]
            + input_format + ["-i", str(track.file), "-filter_complex", timeline,
                              "-map", "[mix]", "-c:a", "libmp3lame", "-b:a", "128k"] + output)


def game_tracks(path, clearance):
    """Intersect the reviewed game inventory with the independent audio clearance."""
    if path is None:
        return (), ()
    try:
        catalog = read_json(path)
        if catalog["schema"] != "relay.radio-game.v1" or not isinstance(catalog["tracks"], list):
            raise ValueError("invalid game radio catalog")
        if len(catalog["tracks"]) > MAX_TRACKS:
            raise ValueError("too many game radio catalog entries")
        selected = {}
        seen_assets = set()
        for row in catalog["tracks"]:
            source, digest = row["source"], row["sha256"]
            if not isinstance(source, str) or not re.fullmatch(r"[a-f0-9]{64}", digest):
                raise ValueError("invalid game recording identity")
            if type(row["ambient"]) is not bool:
                raise ValueError("invalid ambient tag")
            track = clearance.get(source)
            if track and digest not in seen_assets and track.id not in selected:
                selected[track.id] = (track, row["ambient"])
                seen_assets.add(digest)
        return (tuple(track for track, _ in selected.values()),
                tuple(track for track, ambient in selected.values() if ambient))
    except (OSError, TypeError, ValueError, KeyError) as error:
        LOG.warning("Game radio catalog unavailable: %s", error)
        return (), ()


class ListenerPool:
    def __init__(self, limit):
        self.limit = limit
        self.lock = Lock()
        self.stations = []
        self.publishers = set()

    def count_locked(self):
        return sum(len(station.listeners) for station in self.stations)


class Station:
    def __init__(self, args, pool=None, name="georgia"):
        self.args = args
        self.name = name
        self.pool = pool if pool is not None else ListenerPool(args.max_listeners)
        self.lock = self.pool.lock
        self.changed = Event()
        self.listeners = set()
        self.pool.stations.append(self)
        self.accepted = None
        self.candidate = None
        self.sources = []
        self.loaded = (None, None)
        self.air = False
        self.bytes_sent = 0
        self.clock_start = time.monotonic()
        self.epoch_start = round(time.time() * 1000)

    def now(self):
        return self.epoch_start + round((time.monotonic() - self.clock_start) * 1000)

    def restore(self):
        try:
            cached = read_json(self.args.state)
            sources = cached["sources"]
            if (not isinstance(sources, list) or len(sources) > MAX_TRACKS
                    or not all(isinstance(source, str) for source in sources)):
                raise ValueError("invalid cached station sources")
            self.sources = sources
            return int(cached["anchor_ms"]), cached["revision"]
        except (OSError, KeyError, TypeError, ValueError):
            return self.now(), ""

    def signature(self):
        """Identify the current inputs without opening every approved recording."""
        paths = [self.args.clearance, self.args.media]
        if not getattr(self.args, "game_only", False):
            snapshot = self.args.snapshot.resolve(strict=True)
            paths.append(snapshot / "featured.json")
            paths += sorted((snapshot / "playlists").glob("*.m3u"))
        for name in ("schedule", "game_catalog"):
            path = getattr(self.args, name, None)
            if path is not None:
                paths.append(path)
        return tuple((str(path), info.st_ino, info.st_size, info.st_mtime_ns)
                     for path in paths for info in (path.stat(),))

    def load(self):
        """Validate the inputs once per change; a large library takes seconds to check."""
        try:
            key = self.signature()
        except OSError:
            key = None
        if key is not None and key == self.loaded[0]:
            return self.loaded[1]
        try:
            clearance = approved_tracks(self.args.clearance, self.args.media)
        except (OSError, ValueError):
            LOG.warning("Broadcast clearance unavailable")
            clearance = {}
            key = None
        games, ambient_game = game_tracks(getattr(self.args, "game_catalog", None), clearance)
        if getattr(self.args, "game_only", False):
            tracks = games
        else:
            try:
                self.sources = featured_sources(self.args.snapshot)
            except (OSError, ValueError):
                LOG.warning("Featured snapshot unavailable; using previous source list")
                key = None
            unique = {clearance[source].id: clearance[source] for source in self.sources if source in clearance}
            unique.update((track.id, track) for track in games)
            tracks = tuple(unique[name] for name in sorted(unique))
        crossfade_ms = min(self.args.crossfade_ms, min(track.duration_ms // 2 for track in tracks)) if len(tracks) > 1 else 0
        digest = sha256(str(crossfade_ms).encode())
        daily = None
        if getattr(self.args, "schedule", None) is not None:
            try:
                daily = scheduled_slots(self.args.schedule, clearance, tracks, crossfade_ms, ambient_game)
                zone, slots = daily
                digest.update(str(zone).encode())
                for slot in slots:
                    digest.update(repr(slot).encode())
                tracks = tuple(dict.fromkeys(track for slot in slots for track in slot.tracks))
            except (OSError, KeyError, TypeError, ValueError) as error:
                LOG.warning("Daily radio schedule unavailable: %s", error)
                tracks = ()
        for track in tracks:
            digest.update(json.dumps((track.id, track.title, str(track.file), track.duration_ms)).encode())
        self.loaded = (key, (set(clearance.values()), tracks, crossfade_ms, digest.hexdigest(), daily))
        return self.loaded[1]

    def refresh(self, anchor, revision):
        """Apply a validated revision at a track boundary; clearance removal is immediate."""
        cleared_tracks, tracks, crossfade_ms, identity, daily = self.load()
        now = self.now()

        def rotation(start):
            if daily:
                return DailyRotation(identity, start, *daily)
            return Rotation(identity, start, tracks, crossfade_ms)

        with self.lock:
            old = self.accepted
            if not tracks:
                self.accepted = None
                self.candidate = None
            elif old is None or not cleared_tracks.issuperset(old.tracks):
                self.accepted = rotation(anchor if revision == identity else now)
                self.candidate = None
            elif identity == old.revision:
                self.candidate = None
            else:
                if self.candidate is None or self.candidate[0] != identity:
                    track, _, _, boundary = old.view(now)
                    self.candidate = (identity, boundary if track is not None else now)
                if now >= self.candidate[1]:
                    self.accepted = rotation(self.candidate[1])
                    self.candidate = None
            self.air = self.args.on_air.is_file() and self.accepted is not None
            if not self.can_stream(now):
                self.listeners.clear()
            active = self.accepted
        if active and active != old:
            self.args.state.parent.mkdir(parents=True, exist_ok=True)
            temp = self.args.state.with_suffix(".tmp")
            with temp.open("w", encoding="utf-8") as stream:
                json.dump({"anchor_ms": active.anchor_ms, "revision": active.revision, "sources": self.sources}, stream)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temp, self.args.state)

    def can_stream(self, now):
        if not self.air or not self.args.on_air.is_file():
            return False
        if isinstance(self.accepted, DailyRotation):
            return bool(self.accepted.program(now)[1].tracks)
        return self.accepted is not None

    def subscribe(self):
        with self.lock:
            if not self.can_stream(self.now()) or self.pool.count_locked() >= self.pool.limit:
                return None
            listener = Queue(maxsize=16)
            self.listeners.add(listener)
            self.changed.set()
            return listener

    def connected(self, listener):
        with self.lock:
            return listener in self.listeners and self.can_stream(self.now())

    def fanout(self, chunk):
        """Send a chunk while holding the listener pool lock."""
        for listener in tuple(self.listeners):
            try:
                listener.put_nowait(chunk)
            except Full:
                self.listeners.discard(listener)

    def pump(self, track, offset, rotation, end, refresh_at, outgoing, fade, duration_ms):
        command = ffmpeg_command(
            self.args.ffmpeg, track, offset, duration_ms, outgoing, fade, self.args.encode,
        )
        try:
            process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        except OSError:
            LOG.error("Could not start the radio audio process")
            return
        try:
            with DefaultSelector() as selector:
                selector.register(process.stdout, EVENT_READ)
                while self.now() < end and self.args.on_air.is_file():
                    if time.monotonic() >= refresh_at:
                        self.refresh(0, "")
                        refresh_at = time.monotonic() + 2
                    with self.lock:
                        if rotation is not self.accepted or not self.listeners:
                            return
                    if not selector.select(0.25):
                        continue
                    chunk = os.read(process.stdout.fileno(), 4096)
                    if not chunk:
                        return
                    with self.lock:
                        self.fanout(chunk)
        finally:
            if process.poll() is None:
                process.kill()
            process.wait()
            process.stdout.close()

    def run(self):
        anchor, revision = self.restore()
        refresh_at = 0.0
        while True:
            self.changed.clear()
            if time.monotonic() >= refresh_at or (self.candidate and self.now() >= self.candidate[1]):
                try:
                    self.refresh(anchor, revision)
                except OSError:
                    LOG.exception("Could not persist station state")
                refresh_at = time.monotonic() + 2
            now = self.now()
            with self.lock:
                active = self.accepted if self.listeners and self.can_stream(now) else None
            delay = 0.25
            if active is not None:
                track, _, offset, end = active.view(now)
                if isinstance(active, DailyRotation):
                    outgoing, fade = active.mix(now, offset)
                else:
                    outgoing, fade = active.outgoing(now, offset), active.crossfade_ms
                self.pump(track, offset, active, end, refresh_at, outgoing, fade, end - now)
                delay = min(delay, max(0, end - self.now()) / 1000)
            self.changed.wait(delay)

    def status(self):
        with self.lock:
            active = self.accepted if self.air and self.args.on_air.is_file() else None
            now = self.now()
            track, following, offset, _ = active.view(now) if active else (None, None, 0, 0)
            daily = active.program(now) if isinstance(active, DailyRotation) else None
            slot = daily[1] if daily else None
            return {
                "on_air": track is not None, "listeners": len(self.listeners), "bytes_sent": self.bytes_sent,
                "next_program": daily[3].name if daily else None,
                "program_ends_at": datetime.fromtimestamp(daily[2] / 1000, active.zone).isoformat() if daily else None,
                "revision": active.revision if active else None, "now_playing": track.title if track else None,
                "crossfade_ms": slot.fade_ms if slot else active.crossfade_ms if active else self.args.crossfade_ms,
                "program": slot.name if slot else self.name if self.name == "video-game" else None,
                "station": self.name,
                "shared_listeners": self.pool.count_locked(), "shared_limit": self.pool.limit,
                "track_id": track.id if track else None,
                "up_next": following.title if following else None, "position_ms": offset,
            }


@dataclass(frozen=True)
class DefaultTone:
    id: str
    title: str
    file: Path
    announcement: Optional[str] = None


def default_tone_scores(catalog):
    """Load a dedicated, bundled playlist without consulting the Sleep program."""
    bundle = catalog.parent.joinpath("scores").resolve(strict=True)
    data = read_json(catalog)
    if data.get("schema") != "relay.default-server-tones.v1":
        raise ValueError("invalid Default Server Tones playlist")
    entries = data["tracks"]
    if not isinstance(entries, list) or not 1 <= len(entries) <= 128:
        raise ValueError("invalid Default Server Tones playlist size")
    tracks = []
    ids = set()
    for spec in entries:
        source = spec["source"]
        if Path(source).name != source or Path(source).suffix != ".sw":
            raise ValueError("invalid bundled tone score name")
        path = bundle.joinpath(source).resolve(strict=True)
        if path.parent != bundle or not path.is_file():
            raise ValueError("tone score must be a bundled file")
        track_id, title, announcement = spec["id"], spec["title"], spec.get("announcement")
        if (not ID.fullmatch(track_id) or track_id in ids or not isinstance(title, str) or not title
                or announcement not in (None, "status", "listeners")):
            raise ValueError("invalid bundled tone entry")
        tracks.append(DefaultTone(track_id, title, path, announcement))
        ids.add(track_id)
    if not any(track.announcement is None for track in tracks):
        raise ValueError("the default playlist must contain instrumental tones")
    return tuple(tracks)


class ToneShuffle:
    def __init__(self, tracks, rng=None):
        self.tracks = tracks
        self.remaining = []
        self.previous = None
        self.rng = rng or Random()

    def next(self):
        if not self.remaining:
            self.remaining = list(self.tracks)
            self.rng.shuffle(self.remaining)
        allowed = [entry for entry in self.remaining if not (
            self.previous and self.previous.announcement and entry.announcement
        )]
        if allowed:
            entry = next((item for item in allowed if item != self.previous), allowed[0])
            self.remaining.remove(entry)
        else:
            # A narrated-only tail needs one instrumental before the next draw.
            entry = self.rng.choice([item for item in self.tracks if not item.announcement])
        self.previous = entry
        return entry


def station_announcement(station_name, kind, listener_count):
    message = f"You’re listening to {station_name} on the Relay fleet. The live feed is offline, so you’re hearing default tones."
    if kind == "listeners" and type(listener_count) is int and listener_count >= 0:
        if listener_count == 1:
            message += " One listener is tuned in."
        else:
            message += f" {listener_count} listeners are tuned in."
    return message


def speech_wav(command, phrase):
    if not command:
        return None
    try:
        audio = subprocess.run([command, "--stdout", "--stdin"], input=phrase.encode(),
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                               check=True, timeout=3).stdout
        if len(audio) > 2 * 1024 * 1024:
            return None
        with wave.open(BytesIO(audio), "rb") as stream:
            if not stream.getnframes() or not 8000 <= stream.getframerate() <= 48000:
                return None
        return audio
    except (OSError, subprocess.SubprocessError, wave.Error, EOFError):
        LOG.warning("Local radio speech unavailable; playing tones alone")
        return None


def pipe_speech(fd, voice):
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(voice)
    except BrokenPipeError:
        pass


class DefaultToneStation(Station):
    """Play the bundled fallback playlist without a media directory or rendered files."""

    def __init__(self, args, pool, name, tracks):
        super().__init__(args, pool, name)
        self.shuffle = ToneShuffle(tracks)
        self.current = None
        self.publisher = None
        self.live = False

    def can_stream(self, now):
        return self.args.on_air.is_file()

    def run(self):
        while True:
            self.changed.clear()
            with self.lock:
                if self.listeners and not self.live and self.can_stream(self.now()):
                    track = self.current = self.shuffle.next()
                else:
                    track = self.current = None
            if track is not None:
                self.play_score(track)
            self.changed.wait(0.1)

    def play_score(self, track):
        voice = None
        if track.announcement:
            label = {"georgia": "Georgia", "video-game": "Video Game Music"}[self.name]
            with self.lock:
                listener_count = len(self.listeners)
            voice = speech_wav(self.args.speech_command,
                               station_announcement(label, track.announcement, listener_count))
        with self.lock:
            if self.live or not self.listeners:
                return
        read_fd, write_fd = os.pipe()
        voice_read = voice_write = None
        renderer = encoder = voice_writer = None
        try:
            renderer = subprocess.Popen(
                [self.args.songwalker, str(track.file), f"/dev/fd/{write_fd}"],
                pass_fds=(write_fd,), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            os.close(write_fd)
            write_fd = None
            inputs = ["-f", "wav", "-i", "pipe:0"]
            mix = []
            if voice:
                voice_read, voice_write = os.pipe()
                inputs += ["-f", "wav", "-i", f"pipe:{voice_read}"]
                mix = ["-filter_complex",
                       "[1:a]aresample=44100,aformat=channel_layouts=stereo,volume=0.36,"
                       "adelay=1500:all=1,apad,asplit[voice][key];"
                       "[0:a][key]sidechaincompress=threshold=0.02:ratio=5:attack=60:release=450[bed];"
                       "[bed][voice]amix=inputs=2:duration=first:normalize=0,"
                       "alimiter=limit=0.9:level=false[out]", "-map", "[out]"]
            encoder = subprocess.Popen(
                [self.args.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-re",
                 *inputs, *mix, "-ar", "44100", "-ac", "2", "-c:a", "libmp3lame", "-b:a", "128k",
                 "-write_xing", "0", "-id3v2_version", "0", "-flush_packets", "1", "-f", "mp3", "pipe:1"],
                stdin=read_fd, pass_fds=(voice_read,) if voice else (),
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
            if voice:
                os.close(voice_read)
                voice_read = None
                voice_writer = Thread(target=pipe_speech, args=(voice_write, voice), daemon=True)
                voice_writer.start()
                voice_write = None
            with DefaultSelector() as selector:
                selector.register(encoder.stdout, EVENT_READ)
                while self.can_stream(self.now()):
                    with self.lock:
                        if not self.listeners or self.live:
                            return
                    if not selector.select(0.25):
                        continue
                    chunk = os.read(encoder.stdout.fileno(), 4096)
                    if not chunk:
                        if renderer.wait(timeout=3) or encoder.wait(timeout=3):
                            LOG.error("Bundled default tone could not be played: %s", track.id)
                        return
                    with self.lock:
                        if self.live:
                            return
                        self.fanout(chunk)
        except (OSError, subprocess.TimeoutExpired):
            LOG.exception("Could not play the bundled default tone")
        finally:
            for fd in (read_fd, write_fd, voice_read, voice_write):
                if fd is not None:
                    os.close(fd)
            for process in (encoder, renderer):
                if process is not None:
                    if process.poll() is None:
                        process.kill()
                    process.wait()
                    if process.stdout:
                        process.stdout.close()
            if voice_writer:
                voice_writer.join(timeout=1)

    def reserve(self, publisher):
        with self.lock:
            if self.publisher is not None or publisher in self.pool.publishers:
                return False
            self.publisher = publisher
            self.pool.publishers.add(publisher)
            return True

    def release(self):
        with self.lock:
            self.pool.publishers.discard(self.publisher)
            self.publisher = None
            self.live = False
            self.changed.set()

    def broadcast_live(self, chunks, still_authorized, interrupt):
        process = subprocess.Popen(
            [self.args.ffmpeg, "-hide_banner", "-loglevel", "error",
             "-re", "-f", "mp3", "-probesize", "4096", "-analyzeduration", "0", "-i", "pipe:0",
             "-ar", "44100", "-ac", "2", "-c:a", "libmp3lame", "-b:a", "128k",
             "-write_xing", "0", "-id3v2_version", "0", "-flush_packets", "1", "-f", "mp3", "pipe:1"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        done = Event()

        def feed_decoder():
            try:
                with process.stdin:
                    for chunk in chunks:
                        process.stdin.write(chunk)
                        process.stdin.flush()
            except (OSError, ValueError):
                pass
            finally:
                done.set()

        writer = Thread(target=feed_decoder, daemon=True)
        writer.start()
        last_audio = time.monotonic()
        next_grant_check = last_audio + 1
        try:
            with DefaultSelector() as selector:
                selector.register(process.stdout, EVENT_READ)
                while self.can_stream(self.now()):
                    now = time.monotonic()
                    if now >= next_grant_check:
                        if not still_authorized():
                            break
                        next_grant_check = now + 1
                    if now - last_audio > 5:
                        break
                    if not selector.select(0.2):
                        if done.is_set() and process.poll() is not None:
                            break
                        continue
                    chunk = os.read(process.stdout.fileno(), 4096)
                    if not chunk:
                        break
                    last_audio = time.monotonic()
                    with self.lock:
                        self.live = True
                        self.fanout(chunk)
        finally:
            if not done.is_set():
                interrupt()
            if process.poll() is None:
                process.kill()
            process.wait()
            process.stdout.close()
            writer.join(timeout=1)

    def status(self):
        with self.lock:
            active = self.can_stream(self.now())
            track = self.current
            return {
                "on_air": active, "source": ("live" if self.live else "fallback") if active else "off-air",
                "station": self.name, "listeners": len(self.listeners), "bytes_sent": self.bytes_sent,
                "shared_listeners": self.pool.count_locked(), "shared_limit": self.pool.limit,
                "program": ("Live" if self.live else "Default Server Tones") if active else None,
                "now_playing": track.title if track and active and not self.live else None,
                "track_id": track.id if track and active and not self.live else None,
            }


def publisher_for(path, station, authorization):
    """Read private staging grants. Values are SHA-256 hashes of random tokens."""
    if not path or not authorization or not authorization.startswith("Basic "):
        return None
    try:
        name, token = b64decode(authorization[6:], validate=True).split(b":", 1)
        if name != b"source" or not 32 <= len(token) <= 256:
            return None
        presented = sha256(token).hexdigest()
        for publisher, stations in read_json(path).items():
            expected = stations.get(station)
            if isinstance(expected, str) and compare_digest(presented, expected):
                return publisher
    except (Base64Error, UnicodeError, OSError, TypeError, ValueError, AttributeError):
        pass
    return None


def verified_radio_publisher(port, key, station, authorization):
    """Validate the station bearer with the colocated Clevertree issuer."""
    if not key or station != "georgia" or not authorization or not authorization.startswith("Basic "):
        return None
    try:
        name, token = b64decode(authorization[6:], validate=True).split(b":", 1)
        if name != b"source" or not token.startswith(b"ctmcp_") or not 32 <= len(token) <= 256:
            return None
        body = json.dumps({"token": token.decode("ascii"), "repo": station})
    except (Base64Error, UnicodeError, ValueError):
        return None
    conn = HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("POST", "/mcp/internal/radio-grant", body=body,
                     headers={"Content-Type": "application/json", "X-Relay-Grant-Key": key})
        response = conn.getresponse()
        if response.status != 200:
            return None
        grant = json.loads(response.read(4096))
        if not isinstance(grant, dict) or not (
            grant.get("active") is True and grant.get("scope") == "radio.station.publish"
            and grant.get("repo") == station and grant.get("branch") == "main"
            and grant.get("tool") == "publish_radio_source"
        ):
            return None
        who = grant.get("account")
        return who if isinstance(who, str) and ID.fullmatch(who) else None
    except (OSError, HTTPException, ValueError):
        return None
    finally:
        conn.close()


def http_audio_chunks(stream, chunked):
    if not chunked:
        while chunk := stream.read1(8192):
            yield chunk
        return
    while True:
        line = stream.readline(128)
        if not re.fullmatch(rb"[0-9a-fA-F]{1,8}\r\n", line):
            raise ValueError("invalid streaming chunk size")
        size = int(line, 16)
        if size == 0:
            return
        if size > 64 * 1024:
            raise ValueError("streaming chunk exceeds 64 KiB")
        chunk = stream.read(size)
        if len(chunk) != size or stream.read(2) != b"\r\n":
            raise ValueError("incomplete audio chunk")
        yield chunk


def handler_for(georgia, game=None):
    class RadioHandler(BaseHTTPRequestHandler):
        def setup(self):
            self.request.settimeout(3)
            super().setup()

        def log_message(self, *_):
            pass

        def route(self):
            if self.path.startswith("/game/") and game:
                return game, self.path.removeprefix("/game")
            return georgia, self.path

        def do_PUT(self):
            station, path = self.route()
            grants = getattr(station.args, "staging_publishers", None)
            issuer_port = getattr(station.args, "radio_issuer_port", None)
            if path != "/source.mp3" or not isinstance(station, DefaultToneStation) or not (grants or issuer_port):
                self.send_error(404)
                return
            authorization = self.headers.get("Authorization")

            def authenticate():
                if issuer_port:
                    return verified_radio_publisher(issuer_port, os.environ.get("RELAY_RADIO_GRANT_KEY"),
                                                    station.name, authorization)
                return publisher_for(grants, station.name, authorization)

            publisher = authenticate()
            if publisher is None:
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Basic realm="Relay radio"')
                self.end_headers()
                return
            encoding = self.headers.get("Transfer-Encoding", "").lower()
            if self.headers.get_content_type() != "audio/mpeg" or encoding not in ("", "chunked") or self.headers.get("Content-Length"):
                self.send_error(415, "Expected a streaming MP3 body")
                return
            if not station.can_stream(station.now()):
                self.send_error(503, "Station unavailable")
                return
            if not station.reserve(publisher):
                self.send_error(409, "Station or publisher busy")
                return
            try:
                if self.headers.get("Expect", "").lower() == "100-continue":
                    self.wfile.write(b"HTTP/1.1 100 Continue\r\n\r\n")
                station.broadcast_live(
                    http_audio_chunks(self.rfile, encoding == "chunked"),
                    lambda: authenticate() == publisher,
                    lambda: self.connection.shutdown(SHUT_RD),
                )
                self.send_response(200)
                self.end_headers()
            except OSError:
                pass
            finally:
                station.release()

        def do_HEAD(self):
            station, path = self.route()
            if path != "/listen.mp3":
                self.send_error(404)
                return
            if not station.status()["on_air"]:
                self.send_error(503, "Station unavailable")
                return
            self.send_response(200)
            self.send_header("Content-Type", "audio/mpeg")
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def do_GET(self):
            station, path = self.route()
            if path == "/status.json":
                body = json.dumps(station.status()).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if path != "/listen.mp3":
                self.send_error(404)
                return
            listener = station.subscribe()
            if listener is None:
                self.send_error(503, "Station unavailable or at capacity")
                return
            try:
                self.send_response(200)
                self.send_header("Content-Type", "audio/mpeg")
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Cache-Control", "no-store")
                self.send_header("X-Accel-Buffering", "no")
                self.end_headers()
                while station.connected(listener):
                    try:
                        chunk = listener.get(timeout=0.5)
                    except Empty:
                        continue
                    if not station.connected(listener):
                        break
                    self.wfile.write(chunk)
                    with station.lock:
                        station.bytes_sent += len(chunk)
            except OSError:
                pass
            finally:
                with station.lock:
                    station.listeners.discard(listener)

    return RadioHandler


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("snapshot", "clearance", "media", "state", "on-air"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--bind", default="127.0.0.1", help="loopback or a private LAN address")
    parser.add_argument("--port", type=int, default=19082)
    parser.add_argument("--max-listeners", type=int, default=10, choices=range(1, 101))
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--schedule", type=Path, help="daily program manifest with an IANA station timezone")
    parser.add_argument("--game-catalog", type=Path, help="reviewed game tracks for both stations")
    parser.add_argument("--crossfade-ms", type=int, default=3000)
    parser.add_argument("--encode", action="store_true",
                        help="encode every song to 128 kbps 44.1 kHz stereo, for libraries with mixed formats")
    parser.add_argument("--default-tones", type=Path,
                        help="private staging mode using the bundled Default Server Tones playlist")
    parser.add_argument("--speech-command", default="espeak-ng",
                        help="local speech command with --stdout --stdin support")
    approval = parser.add_mutually_exclusive_group()
    approval.add_argument("--staging-publishers", type=Path, help="private local staging grant digests")
    approval.add_argument("--radio-issuer-port", type=int, help="port of the colocated Clevertree radio grant issuer")
    parser.add_argument("--songwalker", default="songwalker_cli", help="SongWalker renderer command")
    args = parser.parse_args()
    if not 0 <= args.crossfade_ms <= 12000:
        parser.error("--crossfade-ms must be between 0 and 12000")
    try:
        address = ip_address(args.bind)
    except ValueError:
        parser.error("--bind must be an IP address")
    if not address.is_private or address.is_unspecified:
        parser.error("--bind must be a loopback or private LAN address")
    if args.staging_publishers is not None and (args.default_tones is None or not address.is_loopback):
        parser.error("staging publisher intake requires the bundled Default Server Tones playlist and a loopback bind")
    if args.radio_issuer_port is not None and (
        not 1 <= args.radio_issuer_port <= 65535 or not address.is_loopback
        or args.default_tones is None or not os.environ.get("RELAY_RADIO_GRANT_KEY")
    ):
        parser.error("radio grant intake requires a loopback worker and a private issuer key")
    logging.basicConfig(level=logging.INFO)
    pool = ListenerPool(args.max_listeners)
    try:
        scores = default_tone_scores(args.default_tones) if args.default_tones is not None else None
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.error(f"invalid Default Server Tones playlist: {error}")
    station = DefaultToneStation(args, pool, "georgia", scores) if scores else Station(args, pool)
    game = None
    if args.game_catalog is not None or scores:
        game_args = copy(args)
        game_args.game_only = True
        game_args.schedule = None
        game_args.state = args.state.with_name("game-state.json")
        game_args.on_air = args.on_air.with_name("game-on-air")
        if args.state == game_args.state or args.on_air == game_args.on_air:
            parser.error("state and air paths for the two stations must be distinct")
        game = DefaultToneStation(game_args, pool, "video-game", scores) if scores else Station(game_args, pool, "video-game")
    with ThreadingHTTPServer((args.bind, args.port), handler_for(station, game)) as server:
        for worker in pool.stations:
            Thread(target=worker.run, daemon=True).start()
        server.serve_forever()


if __name__ == "__main__":
    main()
