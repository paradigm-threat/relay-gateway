#!/bin/sh
set -eu
umask 077

dir="${1:?Expected the private media service directory}"
bind="${2:?Expected the private media HTTP bind address}"
exe="$dir/alena-blobd"
pidfile="$dir/media.pid"
[ -x "$exe" ] && [ -r "$dir/media.json" ] && [ -d "$dir/empty" ] || exit 0

exec 8>"$dir/media.lock"
if command -v flock >/dev/null 2>&1; then
    flock -n 8 || exit 0
else
    /bin/busybox flock -n 8 || exit 0
fi

is_listener() {
    case "$1" in ''|*[!0-9]*) return 1 ;; esac
    [ "$1" -gt 1 ] && kill -0 "$1" 2>/dev/null && [ -r "/proc/$1/cmdline" ] || return 1
    [ "$(tr '\000' '\n' <"/proc/$1/cmdline" | sed -n '1p')" = "$exe" ]
}

if [ -r "$pidfile" ] && is_listener "$(cat "$pidfile")"; then exit 0; fi
(
    trap '' HUP
    exec 8>&-
    exec "$exe" --root "$dir/empty" --bind "$bind" --lancast-config "$dir/media.json" --lancast-media-only
) </dev/null >>"$dir/media.log" 2>&1 &
pid=$!
sleep 1
is_listener "$pid" || exit 1
temp=$(mktemp "$dir/media.pid.XXXXXX")
printf '%s\n' "$pid" >"$temp"
mv -f "$temp" "$pidfile"
