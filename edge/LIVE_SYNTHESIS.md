# NobiServ live synthesis

Set `live_synthesis: true` in the private Relay station configuration to
admit original SPC, NSF, NSFE, Songwalker source (.sw) and Songwalker
Archive (.swa) media. Keep the station fallback as ordinary local audio.
Use the declared duration in milliseconds and an optional zero-based
`subsong` on NSF or NSFE. A missing file is excluded from the draw.

For Nintendo sources, enter the finite duration from the chip timing planner
for that subsong. LANcast holds back NSF or NSFE entries of ten minutes or
more, including the legacy decoder fallback. Set `chip_fade_ms` to the
planner's fade duration, including zero for a natural ending. If omitted,
LANcast fades the last five seconds by default.

The station starts one decoder worker and sends 44.1 kHz stereo AAC
frames to all approved receivers using the existing Live Audio
announcement. Each receiver has a bounded in-memory delivery queue.
Closing or switching the stream drops that queue. There is no media
render URL for synthesized sources and no rendered file or cache.

Songwalker archives can use embedded presets and WAV or 16-bit PCM
samples. Plain source can use its checksum-pinned local libraries.
The station worker does not fetch linked sample files. Stage verified
local equivalents before scheduling songs that depend on them.

The worker has a six-second startup deadline, a 750 ms steady-state
clock tolerance and a 96 MiB address-space limit on Linux. Failed
tracks are skipped for the current program. If no item can play, the
station uses the configured local fallback.

ClevOS Home may use `action="draw"` for a stable whole-playlist draw.
Use `action="once" pick="random"` with the finite program as the
first child and the eligible continuation playlists following it.
Existing legacy random rotations retain their behavior.

For a host performance check, invoke the internal worker with one
authorized source and discard its AAC output. The following command
times 20 seconds of material beginning at zero:

```sh
time ./clevos-blobd --synthesis-worker /path/to/source.spc 0 0 20000 >/dev/null
```

Check the current lineup, the forecast, and receiver transitions on a
candidate binary before replacing the running station. Keep the previous
binary and private station configuration available for rollback.
