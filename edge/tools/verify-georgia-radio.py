import argparse
import json
from pathlib import Path
import re
import subprocess
import threading
import time
import urllib.request

parser = argparse.ArgumentParser(description="Verify Georgia takeover and fallback with a bounded NobiServ test.")
parser.add_argument("nobiserv", help="NobiServ host with an existing trusted SSH pin")
parser.add_argument("session", type=Path, help="Private JSON file returned by Clevertree pairing")
args = parser.parse_args()
base = "https://pub1.relaygateway.net/radio"
session_path = args.session
if session_path.is_symlink() or session_path.stat().st_mode & 0o077:
    parser.error("The session file must be private to the current user.")
session = json.loads(session_path.read_text())
token = session["access_token"]
if not re.fullmatch(r"ctmcp_[A-Za-z0-9_-]+", token):
    raise RuntimeError("Unexpected Georgia credential format")
expected_host = args.nobiserv
fixture = """set -eu
umask 077
cd "$HOME/.relay-radio-georgia"
config=$(mktemp "$PWD/.georgia-broadcast.XXXXXXXX")
trap 'rm -f "$config"' EXIT
IFS= read -r bearer
printf 'user = "source:%s"\\n' "$bearer" > "$config"
unset bearer
ffmpeg -hide_banner -loglevel error -nostdin -re -f concat -safe 1 -i georgia.ffconcat -map 0:a:0 -t 27 -c:a copy -f mp3 pipe:1 |
curl --config "$config" --http1.1 -fSs --request PUT --header 'Content-Type: audio/mpeg' --header 'Transfer-Encoding: chunked' --upload-file - --max-time 38 https://pub1.relaygateway.net/radio/source.mp3
"""
ready = threading.Event()
stop = threading.Event()
audio_count = [0]
errors = []

def follow_listener():
    try:
        with urllib.request.urlopen(base + "/stream", timeout=8) as stream:
            if stream.headers.get_content_type() != "audio/mpeg":
                raise RuntimeError("Georgia's public listener did not return MP3")
            while not stop.is_set():
                chunk = stream.read(1024)
                if not chunk:
                    raise RuntimeError("Georgia disconnected a continuous listener")
                audio_count[0] += len(chunk)
                ready.set()
    except Exception as exc:
        if not stop.is_set():
            errors.append(exc)

def status():
    with urllib.request.urlopen(base + "/status.json", timeout=5) as response:
        return json.load(response)["source"]

def wait(expected, deadline):
    while time.monotonic() < deadline:
        if errors:
            raise errors[0]
        if status() == expected:
            return time.monotonic()
        time.sleep(.25)
    raise RuntimeError(f"No {expected} status")

worker = threading.Thread(target=follow_listener, daemon=True)
publisher = None
try:
    assert status() == "fallback", "Georgia is already carrying a live source"
    worker.start()
    if not ready.wait(14):
        raise RuntimeError("Georgia did not deliver fallback audio before source start")
    start_bytes = audio_count[0]
    start = time.monotonic()
    publisher = subprocess.Popen(
        ["ssh","-o","BatchMode=yes","-o","StrictHostKeyChecking=yes","-o","ConnectTimeout=6",
         "ari@" + expected_host, fixture],
        stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    publisher.stdin.write((token + "\n").encode())
    publisher.stdin.close()
    live = wait("live", start + 16)
    print(f"Georgia switched from fallback to NobiServ in {live-start:.1f}s.", flush=True)
    publisher.wait(timeout=45)
    stopped = time.monotonic()
    if publisher.returncode:
        err = publisher.stderr.read().decode(errors="replace")
        raise RuntimeError(f"NobiServ publisher exited {publisher.returncode}: " + err.replace(token, "[redacted]").strip())
    fall = wait("fallback", stopped + 12)
    post_bytes = audio_count[0]
    deadline = time.monotonic() + 8
    while audio_count[0] < post_bytes + 8192 and time.monotonic() < deadline and not errors:
        time.sleep(.2)
    if errors:
        raise errors[0]
    assert audio_count[0] >= post_bytes + 8192 and post_bytes > start_bytes
    print(f"Default Server Tones resumed within {fall-stopped:.1f}s of encoder exit. The same public listener received audio across both transitions.")
finally:
    stop.set()
    if publisher and publisher.poll() is None:
        publisher.terminate()
        publisher.wait(timeout=10)
