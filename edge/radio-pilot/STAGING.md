# Local Relay Radio staging

The fixture serves Georgia at `/listen.mp3` and Video Game Music at `/game/listen.mp3`. Both stations share the listener cap. Each idle station renders the bundled SongWalker Default Server Tones through a pipe to FFmpeg, with no audio cache or external library.

Run `edge/tools/featured-radio.py` with its normal private state paths and the following extra options.

- `--default-tones edge/radio-pilot/songwalker/default-server-tones.json` enables the fallback stations. In this mode the worker skips the existing schedule, clearance file, and media directory.
- Narrated entries use the configured local `--speech-command` (default `espeak-ng`). The program reads UTF-8 text from standard input and returns WAV to standard output using `--stdout --stdin`. A missing or unresponsive voice engine yields instrumental tones.
- `--songwalker /path/to/songwalker_cli` selects the installed renderer. FFmpeg must support MP3 decode and LAME encode.
- `--staging-publishers /path/to/private-grants.json` enables source intake on the loopback listener. The private fixture file maps each publisher to station IDs and high-entropy token digests. Use the format `{"publisher":{"georgia":"<SHA-256 token digest>","video-game":"<SHA-256 token digest>"}}`. Keep the fixture outside Git, use owner-only permissions, and replace it atomically when changing grants.
- Create the configured on-air file for Georgia and a separate `game-on-air` file in the same directory for Video Game Music.

An Icecast-compatible encoder authenticates as `source` with the token for the station and pushes MP3 to `/source.mp3` or `/game/source.mp3`. Use the loopback address, and pass credentials through the encoder's secret settings. The local server checks scope before reading audio. A busy station or a publisher already active on the other station returns HTTP 409. The listener URLs stay connected as audio switches. Use `/status.json` and `/game/status.json` to see `live`, `fallback`, or `off-air`.

## Clevertree account approval

For an issuer-backed pilot, use `--radio-issuer-port` instead of `--staging-publishers`. Give the worker and the local issuer the same private `RELAY_RADIO_GRANT_KEY` through restricted credential configuration. The worker sends the encoder credential to the issuer over loopback and rechecks it during the feed. An unavailable issuer closes live intake and lets the tones resume. Configure no public route to the internal grant endpoint.

Use a verified, signed Relay Master catalog revision containing `radio-georgia-publish`. Begin its normal Clevertree approval, approve on the Relay approval page, then redeem privately. The encoder's username is `source` and its password is the redeemed, expiring bearer. The account, station, and gateway scope are checked independently of the public listener route. The signed owner entry currently names `clevertree`. This pilot grants access to Georgia only.

Deploy the publisher proxy rule only after the issuer, fallback renderer, and cleared NobiServ lineup pass staging. Expose only `PUT /radio/source.mp3` over HTTPS and proxy it to the dedicated loopback radio worker. Keep the existing public listener routes and their listener cap. Verify authenticated upload, wrong-station denial, expiry or revocation, and live-to-fallback transitions with an active listener before exposing the publisher route publicly.
