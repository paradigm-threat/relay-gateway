#!/usr/bin/env python3
"""Refresh the Relay station's local calendar and Christmas playlist metadata."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from functools import lru_cache
from pathlib import Path
import argparse
import json
import re
import subprocess


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--calendar", type=Path, required=True)
    parser.add_argument("--aliases", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--ffprobe", default="ffprobe")
    parser.add_argument("--christmas", type=Path, required=True)
    parser.add_argument("--sleep", type=Path)
    args = parser.parse_args()

    config = json.loads(args.base.read_text())
    root = Path(config["media_root"]).resolve(strict=True)
    aliases = json.loads(args.aliases.read_text()) if args.aliases else {}
    calendar = json.loads(args.calendar.read_text())["recommended"]

    @lru_cache(maxsize=1024)
    def inspect(path, require_video):
        try:
            item = (root / path).resolve(strict=True)
            if root not in item.parents or not item.is_file():
                return None
            if require_video and item.suffix.lower() not in {".mp4", ".m4v"}:
                return None
            result = subprocess.check_output(
                [args.ffprobe, "-v", "error", "-show_entries",
                 "format=duration:stream=codec_name,codec_type,duration:stream_disposition=default,attached_pic",
                 "-of", "json", str(item)],
                stderr=subprocess.DEVNULL, timeout=8,
            )
            data = json.loads(result)
            streams = data.get("streams", [])
            audio = [stream for stream in streams if stream.get("codec_type") == "audio"]
            primary_audio = [stream for stream in audio if stream.get("disposition", {}).get("default")] or audio[:1]
            video = [stream for stream in streams if stream.get("codec_type") == "video"
                     and not stream.get("disposition", {}).get("attached_pic")]
            if require_video and ({stream.get("codec_name") for stream in video} != {"h264"}
                                  or any(stream.get("codec_name") != "aac" for stream in primary_audio)):
                return None
            if not require_video and not audio:
                return None
            duration = data["format"]["duration"]
            if require_video:
                main_video = next((s for s in video if s.get("disposition", {}).get("default")), video[0])
                video_duration = main_video.get("duration")
                if video_duration not in (None, "N/A", "0.000000"):
                    duration = video_duration
            duration = round(float(duration) * 1000)
            if not 0 < duration <= 86400000:
                return None
            return {"path": str(item.relative_to(root)), "duration_ms": duration}
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            return None

    def movie(row):
        ident = str(row.get("id", ""))
        if not re.fullmatch(r"[A-Za-z0-9_-]{1,70}", ident) or not row.get("media"):
            return None
        mapped = aliases.get(ident, str(Path("Videos") / row["media"]))
        entry = inspect(mapped, True)
        if entry:
            return dict(entry, id="movie-" + ident, title=str(row["title"])[:180])
        return None

    def day(row):
        key = row["day"]
        try:
            datetime.strptime("2024-" + key, "%Y-%m-%d")
        except ValueError:
            return None
        return key, [movie(item) for item in row["movies"]]

    with ThreadPoolExecutor(max_workers=2) as pool:
        config["calendar"] = {key: [item for item in items if item]
                              for key, items in filter(None, pool.map(day, calendar))}
    def album(directory, group):
        folder = (root / directory).resolve(strict=True)
        if root not in folder.parents or not folder.is_dir():
            raise SystemExit(group + " directory is outside the approved library")
        tracks = []
        for number, path in enumerate(sorted(folder.iterdir()), 1):
            if path.suffix.lower() not in {".mp3", ".flac", ".m4a", ".ogg", ".wav"}:
                continue
            entry = inspect(path, False)
            if entry:
                tracks.append(dict(entry, id=group + "-" + str(number), title=path.stem[:180]))
        return tracks

    christmas = album(args.christmas, "christmas")
    if not christmas:
        raise SystemExit("No local Christmas audio found")
    config["playlists"]["christmas"] = christmas
    if args.sleep:
        sleep = album(args.sleep, "sleep")
        if sleep:
            config["playlists"]["sleep"] = sleep
    staging = args.output.with_suffix(".new")
    staging.write_text(json.dumps(config, indent=2))
    staging.replace(args.output)
    today = datetime.now().strftime("%m-%d")
    print("Calendar dates:", len(config["calendar"]), "dates with compatible media:",
          sum(bool(items) for items in config["calendar"].values()))
    print("Christmas tracks:", len(christmas), "compatible movies today:", len(config["calendar"].get(today, [])))


if __name__ == "__main__":
    main()
