#!/usr/bin/env python3
"""Request a Georgia-only Clevertree grant and save it to an owner-only file."""
import argparse
import datetime
import json
import os
from pathlib import Path
import time
import urllib.request


def mcp(name, arguments):
    req = urllib.request.Request(
        "https://api.clevertree.chat/mcp",
        data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": name, "arguments": arguments}}).encode(),
        headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"},
    )
    with urllib.request.urlopen(req, timeout=10) as response:
        reply = json.load(response)
    return json.loads(reply["result"]["content"][0]["text"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New file in a private directory")
    parser.add_argument("--remember-radio", action="store_true", help="Request 30 days of Georgia-only renewal")
    args = parser.parse_args()
    os.umask(0o077)
    if args.output.exists() or args.output.is_symlink() or args.output.parent.stat().st_mode & 0o077:
        parser.error("Choose a new output file inside an owner-only directory.")
    label = "NobiServ Georgia Radio"
    if args.remember_radio:
        label += " (30-day automatic renewal)"
    pending = mcp("mcp_auth_begin", {"service_id": "radio-georgia-publish",
                                     "agent_label": label, "approval_method": "passkey"})
    if not pending.get("ok"):
        raise SystemExit("Georgia pairing request failed.")
    challenge = pending["challenge_id"]
    expires = datetime.datetime.fromisoformat(pending["expires_at"].replace("Z", "+00:00"))
    print(f"Approve on Clevertree by {pending['expires_at']}\n{pending['approval_url']}", flush=True)
    while time.time() < expires.timestamp():
        status = mcp("mcp_auth_status", {"challenge_id": challenge})
        if status.get("ready_to_redeem"):
            grant = mcp("mcp_auth_redeem", {"challenge_id": challenge, "request_proof": pending["request_proof"],
                                            "remember_radio": args.remember_radio})
            if not grant.get("ok") or not grant.get("access_token"):
                raise SystemExit("Georgia pairing could not be redeemed.")
            if args.remember_radio and not grant.get("radio_renew_credential"):
                raise SystemExit("The issuer did not return a renewal credential.")
            with args.output.open("x") as stream:
                json.dump(grant, stream)
            print("Georgia credential saved to the private destination.")
            return
        if status.get("status") in ("expired", "denied", "cancelled"):
            break
        time.sleep(4)
    raise SystemExit("Georgia approval ended without a usable credential.")


if __name__ == "__main__":
    main()
