#!/bin/sh
# Switch NobiServ LANcast to a staged build, config and schedule. Restores the previous station on any failure.
# Run on the NAS as the service user. See "Switch the running station" in edge/README.md.
set -eu
umask 077
hub=/share/homes/ari/clevos-hub
stage=${1:?Give the staging directory}
case "$stage" in "$hub"/relay-lancast/?*) ;; *) echo "Use a directory in $hub/relay-lancast" >&2; exit 2;; esac
exe=$hub/bin/clevos-blobd
config=$hub/relay-lancast/config.json
pidfile=$hub/state/blobd.pid
log=$hub/logs/blobd.log
hash() { sha256sum "$1" | cut -d ' ' -f1; }
want() { grep " $1\$" "$stage/expected.sha256" | cut -d ' ' -f1; }
for name in clevos-blobd config.json nobiserv-lancast.md; do [ "$(hash "$stage/$name")" = "$(want "$name")" ]; done
[ "$(hash "$exe")" = "$(want live-blobd)" ]
[ "$(hash "$config")" = "$(want live-config)" ]
. "$hub/hub.env"
[ "$RELAY_EDGE_LANCAST_CONFIG" = "$config" ]
root=${CLEVOS_BLOBD_ROOT:-$hub/home}
bind=${CLEVOS_BLOBD_BIND:-0.0.0.0:8088}
exec 9>"$hub/state/blobd.lock"
if command -v flock >/dev/null 2>&1; then flock -n 9; else /bin/busybox flock -n 9; fi

is_relay() {
    case "$1" in ''|*[!0-9]*) return 1;; esac
    [ "$1" -gt 1 ] && [ -r "/proc/$1/cmdline" ] &&
        [ "$( { tr '\000' '\n' < "/proc/$1/cmdline"; } 2>/dev/null | sed -n '1p')" = "$exe" ]
}
stop_relay() {
    if is_relay "$1"; then kill -TERM "$1"; fi
    count=0
    while is_relay "$1" && [ "$count" -lt 10 ]; do sleep 1; count=$((count+1)); done
    ! is_relay "$1"
}
start_relay() {
    ( trap '' HUP; exec 9>&-; exec "$exe" --root "$root" --bind "$bind" ) </dev/null >>"$log" 2>&1 &
    newpid=$!
    temp=$(mktemp "$hub/state/blobd.pid.XXXXXX")
    printf '%s\n' "$newpid" >"$temp"
    mv -f "$temp" "$pidfile"
}

# Every song must exist. This also puts the listing in memory, so the new station starts in about a second.
( cd /share/CACHEDEV1_DATA/Public
  while IFS= read -r file; do [ -s "$file" ] || { echo "Missing: $file" >&2; exit 1; }; done < "$stage/check.txt" )

oldpid=$(cat "$pidfile")
is_relay "$oldpid"
backup=$(mktemp -d "$hub/relay-lancast/rollback-station.XXXXXX")
cp -p "$config" "$backup/config.json"
cp -p "$exe" "$backup/clevos-blobd"
echo "Rollback copy: $backup"
newpid=
changed=false
restore() {
    failure=$?
    trap - EXIT HUP INT TERM
    if "$changed"; then
        echo 'Activation failed. Restoring the previous station.' >&2
        if [ -n "$newpid" ]; then stop_relay "$newpid" || true; fi
        stop_relay "$oldpid" || true
        cp -p "$backup/config.json" "$config.restore" && mv -f "$config.restore" "$config"
        cp -p "$backup/clevos-blobd" "$exe.restore" && mv -f "$exe.restore" "$exe"
        start_relay
    fi
    exit "$failure"
}
trap restore EXIT
trap 'exit 1' HUP INT TERM

cp -p "$stage/config.json" "$config.next"
cp -p "$stage/clevos-blobd" "$exe.next"
chmod 700 "$exe.next"
changed=true
stop_relay "$oldpid"
mv -f "$config.next" "$config"
mv -f "$exe.next" "$exe"
start_relay
retry=0
while [ "$retry" -lt 60 ]; do
    if is_relay "$newpid" &&
       wget -T 2 -qO "$stage/active-forecast.json" http://127.0.0.1:8088/lancast/forecast &&
       grep -q '"host":"nobiserv-lancast"' "$stage/active-forecast.json" &&
       grep -q '"on_now":true' "$stage/active-forecast.json" &&
       wget -T 2 -qO "$stage/active-queue.json" http://127.0.0.1:47871/queue &&
       grep -q '"id":' "$stage/active-queue.json" &&
       [ "$(hash "/proc/$newpid/exe")" = "$(want clevos-blobd)" ]; then
        changed=false
        trap - EXIT HUP INT TERM
        echo "Station is running at PID $newpid."
        exit 0
    fi
    retry=$((retry+1))
    sleep 1
done
exit 1
