# Relay edge server

This is the small Relay HTTP server used on NobiServ. The existing `clevos-blobd` binary name and `--root` and `--bind` options keep the hub launcher compatible. LANcast runs in the same Relay edge process when configured.

Build with `cargo build --manifest-path edge/Cargo.toml --release --locked`. For NobiServ, add `--target armv7-unknown-linux-musleabihf` with an ARMv7 musl cross-linker. The shared Clevertree Components dependency is pinned on GitLab. Use a GitLab credential with read access to that repository.

## Set up a scheduled LANcast station

Run the normal Relay edge binary and set `RELAY_EDGE_LANCAST_CONFIG` to the local JSON file. You can also pass `--lancast-config FILE` explicitly. Put the environment variable in the existing hub configuration to reuse its supervisor and service identity. Set the household time zone through the process environment or the host clock. The service reads a pinned local copy of the schedule from ClevOS Home. Replace that file and restart Relay when applying a reviewed schedule revision.

```json
{
  "schedule": "/srv/relay/nobiserv-lancast.md",
  "media_root": "/mnt/media",
  "media_origin": "http://10.0.0.109:8088",
  "host": "nobiserv-lancast",
  "name": "NobiServ LANcast",
  "fallback": "music",
  "song_controllers": ["10.0.0.50"],
  "playlists": {
    "music": [
      {"id": "example-audio", "title": "Example", "path": "music/example.mp3", "duration_ms": 180000}
    ]
  }
}
```

Schedule entries use `<ct-playlist src="local:music">`. Playlist paths are relative to the approved media root. Use stable IDs and measured durations. A play slot loops its selected playlist until the next start time. A mix slot interleaves its available playlists. A once slot plays the first playlist once, then loops the second until the next start time. A once slot without `stop` can overrun the next slot and start its successor after the last movie. Set a same-day `stop="23:00"` on the once slot to schedule only whole titles that fit before that time. Relay keeps catalog order among the selected titles and plays the fallback playlist in the remaining time. The full date lineup stays available for manual replay. Resolve `local:year-catalog` from the configured calendar using the host’s month and day. Keep private paths in the node configuration. Movies and music can appear in the same playlist. Put only receiver-compatible movies in the catalog. The station serves the file bytes and receivers decode them. An unavailable playlist falls back to its configured local music group. A missing media mount leaves the tip server available and the station rechecks for media within 30 seconds.

LAN discovery and queue state use the shared Music protocol on UDP 47870 and TCP 47871. The Relay HTTP listener serves local media at `/lancast/media/<id>` using byte ranges. The feature serves a fixed catalog to LAN clients and keeps the schedule on the host. Receivers on the optional `song_controllers` list can use Next and Previous to select existing songs on the trusted LAN. Queue contents, scheduled transitions, and movies remain controlled by Relay. The selection resets when the effective playlist changes. Give those receiver addresses DHCP reservations if they need to retain control. The existing house radio continues to provide Live Audio at its separate URL.

Schedule Control is opt-in via a separate `schedule_controllers` list of private IPv4 addresses. Reserve these addresses for approved receivers on the trusted LAN. Keep this listener off public and proxied interfaces. This uses the receiver's TCP peer address as its identity, with the same LAN administration model as song navigation. Set an explicit port in `media_origin` so receivers can discover the schedule endpoint.

- `GET /lancast/programs?date=MM-DD` lists eligible slots and their lineup titles. Omit the date for the host's current day.
- `POST /lancast/control` takes JSON with the current `host` and queue `generation`. Use `action: "play"` with the configured slot's start minute and `date`, `action: "select"` with an existing `index`, `action: "seek"` with the current `index` and `position_ms`, or `action: "next"` and `action: "previous"` to move relative to the host playhead. Use `action: "seek_by"` with the current `index` and a signed `delta_ms` of up to 60 seconds to seek relative to the host. Relay bounds relative seeks to the current item. Invalid or stale actions leave the host queue intact.
- Starting an approved lineup replaces the current broadcast immediately and plays the lineup once. At its end, Relay rejoins the live schedule at the current wall-clock position. Item selection and seeking preserve the active lineup and its order.

Before switching a node, run the new edge binary on a spare HTTP port with an isolated fixture. Check the UDP clock, queue, media types, ranges, and music-to-movie transition. Restart the existing edge service with the new build and confirm its tip HTTP paths and LANcast endpoints. Keep the last working binary and configuration next to the deployment for rollback.

### Switch the running station

[`tools/activate-lancast.sh`](tools/activate-lancast.sh) switches NobiServ to a staged binary, config and schedule. Playback stops for a few seconds. Create a directory in `/share/homes/ari/clevos-hub/relay-lancast` with these files:

- `clevos-blobd`, `config.json` and `nobiserv-lancast.md`. The config's `schedule` must point to this copy of the schedule, which stays in use after the switch.
- `check.txt`, with every playlist file's path relative to `/share/CACHEDEV1_DATA/Public`, one per line.
- `expected.sha256`, with a `sha256sum` line for each of the first three files, plus lines named `live-blobd` and `live-config` for the binary and config now running.

Run `sh activate-lancast.sh <directory>` on the NAS as the service user. It stops before changing anything if a hash differs or a song is missing. It saves a rollback copy and restores the previous station if the new one is not on air within about a minute.


## Long playlists

A playlist can hold up to 20,000 songs. A calendar day can hold up to 512 titles.

- **Queue window:** when a lineup has more than 200 entries, `/queue` serves 200 of them around the current song. The response then includes `offset`, the lineup position of the first entry, and `total`, the full count. `index`, the announced `idx`, and every control command count from the start of the served entries. The window moves when playback nears its edge, and the queue generation changes with it. A command for an earlier window returns 409.
- **File checks:** Relay checks every file at startup and every 10 minutes. It rechecks the files in the window every 30 seconds, and the whole library at once if any of those came or went. Playback never waits for these checks. If a file changes elsewhere in a music lineup, the current song keeps playing.

### Daily rotation

Without rotation, a slot starts at the first song every day. Add `rotate="daily"` to continue each day where the slot stopped the day before:

```html
<ct-schedule at="13:00" action="mix" rotate="daily">
  <ct-playlist title="Casual" src="local:casual"></ct-playlist>
  <ct-playlist title="OC ReMix" src="local:casual-ocremix"></ct-playlist>
</ct-schedule>
```

Each playlist has one fixed shuffled order and plays all of it before repeating. In a mix, playlists take equal turns, and a short list plays each song at most once per lineup. In a once slot, only the music after the lead program rotates. The year catalog cannot rotate. A manual replay of a rotating slot lasts as long as the slot.

Relay calculates the day's starting place from the date, so a restart returns to the same song. Song skips and movies that overrun do not change the next day's place. Changing a playlist or a slot time recalculates the rotation, so recently played songs can come up again once.

### Test beside a running station

Set `discovery_port` and `queue_port` in a test configuration, and use another `--bind` port and `host`. Normal receivers do not see a station on other ports.

## Program guide

Receivers discover the read-only guide through `guide_port` and `guide_revision` in the station announcement. Older receivers can ignore both fields. Use `GET /lancast/forecast` directly on the Relay HTTP port from the LAN. Its version 1 response contains the station identity, forecast revision, generation time, and programs intersecting the next 24 elapsed hours. Program boundaries carry epoch milliseconds, station-local dates, and UTC offsets. The station zone is included when available from the host. Only movie titles and program labels are included.

Relay uses the live scheduler’s current media and once-playlist cutoff rules. A replay contributes its remaining duration at the current playhead and the next live program at the time the replay ends. A seek within a regular scheduled program keeps its wall-clock handoff. The forecast is refreshed at least every 15 seconds and when playback changes the schedule. Guide access does not grant Schedule Control. Expose this endpoint directly on the LAN and keep it off public proxies.

## Verify the evening program offline

Run `clevos-blobd --lancast-config FILE --lancast-preview 17:00 --lancast-preview 18:00 --lancast-preview 23:00` to check what the current calendar date would play at each time. This command does not open server sockets. Build the config calendar from the NAS’s existing recommended movie metadata using `tools/build-evening-catalog.py`. It verifies local H.264/AAC MP4 copies and records durations without transcoding. An administrator can supply an explicit local alias when the catalog points to a different copy.

## QNAP automatic startup

NobiServ uses QTS persistent cron to start the Relay edge process after a NAS restart and retry when storage is still mounting. The watchdog runs under the existing service account, reads the existing hub environment and uses the same binary, log and PID file as a manual launch. It verifies the saved PID's executable argument before treating a process as Relay and serializes concurrent watchdog runs. It never sends playback commands or shuts down a running process.

Copy [the watchdog](tools/keep-relay-edge.sh) from the merged GitLab release to `/share/homes/ari/clevos-hub/bin/keep-relay-edge.sh` using the service account and make it executable. While Relay is already running, execute the script as `ari` and confirm the Relay PID and queue generation stay the same.

As the QNAP administrator, back up `/etc/config/crontab`, then add the following entry exactly once. Run `crontab /etc/config/crontab` and `/etc/init.d/crond.sh restart` to activate it using [QNAP's persistent cron procedure](https://www.qnap.com/en-me/how-to/faq/article/how-to-add-jobs-to-crontab-to-schedule-a-job). Confirm the entry is present in both `/etc/config/crontab` and `crontab -l`.

```cron
* * * * * /usr/bin/sudo -n -H -u ari -- /bin/sh /share/homes/ari/clevos-hub/bin/keep-relay-edge.sh
```

After restarting the NAS during a program handoff, check that the boot ID changed and that `blobd.log` shows the watchdog starting Relay without an SSH launch. Verify the live queue at port 47871, `GET /lancast/forecast` on the Relay HTTP port, and a playing station announcement on UDP 47870. If the watchdog must be removed, delete just its cron line and reload persistent cron using the same QNAP procedure.


### Account control on NobiServ

Keep discovery, the queue, and media on their existing listener. Add a separate
TLS listener for control and remove the legacy song and schedule controller lists.

```json
"account_control": {
  "owner": "clevertree",
  "bind": "10.0.0.109:18954",
  "certificate": "/private/path/nobiserv-cert.pem",
  "key": "/private/path/nobiserv-key.pem"
}
```

Use the NobiServ certificate chain already trusted by the Inbox Storage client.
The Relay issuer must load the matching station ID and owner from
`catalog/playback-access.json` and advertise the `music-playback` service.
Only the one-use command ticket crosses the LAN. Relay checks the live account
grant and exact command again at redemption. Successful requests use the
station’s existing generation and index guards, then publish the new playhead.

To verify the rollout, follow the same station on a signed-in Mac and an LG
receiver. Check seek, Next and Previous, then sign out and verify listening still
works. Check denial from another account and a connection presenting a different
certificate. Keep the existing listener and configuration available for rollback.
## Move movie overflow to nearby dates

Run `tools/pack-movie-calendar.py` with the current config, a separate output path, and `--from-date YYYY-MM-DD`. The default movie window is five hours. The tool keeps titles that fit on their catalog dates, then tries nearby dates in order of distance, preferring the next day on a tie. Use `--previous-only` to assign overflow to earlier nights only. It fails if a title is too long or cannot be placed within the search window. The original calendar still supplies manual replays. Choose an activation date after any already-aired source or destination dates to avoid automatic repeats during rollout.

## Private media for one scheduled player

A device that runs its own schedule can use a second Relay edge listener with `--lancast-media-only`. Bind a different LAN port and configure `media_receivers` with the approved device’s reserved private IPv4 address. This mode serves only declared media and M3U lists at `/lancast/playlist/<group>.m3u`. It opens no broadcast socket or LANcast control endpoint. The device needs valid local paths for the assigned catalog entries. Keep media paths, device reservations, and config on the NAS.

On QNAP, install `tools/keep-relay-media.sh` and create an executable `bin/keep-relay-private-media` under the hub. The executable invokes the script with the media directory and private bind address. The existing Relay watchdog calls this hook as the service user, using an independent PID and lock. The directory holds the private listener binary, `media.json`, and an empty static root. The watchdog works alongside the existing station.

## Public featured radio pilot

Run a supervised Relay Edge radio worker on a Linux host. It uses one shared, continuous shuffle by default. Pass an optional `--schedule` manifest to run daily programs in the station timezone. A worker can stay idle with its schedule clock running. FFmpeg starts only when a listener connects, feeds the same stream to all connected listeners, and mixes transitions with FFmpeg. Away from a transition, it can copy pre-encoded MP3 packets. No sound device is required.

### Refresh the latest curated playlists

Use a read-only GitLab checkout of `clevertree/clevos-music`. The exporter reads only Git metadata files for a selected commit. It takes the published `catalog/featured.json` list and includes the corresponding local exports. It never downloads a media URL or follows a nested M3U. An entry represented only by a catalog facet needs a prepared `<id>.m3u` in `--facet-export-dir`. The exporter reports unsupported entries by ID.

Run these steps from a supervised timer. Keep the last successful snapshot if either step fails.

```sh
git -C /srv/relay-radio/clevos-music fetch --quiet origin refs/heads/main
python3 /opt/relay-edge/tools/export-featured-radio.py \
  --repo /srv/relay-radio/clevos-music --revision FETCH_HEAD \
  --output /srv/relay-radio/featured
```

The exporter replaces the `featured` symlink only after writing the complete revision beside it. Keep its older revisions for rollback. The running station checks for changes and switches a valid new rotation at a track boundary. If the exporter or source is temporarily unavailable, the worker can restart using its last accepted input and clock anchor.

### Approve and provision audio

Maintain a station-owner-controlled clearance list outside the public catalog. Each key is the exact HTTPS media reference from an approved playlist. Several source references may map to the same stable track ID. The worker deduplicates across playlists by that ID. A Featured badge alone does not grant broadcast clearance. Prepare the local copies as matching 128 kbps MP3s and enter measured durations in milliseconds.

```json
{
  "schema": "relay.radio-clearance.v1",
  "tracks": {
    "https://music.example/approved/one.mp3": {
      "id": "original-one",
      "title": "Original track",
      "file": "original-one.mp3",
      "duration_ms": 180000
    }
  }
}
```

Replacing the clearance file with an empty track map takes the station off air. Removing a track invalidates any active rotation that contains it. Keep the clearance file and the media directory unavailable to public HTTP.

### Run and stop the station

```sh
python3 /opt/relay-edge/tools/featured-radio.py \
  --snapshot /srv/relay-radio/featured \
  --clearance /etc/relay-radio/clearance.json --media /srv/relay-radio/audio \
  --state /var/lib/relay-radio/state.json --on-air /var/lib/relay-radio/on-air \
  --port 19082 --max-listeners 10 --crossfade-ms 3000
```

The shared station clock includes a 3-second crossfade by default. Set `--crossfade-ms 0` to turn it off or choose up to 12000 milliseconds. Relay shortens the overlap for short tracks and skips crossfade when the rotation has one track. Listeners who tune in mid-transition hear the same crossfade at the current station position. The status response reports the effective overlap.

The [pub1 daily schedule](radio-pilot/daily-program.json) uses America/New_York.
Sleep starts at 11 p.m., Ambient runs from 8 to 10 a.m. and 9 to 11 p.m., and
Casual / Featured runs between those Ambient blocks. Sleep uses a 24-second
crossfade. The [source catalog](radio-pilot/songwalker/catalog.json) identifies
the prepared SongWalker assets. Only media with an entry in the independent
clearance file can play, including media named explicitly by the schedule.
The service reads the local manifest and clearance file on change, and status
reports the program and track ID. Keep the audio masters on the radio host.

Pass `--game-catalog /etc/relay-radio/game-catalog.json` to add continuous
Video Game Radio. Only entries also present in the local clearance file play.
Identical asset hashes count once. Georgia's Featured program includes those
game entries, and its Ambient program includes only game entries tagged
`ambient`. The current audited source catalog covers 6,385 OC ReMix records
and 5,817 VGMix records. Those counts are catalog metadata; the pilot game
pool has two separately cleared SongWalker masters.

Both programs share the worker's one listener cap. The game station has its
own `game-on-air` marker and `game-state.json` in the existing state directory.
Use the extensionless `/radio/stream` and `/radio/game/stream` HTTPS routes as
live sources in Music and LANcast. The original Georgia HTTPS paths still work.

The worker listens on loopback. Configure the station HTTPS proxy to expose only `/listen.mp3` and `/status.json`, disable stream buffering and caching, and set reasonable connection and request limits. Add the HTTPS stream URL to Clevertree Music or open it with a radio player. Start with ten listeners only if the remaining Linode transfer pool supports it. At full use, ten 128 kbps listeners consume about 415 GB in 30 days before overhead. The status endpoint reports process-level audio bytes so operators can compare it with Cloud Manager.

For a station on the home network, set `--bind` to the host's private address. Public addresses are refused. Add `--encode` when the recordings have mixed sample rates or bit rates, so the stream keeps one format. The worker needs Python 3.7 or later.

The worker checks every approved recording when the clearance list, the playlists or the media folder changes, then keeps the result until the next change. A rotation of 10,000 songs can take several seconds to check on a NAS, so publish updates in one step. After deleting recordings, publish a clearance list without them.

Create the `on-air` file to enable the public stream once ready. Remove it to stop accepting and close active listeners. Start with the file absent. A restart and playlist refresh preserve this choice. The accepted catalog, the local clearance list, and the operator's on-air marker have separate lifecycles.

Run the offline test with `python3 edge/tools/test-featured-radio.py`. It uses synthetic silence when FFmpeg is available. The worker and exporter are the server pilot. Station-scoped Relay publishing and native directory integration require their own wiring.

### Stage on a Relay host

The [off-air pilot files](radio-pilot/) seed named review playlists for Songwalker originals, Lobby Classical, NES/SNES, OC ReMix and VGMix. The Songwalker playlist points to two original pilot recordings. Each remaining playlist is empty until its exact audio entries are approved. They are local station inputs and have no effect on Music's public Featured directory. Keep approval for the source library separate from approval for each arrangement and recording.

Copy the worker to `/opt/relay-radio/featured-radio.py`, the pilot config and featured tree to `/etc/relay-radio/`, and the unit to `/etc/systemd/system/`. Provide an empty `/srv/relay-radio/audio` directory. Use the bundled empty clearance file only for a fresh install. Preserve the live clearance file and operator state on updates. The unit has a dedicated identity and may only communicate on loopback. Leave the public reverse proxy and the on-air marker unset while staging.

Start the unit and confirm that `http://127.0.0.1:19082/status.json` reports `on_air: false`, zero listeners, and zero audio bytes. `/listen.mp3` should return HTTP 503. Publish the HTTPS listener separately once a verified featured queue and headroom are available.

The pub1 pilot playlist contains **Chiptune March** and **Synth Waves** from the local Songwalker demos. The prepared 128 kbps MP3 copies live on the station. Keep the audio out of Git. The fallback clearance file in a fresh install stays empty until the audio is provisioned and a station operator installs the clearance map.

| File | Prepared duration | SHA-256 |
| --- | ---: | --- |
| `chiptune-march.mp3` | 12.035 s | `b01b0b7b9f1f5f5834d362c92a82b045b8f67e6749bd30a7875a17d95fbfce7a` |
| `synth-waves.mp3` | 17.463 s | `f6caf9e75f50a5fdea58b63f55b76a2d8d25d13eeded7916743b0a506c485357` |

### Public endpoint on pub1

Import [the station's Caddy routes](radio-pilot/Caddyfile.pub1-radio) inside the existing HTTPS catch-all site on pub1. They match only the public pub1 hostname and route the two read endpoints to the loopback worker. Validate the full Caddy configuration before reloading. Check that the public stream endpoint returns HTTP 503 with the on-air marker absent.

After verifying the cleared playlist and available transfer, create the existing station marker. Confirm that the [listen URL](https://pub1.relaygateway.net/radio/listen.mp3) responds with `audio/mpeg` and that [status](https://pub1.relaygateway.net/radio/status.json) shows the approved track and effective crossfade. Remove `/var/lib/relay-radio/on-air` to disconnect listeners and return the stream to HTTP 503. Keep the raw media outside the public proxy.
