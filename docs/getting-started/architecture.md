# Architecture

```
rmpd/
├── rmpd/            # CLI entry point / main binary
├── rmpd-core/       # Config, error, event bus, queue, song/tag, state — shared by every crate
├── rmpd-macros/     # #[derive(CommandMetadata)] proc macro for MPD command dispatch
├── rmpd-protocol/   # MPD wire protocol: parser, command dispatch, connection/server, MPRIS
├── rmpd-player/     # Audio engine: symphonia decoding, DSD/DoP, outputs, resampling
├── rmpd-library/    # Filesystem scanner, SQLite database, tag/artwork extraction, search
├── rmpd-plugin/     # Cross-cutting plugin SPI (currently the MusicSource trait)
├── rmpd-integrations/ # MPRIS, mDNS, scrobblers, webhook, HTTP/WebSocket API, cover-art providers
├── rmpd-source/     # Music-source registry + backends (filesystem, OpenSubsonic, Jellyfin, podcast, radio)
└── rmpd-stream/     # HTTP(S) streaming input source for internet radio (ICY metadata)
```

## C dependencies

Decoding, encoding, resampling and tag reading are pure Rust. On Linux, C is still used for ALSA, SQLite (compiled in), TLS cryptography (AWS-LC) and, with the `pipewire` feature, libpipewire.
