#!/bin/sh
# Run as the existing QNAP Relay service user. The publisher is off when idle.
set -eu
umask 077
[ "$(id -u)" -ne 0 ] || exit 1

directory="$HOME/.relay-radio-georgia"
[ -d "$directory" ] && [ ! -L "$directory" ] || exit 0
cd "$directory"
script="$HOME/clevos-hub/bin/keep-relay-georgia.sh"
base=https://pub1.relaygateway.net/radio

if [ "${1:-}" = --watchdog ]; then
    [ ! -e paused ] || exit 0
    setsid /bin/sh "$script" --serve </dev/null >/dev/null 2>&1 &
    exit 0
fi

if [ "${1:-}" = --publish ]; then
    curl_config=$(mktemp "$directory/.curl.XXXXXXXX")
    trap 'rm -f "$curl_config"' EXIT
    trap 'exit 1' HUP INT TERM
    { IFS= read -r expiry && IFS= read -r token; } < credential
    case "$token" in ctmcp_*) ;; *) exit 1 ;; esac
    case "$token" in *[!A-Za-z0-9_-]*) exit 1 ;; esac
    printf 'user = "source:%s"\n' "$token" > "$curl_config"
    unset token
    ffmpeg -hide_banner -loglevel quiet -nostdin -re -stream_loop -1 -f concat -safe 1 \
        -i georgia.ffconcat -map 0:a:0 -c:a copy -f mp3 pipe:1 |
    curl --config "$curl_config" --http1.1 --silent --output /dev/null --connect-timeout 8 \
        --request PUT --header 'Content-Type: audio/mpeg' --header 'Transfer-Encoding: chunked' \
        --upload-file - --write-out '%{http_code}\n' "$base/source.mp3" > last_http
    exit
fi

[ "${1:-}" = --serve ] || exit 1
exec 9> supervisor.lock
if command -v flock >/dev/null 2>&1; then
    flock -n 9 || exit 0
else
    /bin/busybox flock -n 9 || exit 0
fi

pid=
stop_publisher() {
    [ -n "$pid" ] || return 0
    kill -TERM -- "-$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    pid=
}
state() {
    [ "$(cat status 2>/dev/null || true)" = "$1" ] || printf '%s\n' "$1" > status
}
trap 'stop_publisher; state stopped; rm -f supervisor.pid' EXIT
trap 'exit 0' HUP TERM INT
printf '%s\n' "$$" > supervisor.pid
state verifying

# Check the exact approved entries. FFmpeg only reads the dedicated lineup.
if ! awk 'NR==1 {ok=($2=="basalt-quiet.mp3")} NR==2 {ok=ok&&($2=="under-the-hill.mp3")} length($1)!=64 {ok=0} END{exit !(ok&&NR==2)}' approved.sha256 ||
   ! sha256sum -c approved.sha256 >/dev/null 2>&1 ||
   [ "$(cat georgia.ffconcat)" != "$(printf 'ffconcat version 1.0\nfile basalt-quiet.mp3\nfile under-the-hill.mp3')" ]; then
    trap - EXIT
    rm -f supervisor.pid
    state clearance_failed
    exit 1
fi

renew_credential() {
    # The renewal secret is a separate line and is never passed in an argument.
    {
        IFS= read -r ignored_expiry
        IFS= read -r ignored_bearer
        IFS= read -r renewal
    } < credential || return 1
    case "$renewal" in ctradio_*) ;; *) return 1 ;; esac
    case "$renewal" in *[!A-Za-z0-9_-]*) return 1 ;; esac
    [ "${#renewal}" -eq 51 ] || return 1
    response=$(printf '{"credential":"%s"}' "$renewal" |
        curl -fsS --max-time 6 --header 'Content-Type: application/json' \
            --data-binary @- https://api.clevertree.chat/mcp/radio/renew 2>/dev/null) || return 1
    expiry=$(printf '%s' "$response" | sed -n 's/.*"expires_epoch":[[:space:]]*\([0-9][0-9]*\).*/\1/p')
    bearer=$(printf '%s' "$response" | sed -n 's/.*"access_token":[[:space:]]*"\(ctmcp_[A-Za-z0-9_-]*\)".*/\1/p')
    case "$expiry" in ''|*[!0-9]*) return 1 ;; esac
    [ "$expiry" -gt "$(date +%s)" ] && [ "${#bearer}" -eq 49 ] || return 1
    tmp=$(mktemp "$directory/.credential.XXXXXXXX") || return 1
    if ! printf '%s\n' "$expiry" "$bearer" "$renewal" > "$tmp" || ! mv -f "$tmp" credential; then
        rm -f "$tmp"
        return 1
    fi
    expires=$expiry
    return 0
}

last_listener=0
retry_at=0
next_renewal=0
delay=5
while :; do
    now=$(date +%s)
    expires=0
    if [ -r credential ] && [ ! -L credential ]; then
        IFS= read -r expires < credential || expires=0
    fi
    case "$expires" in ''|*[!0-9]*) expires=0 ;; esac
    if [ ! -e paused ] && [ -r credential ] && [ ! -L credential ] &&
       [ "$now" -ge "$next_renewal" ] && [ "$((expires - now))" -le 600 ]; then
        next_renewal=$((now + 60))
        if renew_credential; then
            stop_publisher
            retry_at=0
        fi
    fi
    if [ -e paused ] || [ "$expires" -le "$now" ]; then
        stop_publisher
        if [ -e paused ]; then state paused; else state approval_required; fi
        last_listener=0
        sleep 5
        continue
    fi
    status_json=$(curl -fsS --max-time 4 "$base/status.json" 2>/dev/null || true)
    count=$(printf '%s\n' "$status_json" | sed -n 's/.*"listeners":[[:space:]]*\([0-9][0-9]*\).*/\1/p')
    case "$count" in
        ''|*[!0-9]*) ;;
        0) ;;
        *) last_listener=$now ;;
    esac
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
        wait "$pid" 2>/dev/null || true
        pid=
        retry_at=$((now + delay))
        [ "$delay" -ge 60 ] || delay=$((delay * 2))
        [ "$delay" -le 60 ] || delay=60
    fi
    if [ "$((now - last_listener))" -ge 60 ]; then
        stop_publisher
        state idle
        delay=5
        retry_at=0
    elif [ -z "$pid" ] && [ -n "$count" ] && [ "$count" -gt 0 ] && [ "$now" -ge "$retry_at" ]; then
        (
            exec 9>&-
            exec setsid /bin/sh "$script" --publish
        ) </dev/null >/dev/null 2>&1 &
        pid=$!
        state publishing
    elif [ -z "$pid" ]; then
        state reconnecting
    elif printf '%s' "$status_json" | grep -q '"source":[[:space:]]*"live"'; then
        delay=5
    fi
    sleep 5
done
