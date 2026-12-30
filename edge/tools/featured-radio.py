#!/usr/bin/env python3
"""Relay Edge public audio station. Media is pre-encoded and provisioned locally."""

import argparse
from bisect import bisect_right
from dataclasses import dataclass, field
from hashlib import sha256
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
import subprocess
from threading import Event, Lock, Thread
import time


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

    def _order(self, cycle):
        with self._lock:
            if cycle not in self._cycles:
                order = list(self.tracks)
                Random(f"{self.revision}:{cycle}").shuffle(order)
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


class Station:
    def __init__(self, args):
        self.args = args
        self.lock = Lock()
        self.changed = Event()
        self.listeners = set()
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
        snapshot = self.args.snapshot.resolve(strict=True)
        paths = [self.args.clearance, self.args.media, snapshot / "featured.json"]
        paths += sorted((snapshot / "playlists").glob("*.m3u"))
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
        try:
            self.sources = featured_sources(self.args.snapshot)
        except (OSError, ValueError):
            LOG.warning("Featured snapshot unavailable; using previous source list")
            key = None
        unique = {clearance[source].id: clearance[source] for source in self.sources if source in clearance}
        tracks = tuple(unique[name] for name in sorted(unique))
        crossfade_ms = min(self.args.crossfade_ms, min(track.duration_ms // 2 for track in tracks)) if len(tracks) > 1 else 0
        digest = sha256(str(crossfade_ms).encode())
        for track in tracks:
            digest.update(json.dumps((track.id, track.title, str(track.file), track.duration_ms)).encode())
        self.loaded = (key, (set(clearance.values()), tracks, crossfade_ms, digest.hexdigest()))
        return self.loaded[1]

    def refresh(self, anchor, revision):
        """Apply a validated revision at a track boundary; clearance removal is immediate."""
        cleared_tracks, tracks, crossfade_ms, identity = self.load()
        now = self.now()
        with self.lock:
            old = self.accepted
            if not tracks:
                self.accepted = None
                self.candidate = None
            elif old is None or not cleared_tracks.issuperset(old.tracks):
                self.accepted = Rotation(identity, anchor if revision == identity else now, tracks, crossfade_ms)
                self.candidate = None
            elif identity == old.revision:
                self.candidate = None
            else:
                if self.candidate is None or self.candidate[0] != identity:
                    self.candidate = (identity, old.view(now)[3])
                if now >= self.candidate[1]:
                    self.accepted = Rotation(identity, self.candidate[1], tracks, crossfade_ms)
                    self.candidate = None
            self.air = self.args.on_air.is_file() and self.accepted is not None
            if not self.air:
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

    def subscribe(self):
        with self.lock:
            if not self.air or not self.args.on_air.is_file() or len(self.listeners) >= self.args.max_listeners:
                return None
            listener = Queue(maxsize=16)
            self.listeners.add(listener)
            self.changed.set()
            return listener

    def connected(self, listener):
        with self.lock:
            return self.air and self.args.on_air.is_file() and listener in self.listeners

    def pump(self, track, offset, rotation, end, refresh_at, outgoing):
        duration_ms = track.duration_ms - rotation.crossfade_ms - offset
        command = ffmpeg_command(
            self.args.ffmpeg, track, offset, duration_ms, outgoing, rotation.crossfade_ms, self.args.encode,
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
                        for listener in tuple(self.listeners):
                            try:
                                listener.put_nowait(chunk)
                            except Full:
                                self.listeners.discard(listener)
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
            with self.lock:
                active = self.accepted if self.air and self.listeners else None
            delay = 0.25
            if active is not None:
                now = self.now()
                track, _, offset, end = active.view(now)
                self.pump(track, offset, active, end, refresh_at, active.outgoing(now, offset))
                delay = min(delay, max(0, end - self.now()) / 1000)
            self.changed.wait(delay)

    def status(self):
        with self.lock:
            active = self.accepted if self.air and self.args.on_air.is_file() else None
            track, following, offset, _ = active.view(self.now()) if active else (None, None, 0, 0)
            return {
                "on_air": active is not None, "listeners": len(self.listeners), "bytes_sent": self.bytes_sent,
                "revision": active.revision if active else None, "now_playing": track.title if track else None,
                "crossfade_ms": active.crossfade_ms if active else self.args.crossfade_ms,
                "up_next": following.title if following else None, "position_ms": offset,
            }


def handler_for(station):
    class RadioHandler(BaseHTTPRequestHandler):
        def setup(self):
            self.request.settimeout(3)
            super().setup()

        def log_message(self, *_):
            pass

        def do_HEAD(self):
            if self.path != "/listen.mp3":
                self.send_error(404)
                return
            if not station.status()["on_air"]:
                self.send_error(503, "Station unavailable")
                return
            self.send_response(200)
            self.send_header("Content-Type", "audio/mpeg")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def do_GET(self):
            if self.path == "/status.json":
                body = json.dumps(station.status()).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if self.path != "/listen.mp3":
                self.send_error(404)
                return
            listener = station.subscribe()
            if listener is None:
                self.send_error(503, "Station unavailable or at capacity")
                return
            try:
                self.send_response(200)
                self.send_header("Content-Type", "audio/mpeg")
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
    parser.add_argument("--crossfade-ms", type=int, default=3000)
    parser.add_argument("--encode", action="store_true",
                        help="encode every song to 128 kbps 44.1 kHz stereo, for libraries with mixed formats")
    args = parser.parse_args()
    if not 0 <= args.crossfade_ms <= 12000:
        parser.error("--crossfade-ms must be between 0 and 12000")
    try:
        address = ip_address(args.bind)
    except ValueError:
        parser.error("--bind must be an IP address")
    if not address.is_private or address.is_unspecified:
        parser.error("--bind must be a loopback or private LAN address")
    logging.basicConfig(level=logging.INFO)
    station = Station(args)
    with ThreadingHTTPServer((args.bind, args.port), handler_for(station)) as server:
        Thread(target=station.run, daemon=True).start()
        server.serve_forever()


if __name__ == "__main__":
    main()
