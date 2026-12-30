#!/usr/bin/env python3
"""Publish a featured-only radio input from one accepted GitLab music revision."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
from subprocess import DEVNULL, check_output
from tempfile import TemporaryDirectory
from urllib.parse import urljoin, urlsplit


ID = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,127}\Z")
PLAYLIST = re.compile(r"/playlists/([a-zA-Z0-9_-]{1,128}\.m3u)\Z")
CDN = "https://clevos-music.b-cdn.net"
MAX_METADATA = 8 * 1024 * 1024


def git(repo, *args):
    result = check_output(["git", "-C", str(repo), *args], stderr=DEVNULL)
    if len(result) > MAX_METADATA:
        raise ValueError("GitLab catalog metadata exceeds size limit")
    return result.decode("utf-8-sig")


def extract(repo, revision, facets):
    catalog = json.loads(git(repo, "show", f"{revision}:catalog/featured.json"))
    entries = catalog.get("featured") if isinstance(catalog, dict) else None
    if not isinstance(entries, list) or not entries:
        raise ValueError("missing featured catalog")
    eligible = []
    playlists = {}
    skipped = []
    ids = set()
    for row in entries:
        name = row.get("id") if isinstance(row, dict) else None
        if not isinstance(name, str) or not ID.fullmatch(name) or name in ids:
            raise ValueError("invalid or duplicate featured playlist ID")
        ids.add(name)
        url = row.get("m3u", "")
        row_url = urlsplit(url)
        match = PLAYLIST.fullmatch(row_url.path)
        if match and url == CDN + row_url.path:
            playlist = git(repo, "show", f"{revision}:hooks/client/playlists/{match[1]}")
            base = url
        elif not url and row.get("facet") and facets is not None and (facets / (name + ".m3u")).is_file():
            playlist = (facets / (name + ".m3u")).read_text(encoding="utf-8-sig")
            if len(playlist.encode()) > MAX_METADATA:
                raise ValueError("featured facet export exceeds size limit")
            base = CDN + "/playlists/"
        else:
            skipped.append(name)
            continue
        sources = []
        for line in playlist.splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                source = urljoin(base, line)
                parsed = urlsplit(source)
                if parsed.scheme == "https" and parsed.hostname and not parsed.username and not parsed.password:
                    sources.append(source)
        eligible.append({"id": name})
        playlists[name] = "#EXTM3U\n" + "\n".join(sources) + "\n"
    if not eligible:
        raise ValueError("no featured playlists could be exported")
    return {"git_revision": revision, "featured": eligible}, playlists, skipped


def publish(target, manifest, playlists):
    """Install a complete revision, then atomically replace the worker's snapshot link."""
    if target.exists() and not target.is_symlink():
        raise ValueError("snapshot target must be a symlink or absent")
    base = target.parent / ("." + target.name + "-revisions")
    base.mkdir(parents=True, exist_ok=True)
    key = sha256(json.dumps([manifest, playlists], sort_keys=True).encode()).hexdigest()
    final = base / key
    with TemporaryDirectory(dir=base) as tmp:
        stage = Path(tmp) / "snapshot"
        stage.mkdir()
        (stage / "featured.json").write_text(json.dumps(manifest), encoding="utf-8")
        (stage / "playlists").mkdir()
        for name, playlist in playlists.items():
            (stage / "playlists" / (name + ".m3u")).write_text(playlist, encoding="utf-8")
        if not final.exists():
            stage.rename(final)
        link = Path(tmp) / "active"
        link.symlink_to(final.resolve(), target_is_directory=True)
        os.replace(link, target)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, type=Path)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--facet-export-dir", type=Path)
    args = parser.parse_args()
    revision = git(args.repo, "rev-parse", "--verify", "--end-of-options", args.revision + "^{commit}").strip()
    manifest, playlists, skipped = extract(args.repo, revision, args.facet_export_dir)
    publish(args.output, manifest, playlists)
    print(f"Active input {revision} contains {len(playlists)} featured playlists.")
    if skipped:
        print("Featured entries awaiting a supported export: " + ", ".join(skipped))


if __name__ == "__main__":
    main()
