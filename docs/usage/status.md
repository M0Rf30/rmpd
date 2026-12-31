# Status

## Implemented

- **Core**: MPD protocol server (TCP/Unix sockets), event bus, configuration management, logging via `tracing`
- **Library**: filesystem scanning + watcher, SQLite database (with FTS5 full-text search), metadata/artwork extraction via `symphonia`
- **Shared database**: `[database] mode = "proxy"` uses the database of another MPD or rmpd server, like MPD's `proxy` plugin ([setup](../configuration/overview.md#using-another-servers-database))
- **MPD protocol**: playback commands (play/pause/stop/seek), queue management (add/delete/move/shuffle), database queries (find/search/list), status/statistics, playlist management (`.m3u`, `.m3u8`, `.pls`, XSPF/ASX; `.cue` sheets expand into range-restricted virtual tracks, reported with `RealUri`), output control, stickers on songs, playlists, tags and filters
- **Audio**: gapless playback, crossfade and MixRamp transitions, ReplayGain, internet radio input with Shoutcast/Icecast (ICY) "now playing" metadata — see [Format Support](#format-support) for codec coverage and [Integrations](#integrations) for multi-room, MPRIS, and OpenSubsonic
- **Network storage**: `mount`/`unmount` shell out to the system `mount(8)` for NFS and SMB/CIFS shares (Linux and macOS), exposed under the music directory like MPD's storage plugins — no in-process NFS/SMB client

## Differences from MPD

rmpd is a separate implementation, not a fork. It adds no commands of its own to the protocol. Anything that behaves differently from MPD and isn't listed here is a bug: please [report it](https://github.com/M0Rf30/rmpd/issues).

- Configuration is TOML. `mpd.conf` is not read, but its keys get a hint pointing to the rmpd equivalent ([diagnostics](../configuration/overview.md#diagnostics)).
- Partitions group outputs; they all share one queue and player.
- The `proxy` database keeps a local copy of the other server's database instead of forwarding each query.
- A FLAC file with an embedded cue sheet appears as a folder of tracks. Set `embedded_cue_as_directory = false` under `[playlist]` for MPD's behaviour.

## In Progress

- Ogg Vorbis stream encoder for `httpd`/`shout`/`recorder`: no production-ready
  pure-Rust encoder exists yet, and rmpd avoids C bindings. `wav`, `pcm`,
  native pure-Rust `flac` and `opus` encoders are available today.
