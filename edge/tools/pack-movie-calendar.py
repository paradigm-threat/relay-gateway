#!/usr/bin/env python3
"""Fit every calendar title into a same-year movie window without changing replay dates."""

import argparse
import datetime
import json
from pathlib import Path


def pack(calendar, budget_ms, max_distance, *, previous_only=False):
    dates = {day: datetime.date.fromisoformat(f"2000-{day}") for day in calendar}
    by_date = {date: day for day, date in dates.items()}
    scheduled = {day: [] for day in calendar}
    remaining = dict.fromkeys(calendar, budget_ms)
    overflow = []
    for day in sorted(calendar):
        for row in calendar[day]:
            duration = row["duration_ms"]
            if not 0 < duration <= budget_ms:
                raise ValueError(f"{day} {row['title']} cannot fit in a movie window")
            if duration <= remaining[day]:
                scheduled[day].append(row)
                remaining[day] -= duration
            else:
                overflow.append((day, row))

    moves = []
    directions = (-1,) if previous_only else (1, -1)
    for source, row in overflow:
        candidates = (
            by_date.get(dates[source] + datetime.timedelta(days=distance * direction))
            for distance in range(1, max_distance + 1)
            for direction in directions
        )
        target = next(
            (day for day in candidates if day and remaining[day] >= row["duration_ms"]),
            None,
        )
        if target is None:
            direction = "earlier date" if previous_only else "date"
            raise ValueError(f"No {direction} within {max_distance} days can fit {source} {row['title']}")
        scheduled[target].append(row)
        remaining[target] -= row["duration_ms"]
        moves.append({"from": source, "to": target, "title": row["title"]})

    return {day: rows for day, rows in scheduled.items() if rows != calendar[day]}, moves


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--from-date", type=datetime.date.fromisoformat, required=True)
    parser.add_argument("--minutes", type=int, default=300)
    parser.add_argument("--max-distance", type=int, default=7)
    parser.add_argument("--previous-only", action="store_true", help="Move overflow to an earlier night only.")
    parser.add_argument("--duration-fix", action="append", default=[])
    args = parser.parse_args()
    if not 1 <= args.minutes <= 1440 or not 1 <= args.max_distance <= 31:
        parser.error("Set a window of 1–1440 minutes and a search distance of 1–31 days.")

    config = json.loads(args.input.read_text())
    for correction in args.duration_fix:
        video_id, milliseconds = correction.rsplit(":", 1)
        hits = [row for rows in config["calendar"].values() for row in rows if row["id"] == video_id]
        if not hits:
            parser.error(f"No such movie ID: {video_id}")
        for row in hits:
            row["duration_ms"] = int(milliseconds)
    config["scheduled_calendar"], moves = pack(
        config["calendar"], args.minutes * 60_000, args.max_distance, previous_only=args.previous_only
    )
    config["scheduled_calendar_from"] = args.from_date.isoformat()
    staging = args.output.with_name(args.output.name + ".new")
    staging.write_text(json.dumps(config, ensure_ascii=False, indent=2) + "\n")
    staging.replace(args.output)
    for move in moves:
        print(f"{move['from']} → {move['to']}  {move['title']}")


if __name__ == "__main__":
    main()
