#!/bin/sh
# Run as the Relay service user from a persistent QNAP cron entry.
set -eu
umask 077

if [ "$(id -u)" -eq 0 ]; then
    echo 'Run the Relay edge watchdog as the service user.' >&2
    exit 1
fi

hub="${CLEVOS_HUB_ROOT:-$HOME/clevos-hub}"
# An opted-in private media listener uses its own port and PID.
if [ -x "$hub/bin/keep-relay-private-media" ]; then
    "$hub/bin/keep-relay-private-media" || echo 'Private Relay media watchdog failed.' >&2
fi
# Private Storage replica (port 18953). Exits at once when it is already running.
if [ -x "$HOME/.relay-storage/start-replica.sh" ]; then
    "$HOME/.relay-storage/start-replica.sh" || echo "Storage replica watchdog failed." >&2
fi
# An opted-in public Georgia broadcaster waits for listeners before sending audio.
if [ -x "$hub/bin/keep-relay-georgia.sh" ]; then
    "$hub/bin/keep-relay-georgia.sh" --watchdog || echo 'Georgia radio watchdog failed.' >&2
fi

exe="$hub/bin/clevos-blobd"
state="$hub/state"
pidfile="$state/blobd.pid"
log="$hub/logs/blobd.log"
[ -x "$exe" ] && [ -r "$hub/hub.env" ] || exit 0

. "$hub/hub.env"
root="${CLEVOS_BLOBD_ROOT:-$hub/home}"
bind="${CLEVOS_BLOBD_BIND:-0.0.0.0:8088}"
[ -d "$root" ] && [ -r "${RELAY_EDGE_LANCAST_CONFIG:-}" ] || exit 0

mkdir -p "$state" "$hub/logs"
exec 9>"$state/blobd.lock"
if command -v flock >/dev/null 2>&1; then
    flock -n 9 || exit 0
else
    /bin/busybox flock -n 9 || exit 0
fi

is_relay() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
    esac
    [ "$1" -gt 1 ] && kill -0 "$1" 2>/dev/null && [ -r "/proc/$1/cmdline" ] || return 1
    [ "$( { tr '\000' '\n' <"/proc/$1/cmdline"; } 2>/dev/null | sed -n '1p')" = "$exe" ]
}

if [ -r "$pidfile" ] && is_relay "$(cat "$pidfile")"; then
    exit 0
fi

temp_pidfile=$(mktemp "$state/blobd.pid.XXXXXX")
trap 'rm -f "$temp_pidfile"' EXIT
(
    trap '' HUP
    exec 9>&-
    exec "$exe" --root "$root" --bind "$bind"
) </dev/null >>"$log" 2>&1 &
pid=$!
sleep 1
if ! is_relay "$pid"; then
    printf '[%s] Relay edge failed to start (PID %s).\n' "$(date -Iseconds)" "$pid" >>"$log"
    exit 1
fi
printf '%s\n' "$pid" >"$temp_pidfile"
mv -f "$temp_pidfile" "$pidfile"
printf '[%s] Relay edge watchdog started PID %s.\n' "$(date -Iseconds)" "$pid" >>"$log"
