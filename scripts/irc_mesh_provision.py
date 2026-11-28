#!/usr/bin/env python3
"""Provision the Relay fleet identity layer on the Ergo IRCd (run ON the publisher, as root).

stdin JSON:
  {
    "accounts": {"pub1": "<pw>", "mesh1": "<pw>", "mesh2": "<pw>", "relay-ops": "<pw>"},
    "founder": "relay-ops",
    "channels": ["#relay", "#relay-stats"],
    "ergo_conf": "/opt/relay/chat/ergo/ircd.yaml",   (optional)
    "host": "127.0.0.1", "port": 6667                (optional)
  }

Idempotent. Steps:
  1. patch ircd.yaml (marker-delimited `fleet` oper-class with only `nofakelag`, plus one oper per
     account whose OPER password is the account password) and SIGHUP ergo when it changed;
  2. register each account (NS REGISTER on a connection using that nick; skipped when PASS login works);
  3. lock each channel: registered to the founder account, `+i`, and a persistent `+o` AMODE for every
     fleet account — only those accounts can JOIN (anonymous / other accounts get 473).

Passwords are never printed. Channels must be EMPTY (stop the IRC agents first) so the founder becomes
the first operator and can CS REGISTER.
"""
import json
import re
import socket
import subprocess
import sys
import time

BEGIN = "# BEGIN relay-mesh-fleet"
END = "# END relay-mesh-fleet"


class C:
    def __init__(self, nick, password=None, host="127.0.0.1", port=6667):
        self.nick = nick
        self.s = socket.create_connection((host, port), timeout=10)
        self.buf = ""
        self.lines = []
        if password:
            self.raw("PASS %s:%s" % (nick, password))
        self.raw("NICK " + nick)
        self.raw("USER relayops 0 * :relay mesh provision")
        self.welcome = self.wait(r" (001|432|433|464|465) ", 8)

    @property
    def logged_in(self):
        self.pump(0.5)
        return self.ok and any(" 900 " in l for l in self.lines)

    @property
    def ok(self):
        return bool(self.welcome and " 001 " in self.welcome)

    def raw(self, line):
        self.s.sendall((line + "\r\n").encode())

    def pump(self, t=0.6):
        end = time.time() + t
        self.s.settimeout(0.2)
        while time.time() < end:
            try:
                d = self.s.recv(65536).decode("utf8", "replace")
                if not d:
                    break
                self.buf += d
            except socket.timeout:
                pass
            except OSError:
                break
        while "\n" in self.buf:
            line, self.buf = self.buf.split("\n", 1)
            line = line.rstrip("\r")
            if line.startswith("PING"):
                self.raw("PONG" + line[4:])
                continue
            self.lines.append(line)

    def wait(self, pat, t=5):
        end = time.time() + t
        while time.time() < end:
            self.pump(0.3)
            for line in self.lines:
                if re.search(pat, line):
                    return line
        return None

    def say(self, line, t=0.9):
        n = len(self.lines)
        self.raw(line)
        self.pump(t)
        return self.lines[n:]

    def close(self):
        try:
            self.raw("QUIT :done")
            self.s.close()
        except Exception:
            pass


def genpasswd(ergo_bin, pw):
    out = subprocess.run([ergo_bin, "genpasswd"], input=pw + "\n", capture_output=True, text=True, check=True)
    return out.stdout.strip().splitlines()[-1]


def patch_conf(path, accounts):
    ergo_bin = path.rsplit("/", 1)[0] + "/bin/ergo"
    text = open(path).read()
    text = re.sub(r"(?ms)^%s.*?^%s\n?" % (re.escape(BEGIN), re.escape(END)), "", text)
    cls = (
        BEGIN + " (oper-class)\n"
        '    "fleet":\n'
        "        title: Relay Fleet Node\n"
        "        capabilities:\n"
        '            - "nofakelag"\n'
        + END + "\n"
    )
    opers = BEGIN + " (opers)\n"
    for name, pw in accounts.items():
        opers += (
            '    "%s":\n'
            '        class: "fleet"\n'
            "        hidden: true\n"
            '        password: "%s"\n' % (name, genpasswd(ergo_bin, pw))
        )
    opers += END + "\n"
    if not re.search(r"(?m)^oper-classes:\n", text) or not re.search(r"(?m)^opers:\n", text):
        raise SystemExit("ircd.yaml missing oper-classes:/opers: sections")
    text = re.sub(r"(?m)^oper-classes:\n", "oper-classes:\n" + cls, text, count=1)
    text = re.sub(r"(?m)^opers:\n", "opers:\n" + opers, text, count=1)
    return text


def main():
    cfg = json.load(sys.stdin)
    accounts = cfg["accounts"]
    founder = cfg.get("founder", "relay-ops")
    channels = cfg.get("channels", [])
    conf = cfg.get("ergo_conf", "/opt/relay/chat/ergo/ircd.yaml")
    host, port = cfg.get("host", "127.0.0.1"), int(cfg.get("port", 6667))

    # 1. oper config. Hashes are fresh each run (bcrypt salts) so only rewrite when markers are absent
    #    or the account set changed — otherwise skip to avoid pointless HUPs.
    old = open(conf).read()
    names_now = sorted(re.findall(r'(?m)^    "([^"]+)":\n        class: "fleet"', old))
    if BEGIN not in old or names_now != sorted(accounts):
        new = patch_conf(conf, accounts)
        open(conf + ".bak-mesh", "w").write(old)
        open(conf, "w").write(new)
        subprocess.run(["systemctl", "kill", "-s", "HUP", "flashback-ergo"], check=True)
        print("ircd.yaml: fleet opers installed + rehash")
        time.sleep(1.5)
    else:
        print("ircd.yaml: fleet opers already present")

    # 2. accounts
    for name, pw in accounts.items():
        c = C(name, pw, host, port)
        if c.logged_in:
            print("account %-10s ok (login)" % name)
            c.close()
            continue
        c.close()
        c = C(name, None, host, port)
        if not c.ok:
            raise SystemExit("cannot connect as %s: %s" % (name, c.welcome))
        out = c.say("NS REGISTER %s" % pw)
        c.close()
        if not any("Account created" in l for l in out):
            raise SystemExit("register %s failed: %s" % (name, [re.sub(pw, "***", l) for l in out]))
        print("account %-10s registered" % name)

    # 3. channels
    if channels:
        f = C(founder, accounts[founder], host, port)
        if not f.logged_in:
            raise SystemExit("founder %s login failed" % founder)
        for ch in channels:
            f.say("JOIN " + ch)
            info = "\n".join(f.say("CS INFO " + ch))
            if "is not registered" in info:
                out = f.say("CS REGISTER " + ch, 1.2)
                if not any("successfully registered" in l for l in out):
                    raise SystemExit("CS REGISTER %s failed (channel not empty? stop agents): %s" % (ch, out))
            f.say("MODE %s +i" % ch)
            for name in accounts:
                if name != founder:
                    f.say("CS AMODE %s +o %s" % (ch, name))
            amodes = "\n".join(f.say("CS AMODE " + ch))
            missing = [n for n in accounts if n != founder and ("Account %s receives mode" % n) not in amodes]
            print("channel %-14s locked (+i + AMODE)%s" % (ch, (" MISSING " + ",".join(missing)) if missing else ""))
        f.close()

    # 4. verify: anonymous join must be refused
    for ch in channels:
        x = C("zzprobe%d" % int(time.time() % 1000), None, host, port)
        out = x.say("JOIN " + ch)
        x.close()
        refused = any(" 473 " in l for l in out)
        print("verify %-14s anonymous join %s" % (ch, "REFUSED (ok)" if refused else "ALLOWED (BAD)"))
        if not refused:
            sys.exit(2)


if __name__ == "__main__":
    main()
