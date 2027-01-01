import argparse
import ipaddress
import json
import socket
import subprocess
import time

def receive(slot, host_address):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        if hasattr(socket, "SO_REUSEPORT"):
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
        sock.bind(("", 47870))
        sock.settimeout(1)
        end = time.monotonic() + 12
        while time.monotonic() < end:
            try:
                message, (ip, _) = sock.recvfrom(16384)
                state = json.loads(message)
            except (TimeoutError, ValueError):
                continue
            if ip != host_address or state.get("host") != "nobiserv-lancast":
                continue
            if state.get("t") != "state" or state.get("slot") != slot or not state.get("playing"):
                continue
            url = state["cast"] if state["mode"] == "cast" else state["url"]
            if not url.startswith(f"http://{host_address}:"):
                raise RuntimeError("Unexpected media URL")
            return state, url
        raise RuntimeError("No active NobiServ announcement for the requested slot")

parser = argparse.ArgumentParser(description="Check a Relay LANcast receiver")
parser.add_argument("slot")
parser.add_argument("--host-address", required=True, type=ipaddress.IPv4Address)
parser.add_argument("--decode", action="store_true")
options = parser.parse_args()
state, url = receive(options.slot, str(options.host_address))
print(json.dumps({k: state[k] for k in ("host", "slot", "mode", "title", "pos", "content_kind")}, ensure_ascii=False))
if options.decode:
    cmd = ["ffmpeg", "-hide_banner", "-nostdin", "-loglevel", "info", "-rw_timeout", "5000000"]
    if state["mode"] == "sync":
        cmd.extend(("-ss", str(state["pos"] / 1000)))
    cmd.extend(("-i", url, "-map", "0:a:0", "-t", "6", "-af", "volumedetect", "-f", "null", "-"))
    result = subprocess.run(cmd, capture_output=True, text=True, timeout=25, check=True)
    rows = result.stderr.replace("\r", "\n").splitlines()
    reports = [row.strip() for row in rows if "Audio:" in row or "n_samples:" in row or "max_volume:" in row or "00:00:06" in row]
    assert any("00:00:06" in row for row in reports), result.stderr
    print("\n".join(reports[-9:]))
