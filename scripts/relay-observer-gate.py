#!/usr/bin/env python3
"""Forced SSH command for the key pub1's relay-ops uses on the mesh servers.

That key may only check a node and run the approved resync. Repair, updates and installs need a
trusted computer's own key. Each node's authorized_keys line reads:

  restrict,from="<pub1 address>",command="/usr/local/sbin/relay-observer-gate" ssh-ed25519 ...

Scripts arrive on stdin (`bash -s -- ARGS`) and must match a checksum below. After changing one of
them in relay-ops, run scripts/test-observer-gate.py, update the checksum, and reinstall the gate
before deploying relay-ops.
"""
import hashlib
import os
import re
import shlex
import subprocess
import sys
import syslog

DATA = r"/opt/relay/data"
FLEET = r"(-|pub1\.relaygateway\.net|mesh1\.relaygateway\.net|mesh2\.relaygateway\.net)"
PLAIN = {
    "true",
    "test -d /opt/relay && echo RELAY_INSTALL=1 || echo RELAY_INSTALL=0",
}
SCRIPTS = {
    # ssh.rs probe_repo_ownership: read-only
    "fa74a4c381376ec0df7b098d8ad93c854643b6dfa7cd6aa9a6f6db74bbb09db0": [DATA],
    # sync_remote.sh: fast-forward branches from another fleet node
    "b767608974aad481063bf4137194501e2a1c4a5b095ed9e98a3091f09d0e4baf": [FLEET, r"9418", DATA],
}
MAX_SCRIPT = 64 * 1024


def refuse(reason):
    syslog.openlog("relay-observer-gate", 0, syslog.LOG_AUTH)
    syslog.syslog(syslog.LOG_WARNING, f"refused ({reason}): {command[:200]!r}")
    print("relay-observer-gate: this key can't run that here", file=sys.stderr)
    sys.exit(126)


command = os.environ.get("SSH_ORIGINAL_COMMAND", "")
if command in PLAIN:
    sys.exit(subprocess.run(["bash", "-c", command], stdin=subprocess.DEVNULL).returncode)
try:
    words = shlex.split(command)
except ValueError:
    refuse("unreadable")
if words[:3] != ["bash", "-s", "--"]:
    refuse("command")
script = sys.stdin.buffer.read(MAX_SCRIPT + 1)
rules = SCRIPTS.get(hashlib.sha256(script).hexdigest())
if rules is None:
    refuse("script")
args = words[3:]
if len(args) != len(rules) or not all(re.fullmatch(rule, arg) for rule, arg in zip(rules, args)):
    refuse("arguments")
sys.exit(subprocess.run(["bash", "-s", "--", *args], input=script).returncode)
