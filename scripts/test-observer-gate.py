#!/usr/bin/env python3
"""The observer gate must accept exactly what relay-ops sends today, and nothing else."""
import hashlib
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
GATE = ROOT / "scripts/relay-observer-gate.py"
ops = ROOT / "src/bin/relay-ops"
sync = (ops / "sync_remote.sh").read_text()
ownership = re.search(r'let script = r#"(set -eu\nDATA=.*?)"#;', (ops / "ssh.rs").read_text(), re.S)[1]
gate_text = GATE.read_text()
for name, text in (("sync_remote.sh", sync), ("probe_repo_ownership", ownership)):
    digest = hashlib.sha256(text.encode()).hexdigest()
    assert digest in gate_text, f"{name} changed: update its checksum in {GATE.name} to {digest}"


def run(command, stdin=""):
    env = {**os.environ, "SSH_ORIGINAL_COMMAND": command}
    return subprocess.run([sys.executable, GATE], input=stdin, env=env, capture_output=True, text=True).returncode


assert run("true") == 0
assert run("bash -s -- /opt/relay/data", ownership) == 0
refused = [
    ("", ""),
    ("bash", "id"),
    ("true; id", ""),
    ("bash -s -- /opt/relay/data", "id"),
    ("bash -s -- /opt/relay/data", ownership + "\nid\n"),
    ("bash -s -- /etc", ownership),
    ("bash -s -- /opt/relay/data extra", ownership),
    ("bash -s -- evil.example 9418 /opt/relay/data", sync),
    ("bash -s -- mesh1.relaygateway.net 22 /opt/relay/data", sync),
    ("bash -s -- 'mesh1.relaygateway.net\n' 9418 /opt/relay/data", sync),
    ("scp -t /root", ""),
    ("rm -rf /opt/relay/data", ""),
]
for command, stdin in refused:
    assert run(command, stdin) == 126, command
print(f"observer gate: 2 allowed, {len(refused)} refused")
