"""Synthetic, offline tests for the Relay Edge featured station."""

import importlib.util
from base64 import b64encode
from hashlib import sha256
from io import BytesIO
import json
from array import array
from datetime import datetime
from zoneinfo import ZoneInfo
from math import cos, pi, sin
from random import Random
from pathlib import Path
import shutil
from subprocess import run, check_output
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep
from types import SimpleNamespace
from unittest import TestCase, main, mock, skipUnless
from urllib.error import HTTPError
from urllib.request import urlopen

spec = importlib.util.spec_from_file_location("featured_radio", Path(__file__).with_name("featured-radio.py"))
radio = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = radio
spec.loader.exec_module(radio)


exporter_spec = importlib.util.spec_from_file_location("export_radio", Path(__file__).with_name("export-featured-radio.py"))
exporter = importlib.util.module_from_spec(exporter_spec)
exporter_spec.loader.exec_module(exporter)


class ExportTest(TestCase):
    def test_export_uses_only_featured_catalog_metadata(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            featured = [
                {"id": "curated", "m3u": exporter.CDN + "/playlists/curated.m3u"},
                {"id": "facet", "facet": "Special picks"},
                {"id": "external", "m3u": "https://other.example/streams.m3u"},
            ]
            files = {
                "HEAD:catalog/featured.json": json.dumps({"featured": featured}),
                "HEAD:hooks/client/playlists/curated.m3u": "#EXTM3U\n../track.mp3",
            }
            (root / "facet.m3u").write_text("#EXTM3U\nhttps://music.example/track.mp3")
            with mock.patch.object(exporter, "git", side_effect=lambda _repo, _action, name: files[name]):
                manifest, playlists, skipped = exporter.extract(root, "HEAD", root)
            self.assertEqual(skipped, ["external"])
            self.assertEqual(set(playlists), {"curated", "facet"})
            self.assertIn(exporter.CDN + "/track.mp3", playlists["curated"])
            snapshot = root / "active"
            exporter.publish(snapshot, manifest, playlists)
            self.assertEqual(radio.featured_sources(snapshot), [
                exporter.CDN + "/track.mp3", "https://music.example/track.mp3",
            ])
            old = snapshot.resolve()
            next_manifest = {**manifest, "git_revision": "NEW"}
            exporter.publish(snapshot, next_manifest, playlists)
            self.assertNotEqual(snapshot.resolve(), old)
            self.assertTrue(old.is_dir())


class PublisherStagingTest(TestCase):
    def test_separate_station_grants_and_revocation(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "grants.json"
            token = "fixture-credential-used-only-in-this-test"
            header = "Basic " + b64encode(f"source:{token}".encode()).decode()
            path.write_text(json.dumps({
                "nobiserv": {"georgia": sha256(token.encode()).hexdigest()},
            }))
            self.assertEqual(radio.publisher_for(path, "georgia", header), "nobiserv")
            self.assertIsNone(radio.publisher_for(path, "video-game", header))
            self.assertIsNone(radio.publisher_for(path, "georgia", "Basic invalid"))
            path.write_text("{}")
            self.assertIsNone(radio.publisher_for(path, "georgia", header))

    def test_authenticated_ingest_accepts_only_a_current_issuer_grant(self):
        token = "ctmcp_" + "fixture" * 8
        header = "Basic " + b64encode(f"source:{token}".encode()).decode()
        active = {
            "active": True, "scope": "radio.station.publish", "repo": "georgia",
            "branch": "main", "tool": "publish_radio_source", "account": "clevertree",
        }
        with mock.patch.object(radio, "HTTPConnection") as connection:
            response = connection.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = json.dumps(active).encode()
            self.assertEqual(radio.verified_radio_publisher(8790, "fixture", "georgia", header), "clevertree")
            connection.assert_called_once_with("127.0.0.1", 8790, timeout=2)
            self.assertEqual(connection.return_value.request.call_args.args[:2],
                             ("POST", "/mcp/internal/radio-grant"))
            self.assertIsNone(radio.verified_radio_publisher(8790, "fixture", "video-game", header))
            for changes in ({"active": False}, {"branch": "staging"}, {"scope": "other"},
                            {"repo": "video-game"}, {"tool": "other"}):
                with self.subTest(changes=changes):
                    response.read.return_value = json.dumps({**active, **changes}).encode()
                    self.assertIsNone(radio.verified_radio_publisher(8790, "fixture", "georgia", header))
            response.status = 500
            self.assertIsNone(radio.verified_radio_publisher(8790, "fixture", "georgia", header))

    def test_chunked_audio_is_bounded_and_requires_complete_frames(self):
        body = BytesIO(b"4\r\nABCD\r\n2\r\nEF\r\n0\r\n\r\n")
        self.assertEqual(list(radio.http_audio_chunks(body, True)), [b"ABCD", b"EF"])
        for payload in (b"10001\r\n", b"4\r\nAB", b"junk\r\n"):
            with self.subTest(payload=payload), self.assertRaises(ValueError):
                list(radio.http_audio_chunks(BytesIO(payload), True))

    def test_one_publisher_per_station_and_one_station_per_publisher(self):
        pool = radio.ListenerPool(10)
        georgia = radio.DefaultToneStation(SimpleNamespace(), pool, "georgia", ())
        game = radio.DefaultToneStation(SimpleNamespace(), pool, "video-game", ())
        self.assertTrue(georgia.reserve("nobiserv"))
        self.assertFalse(georgia.reserve("other"))
        self.assertFalse(game.reserve("nobiserv"))
        georgia.release()
        self.assertTrue(game.reserve("nobiserv"))
        self.assertTrue(georgia.reserve("other"))

    def test_bundled_tones_playlist_resolves_local_scores(self):
        catalog = Path(__file__).parents[1] / "radio-pilot/songwalker/default-server-tones.json"
        tracks = radio.default_tone_scores(catalog)
        self.assertTrue(tracks)
        self.assertTrue(all(track.file.parent == catalog.parent.joinpath("scores").resolve() for track in tracks))


    def test_shuffle_spreads_narrated_scores_across_and_between_passes(self):
        catalog = Path(__file__).parents[1] / "radio-pilot/songwalker/default-server-tones.json"
        tracks = radio.default_tone_scores(catalog)
        def draw(seed):
            playlist = radio.ToneShuffle(tracks, Random(seed))
            return [playlist.next() for _ in range(200)]
        played = draw(41)
        self.assertEqual(set(played), set(tracks))
        self.assertNotEqual(played, draw(73))
        self.assertFalse(any(a.announcement and b.announcement for a, b in zip(played, played[1:])))

    def test_announcement_uses_only_station_and_optional_current_count(self):
        message = radio.station_announcement("Georgia", "status", 8)
        self.assertIn("Georgia", message)
        self.assertIn("live feed is offline", message)
        self.assertNotIn("8", message)
        self.assertEqual(radio.station_announcement("Georgia", "listeners", None), message)
        self.assertEqual(radio.station_announcement("Georgia", "listeners", -1), message)
        self.assertIn("One listener is tuned in", radio.station_announcement("Georgia", "listeners", 1))
        self.assertIn("4 listeners are tuned in", radio.station_announcement("Georgia", "listeners", 4))

    def test_unavailable_local_voice_falls_back_to_instrumental(self):
        self.assertIsNone(radio.speech_wav("/nonexistent/local-speaker", "Test."))
        with mock.patch.object(radio.subprocess, "run", return_value=SimpleNamespace(stdout=b"invalid WAV")):
            self.assertIsNone(radio.speech_wav("fixture", "Test."))


class RadioTest(TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.args = SimpleNamespace(
            snapshot=root / "catalog", clearance=root / "clearance.json", media=root / "media",
            state=root / "state.json", on_air=root / "on-air", max_listeners=2, ffmpeg="ffmpeg", crossfade_ms=0,
            encode=False,
        )
        self.args.media.mkdir()
        (self.args.snapshot / "playlists").mkdir(parents=True)
        self.args.on_air.touch()
        self.clearance = {"schema": "relay.radio-clearance.v1", "tracks": {}}
        for name in ("one", "two", "private"):
            (self.args.media / (name + ".mp3")).touch()
            self.clearance["tracks"][name] = {
                "id": name, "title": name, "file": name + ".mp3", "duration_ms": 8000,
            }
        self.write()
        self.featured(["primary", "second"])
        self.playlist("primary", "one\nunknown")
        self.playlist("second", "two\none")
        self.playlist("unfeatured", "private")

    def write(self):
        self.args.clearance.write_text(json.dumps(self.clearance))

    def featured(self, ids):
        (self.args.snapshot / "featured.json").write_text(json.dumps({"featured": [{"id": name} for name in ids]}))

    def playlist(self, name, entries):
        (self.args.snapshot / "playlists" / (name + ".m3u")).write_text("#EXTM3U\n" + entries)

    def test_stale_nintendo_render_is_held_back_without_capping_other_audio(self):
        stale = "https://example.test/stale%2eNSF?format=raw#track=1"
        ready = "https://example.test/ready.nsfe#track=2"
        tracks = self.clearance["tracks"]
        tracks[stale] = {**tracks.pop("one"), "duration_ms": 600_000}
        tracks[ready] = {**tracks["two"], "id": "ready", "duration_ms": 25_000}
        tracks["two"]["duration_ms"] = 1_800_000
        self.write()
        self.playlist("primary", "\n".join([stale, ready]))
        station = radio.Station(self.args)
        station.refresh(0, "")
        rotation = station.accepted
        self.assertEqual({t.id: t.duration_ms for t in rotation.tracks}, {"ready": 25_000, "two": 1_800_000})
        first, second = rotation.view(rotation.anchor_ms)[0], rotation.view(
            rotation.anchor_ms + rotation.view(rotation.anchor_ms)[0].duration_ms
        )[0]
        self.assertNotEqual(first.id, second.id)

    def test_featured_intersection_and_restart(self):
        station = radio.Station(self.args)
        station.refresh(0, "")
        self.assertEqual([t.id for t in station.accepted.tracks], ["one", "two"])
        self.assertEqual(station.status()["bytes_sent"], 0)
        current = station.accepted
        played = [current.view(current.anchor_ms + i * 8000)[0].id for i in range(4)]
        self.assertEqual(set(played[:2]), {"one", "two"})
        self.assertEqual(set(played[2:]), {"one", "two"})
        self.args.snapshot.rename(self.args.snapshot.with_name("offline"))
        restarted = radio.Station(self.args)
        restarted.refresh(*restarted.restore())
        self.assertEqual(restarted.accepted, current)

    def test_change_waits_for_boundary_and_withdrawal_stops_immediately(self):
        station = radio.Station(self.args)
        station.now = lambda: 100
        station.refresh(0, "")
        version = station.accepted.revision
        self.featured(["primary"])
        station.now = lambda: 200
        station.refresh(0, "")
        self.assertEqual(station.accepted.revision, version)
        station.now = lambda: 8100
        station.refresh(0, "")
        self.assertEqual([t.id for t in station.accepted.tracks], ["one"])
        self.clearance["tracks"].pop("one")
        self.write()
        station.refresh(0, "")
        self.assertFalse(station.status()["on_air"])
        self.assertIsNone(station.subscribe())

    def test_unchanged_inputs_are_validated_once(self):
        station = radio.Station(self.args)
        with mock.patch.object(radio, "approved_tracks", wraps=radio.approved_tracks) as approved:
            station.refresh(0, "")
            station.refresh(0, "")
            self.assertEqual(approved.call_count, 1)
            self.clearance["tracks"].pop("one")
            self.write()
            station.refresh(0, "")
            self.assertEqual(approved.call_count, 2)
        self.assertEqual([t.id for t in station.accepted.tracks], ["two"])

    def test_large_rotation_plays_every_song_once_in_a_new_order_each_cycle(self):
        tracks = tuple(radio.Track(str(i), str(i), Path("x.mp3"), 1000) for i in range(12_000))
        rotation = radio.Rotation("revision", 0, tracks)
        cycles = [[rotation.view((cycle * 12_000 + i) * 1000)[0].id for i in range(12_000)] for cycle in (0, 1)]
        self.assertEqual(len(set(cycles[0])), 12_000)
        self.assertEqual(set(cycles[0]), set(cycles[1]))
        self.assertNotEqual(cycles[0], cycles[1])

    def test_daily_programs_follow_eastern_time_and_clearance(self):
        self.clearance["tracks"]["two"]["duration_ms"] = 8500
        self.write()
        self.args.schedule = self.args.snapshot / "schedule.json"
        self.args.schedule.write_text(json.dumps({
            "schema": "relay.radio-daily.v1", "timezone": "America/New_York",
            "slots": [{"start": start, "program": name} for start, name in (
                ("08:00", "ambient"), ("10:00", "featured"), ("21:00", "ambient"), ("23:00", "sleep")
            )],
            "programs": {
                "sleep": {"sources": ["private"], "crossfade_ms": 2000},
                "ambient": {"sources": ["two"]},
                "featured": {"sources": "featured"},
            },
        }))
        eastern = ZoneInfo("America/New_York")

        def instant(day, hour, minute, second=0, month=1):
            return round(datetime(2026, month, day, hour, minute, second, tzinfo=eastern).timestamp()*1000)

        station = radio.Station(self.args)
        station.now = lambda: instant(2, 23, 0) - 100
        station.refresh(0, "")
        daily = station.accepted
        self.assertEqual(station.status()["program"], "ambient")
        self.assertEqual(daily.view(station.now())[1].id, "private")
        station.now = lambda: instant(2, 23, 0, 1)
        self.assertEqual(station.status()["program"], "sleep")
        self.assertEqual(station.status()["track_id"], "private")
        prior, fade = daily.mix(station.now(), 1000)
        self.assertEqual(prior.id, "two")
        self.assertGreater(fade, 1000)
        station.now = lambda: instant(3, 8, 0)
        self.assertEqual(station.status()["program"], "ambient")
        self.assertEqual(daily.program(instant(8, 5, 0, month=3))[2] -
                         daily.program(instant(8, 5, 0, month=3))[0], 8*3600000)
        self.assertEqual(daily.program(instant(1, 5, 0, month=11))[2] -
                         daily.program(instant(1, 5, 0, month=11))[0], 10*3600000)
        self.clearance["tracks"].pop("private")
        self.write()
        station.refresh(0, "")
        self.assertFalse(station.status()["on_air"])
        self.assertIsNone(station.subscribe())

    def test_unfilled_daytime_slots_preserve_overnight_sleep(self):
        self.args.schedule = self.args.snapshot / "schedule.json"
        self.args.schedule.write_text(json.dumps({
            "schema": "relay.radio-daily.v1", "timezone": "America/New_York",
            "slots": [{"start": start, "program": name} for start, name in (
                ("08:00", "ambient"), ("10:00", "featured"), ("21:00", "ambient"), ("23:00", "sleep")
            )],
            "programs": {
                "sleep": {"sources": ["one"], "crossfade_ms": 2000},
                "ambient": {"sources": ["not-cleared"], "allow_empty": True},
                "featured": {"sources": [], "allow_empty": True},
            },
        }))
        eastern = ZoneInfo("America/New_York")

        def instant(day, hour, minute, second=0):
            return round(datetime(2026, 1, day, hour, minute, second, tzinfo=eastern).timestamp()*1000)

        station = radio.Station(self.args)
        station.now = lambda: instant(2, 20, 0)
        station.refresh(0, "")
        self.assertEqual(station.status()["program"], "featured")
        self.assertFalse(station.status()["on_air"])
        self.assertIsNone(station.subscribe())
        station.now = lambda: instant(2, 22, 0)
        self.assertEqual(station.status()["program"], "ambient")
        self.assertEqual(station.status()["next_program"], "sleep")
        self.assertEqual(station.status()["program_ends_at"], "2026-01-02T23:00:00-05:00")
        self.assertFalse(station.status()["on_air"])
        station.now = lambda: instant(2, 23, 0, 1)
        self.assertEqual(station.status()["program"], "sleep")
        self.assertEqual(station.status()["track_id"], "one")
        self.assertEqual(station.accepted.mix(station.now(), 1000), (None, 2000))
        listener = station.subscribe()
        self.assertIsNotNone(listener)
        station.now = lambda: instant(3, 8, 0)
        self.assertFalse(station.connected(listener))
        station.refresh(0, "")
        self.assertFalse(station.status()["on_air"])
        self.assertEqual(station.status()["listeners"], 0)
        self.assertEqual(station.status()["program"], "ambient")

    def test_game_playlist_deduplicates_audio_and_filters_ambient(self):
        self.args.game_catalog = self.args.snapshot / "game.json"
        self.args.game_catalog.write_text(json.dumps({
            "schema": "relay.radio-game.v1", "tracks": [
                {"source": "private", "sha256": "a"*64, "ambient": True},
                {"source": "two", "sha256": "a"*64, "ambient": True},
                {"source": "one", "sha256": "b"*64, "ambient": False},
                {"source": "unapproved", "sha256": "c"*64, "ambient": True},
            ],
        }))
        self.args.schedule = self.args.snapshot / "schedule.json"
        self.args.schedule.write_text(json.dumps({
            "schema": "relay.radio-daily.v1", "timezone": "America/New_York",
            "slots": [{"start": "08:00", "program": "ambient"},
                      {"start": "10:00", "program": "featured"}],
            "programs": {"featured": {"sources": "featured"},
                         "ambient": {"sources": ["two"], "include_ambient_game": True}},
        }))
        station = radio.Station(self.args)
        station.refresh(0, "")
        slots = {slot.name: [track.id for track in slot.tracks] for slot in station.accepted.slots}
        self.assertEqual(slots, {"ambient": ["two", "private"], "featured": ["one", "private", "two"]})
        game_args = SimpleNamespace(**vars(self.args))
        game_args.game_only = True
        game_args.schedule = None
        game = radio.Station(game_args)
        game.refresh(0, "")
        self.assertEqual([track.id for track in game.accepted.tracks], ["private", "one"])

    def test_both_stations_share_limit_and_release_slots(self):
        pool = radio.ListenerPool(10)
        georgia = radio.Station(self.args, pool)
        game = radio.Station(self.args, pool, "video-game")
        for station in pool.stations:
            station.refresh(0, "")
        first, *rest = [georgia.subscribe() for _ in range(5)]
        second = [game.subscribe() for _ in range(5)]
        self.assertTrue(all(rest + second + [first]))
        self.assertEqual(georgia.status()["shared_listeners"], 10)
        self.assertEqual(game.status()["shared_listeners"], 10)
        self.assertIsNone(game.subscribe())
        self.assertIsNone(georgia.subscribe())
        with georgia.lock:
            georgia.listeners.remove(first)
        self.assertIsNotNone(game.subscribe())
        self.assertEqual(game.status()["listeners"], 6)

    def test_shuffle_does_not_repeat_at_cycle_boundaries(self):
        for size in (2, 3, 7):
            tracks = tuple(radio.Track(str(i), str(i), Path("x.mp3"), 1000) for i in range(size))
            rotation = radio.Rotation("revision", 0, tracks)
            for cycle in range(1, 20):
                last = rotation.view(cycle*size*1000-1)[0]
                first = rotation.view(cycle*size*1000)[0]
                self.assertNotEqual(last, first)

    def test_crossfade_clock_and_restart(self):
        self.args.crossfade_ms = 3000
        station = radio.Station(self.args)
        station.refresh(0, "")
        rotation = station.accepted
        self.assertEqual(rotation.duration, 10000)
        first, second, _, change = rotation.view(rotation.anchor_ms)
        self.assertEqual(change, rotation.anchor_ms + 5000)
        self.assertIsNone(rotation.outgoing(rotation.anchor_ms, 0))
        self.assertEqual(rotation.view(change + 200)[0], second)
        self.assertEqual(rotation.outgoing(change + 200, 200), first)
        self.assertIsNone(rotation.outgoing(change + 3000, 3000))
        restarted = radio.Station(self.args)
        restarted.refresh(*restarted.restore())
        self.assertEqual(restarted.accepted, rotation)

    @skipUnless(shutil.which("ffmpeg"), "FFmpeg is required for the crossfade test")
    def test_crossfade_contains_both_sources_and_supports_late_join(self):
        for name, frequency in (("one", 500), ("two", 1000)):
            run(["ffmpeg", "-y", "-loglevel", "error", "-f", "lavfi", "-i",
                 f"sine=frequency={frequency}:sample_rate=44100", "-t", "4",
                 "-b:a", "128k", str(self.args.media / (name + ".mp3"))], check=True)
        one = radio.Track("one", "one", self.args.media / "one.mp3", 4000)
        two = radio.Track("two", "two", self.args.media / "two.mp3", 4000)
        arguments = radio.ffmpeg_command("ffmpeg", two, 500, 1200, one, 1000)
        mp3 = check_output(arguments, timeout=6)
        decoded = run(["ffmpeg", "-loglevel", "error", "-i", "pipe:0", "-ac", "1",
                       "-ar", "8000", "-f", "s16le", "pipe:1"],
                      input=mp3, capture_output=True, check=True, timeout=5).stdout
        samples = array("h", decoded)
        self.assertGreater(len(samples), 8000)

        def tone_energy(start, frequency):
            clip = samples[start:start + 800]
            phase = 2 * pi * frequency / 8000
            return sum(sample * cos(i * phase) for i, sample in enumerate(clip)) ** 2 + sum(
                sample * sin(i * phase) for i, sample in enumerate(clip)
            ) ** 2

        self.assertGreater(tone_energy(800, 500), 1e9)
        self.assertGreater(tone_energy(800, 1000), 1e9)
        self.assertGreater(tone_energy(5600, 1000), 100 * tone_energy(5600, 500))

    @skipUnless(shutil.which("ffmpeg"), "FFmpeg is required for the encoding test")
    def test_encode_gives_mixed_sources_one_format(self):
        source = self.args.media / "mono.mp3"
        run(["ffmpeg", "-y", "-loglevel", "error", "-f", "lavfi", "-i", "anullsrc=r=22050:cl=mono",
             "-t", "2", "-b:a", "64k", str(source)], check=True)
        track = radio.Track("mono", "mono", source, 2000)
        (self.args.media / "out.mp3").write_bytes(
            check_output(radio.ffmpeg_command("ffmpeg", track, 0, 1000, encode=True), timeout=6))
        found = check_output(["ffprobe", "-v", "error", "-show_entries", "stream=sample_rate,channels",
                              "-of", "csv=p=0", str(self.args.media / "out.mp3")], text=True)
        self.assertEqual(found.strip(), "44100,2")

    def test_cap_and_shutoff(self):
        station = radio.Station(self.args)
        station.refresh(0, "")
        listeners = (station.subscribe(), station.subscribe())
        self.assertTrue(all(listeners))
        self.assertIsNone(station.subscribe())
        self.args.on_air.unlink()
        self.assertFalse(station.connected(listeners[0]))
        self.assertFalse(station.status()["on_air"])
        restarted = radio.Station(self.args)
        restarted.refresh(*restarted.restore())
        self.assertIsNone(restarted.subscribe())

    def test_traversal_in_featured_and_clearance_is_rejected(self):
        self.featured(["../private"])
        with self.assertRaises(ValueError):
            radio.featured_sources(self.args.snapshot)
        self.clearance["tracks"]["one"]["file"] = "../one.mp3"
        self.write()
        with self.assertRaises(ValueError):
            radio.approved_tracks(self.args.clearance, self.args.media)

    @skipUnless(shutil.which("ffmpeg"), "FFmpeg is required for the audio transport test")
    def test_two_http_listeners_and_off_air(self):
        for name in ("one", "two"):
            run(["ffmpeg", "-y", "-loglevel", "error", "-f", "lavfi", "-i",
                 "anullsrc=r=44100:cl=stereo", "-t", "8", "-b:a", "128k",
                 str(self.args.media / (name + ".mp3"))], check=True)
        station = radio.Station(self.args)
        server = radio.ThreadingHTTPServer(("127.0.0.1", 0), radio.handler_for(station))
        serving = Thread(target=server.serve_forever, daemon=True)
        working = Thread(target=station.run, daemon=True)
        working.start()
        serving.start()
        url = f"http://127.0.0.1:{server.server_port}"
        try:
            deadline = monotonic() + 5
            while not station.status()["on_air"] and monotonic() < deadline:
                sleep(0.02)
            self.assertTrue(station.status()["on_air"])
            self.assertEqual(station.status()["bytes_sent"], 0)
            with urlopen(url + "/listen.mp3", timeout=6) as first, urlopen(url + "/listen.mp3", timeout=6) as second:
                self.assertEqual(first.headers["Content-Type"], "audio/mpeg")
                self.assertEqual(len(first.read(1024)), 1024)
                self.assertEqual(len(second.read(1024)), 1024)
                self.assertEqual(station.status()["listeners"], 2)
                with self.assertRaises(HTTPError) as at_capacity:
                    urlopen(url + "/listen.mp3", timeout=3)
                self.assertEqual(at_capacity.exception.code, 503)
                self.args.on_air.unlink()
                self.assertLess(len(first.read(262144)), 262144)
                self.assertLess(len(second.read(262144)), 262144)
                self.assertFalse(station.status()["on_air"])
                with self.assertRaises(HTTPError) as off_air:
                    urlopen(url + "/listen.mp3", timeout=3)
                self.assertEqual(off_air.exception.code, 503)
        finally:
            server.shutdown()
            server.server_close()
            serving.join()


if __name__ == "__main__":
    main()
