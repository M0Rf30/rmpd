# Status

## Implemented

- **Core**: MPD protocol server (TCP/Unix sockets), event bus, configuration management, logging via `tracing`
- **Library**: filesystem scanning + watcher, SQLite database (with FTS5 full-text search), metadata/artwork extraction via `symphonia`
- **MPD protocol**: playback commands (play/pause/stop/seek), queue management (add/delete/move/shuffle), database queries (find/search/list), status/statistics, playlist management (`.m3u`, `.m3u8`, `.pls`, XSPF/ASX; `.cue` sheets expand into range-restricted virtual tracks, reported with `RealUri`), output control, stickers on songs, playlists, tags and filters
- **Audio**: gapless playback, crossfade and MixRamp transitions, ReplayGain, internet radio input with Shoutcast/Icecast (ICY) "now playing" metadata — see [Format Support](#format-support) for codec coverage and [Integrations](#integrations) for multi-room, MPRIS, and OpenSubsonic
- **Network storage**: `mount`/`unmount` shell out to the system `mount(8)` for NFS and SMB/CIFS shares (Linux and macOS), exposed under the music directory like MPD's storage plugins — no in-process NFS/SMB client

## In Progress

- Ogg Vorbis stream encoder for `httpd`/`shout`/`recorder`: no production-ready
  pure-Rust encoder exists yet, and rmpd avoids C bindings. `wav`, `pcm`,
  native pure-Rust `flac` and `opus` encoders are available today.
