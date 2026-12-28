# Cargo features

All off by default; on by default: `mpris` and `mdns` (`rmpd-integrations`) and `fingerprint` (`rmpd-library`/`rmpd-protocol`: `getfingerprint` via pure-Rust chromaprint-next; drop with `--no-default-features`).

| Feature | Enables |
|---|---|
| `pipewire` | native PipeWire backend, including hardware volume (needs clang/bindgen and libpipewire >= 0.3.33) |
| `alsa-mixer` | hardware volume (`mixer_type = "hardware"`) for ALSA outputs |
| `subsonic`, `jellyfin`, `podcast`, `radio` | music sources |
| `listenbrainz`, `lastfm`, `webhook` | scrobbling / webhooks |
| `http-api` | Mopidy-compatible JSON-RPC/WebSocket API |
| `coverart` | online cover-art providers |

`rmpd-player` additionally has `asio` and `jack` (cpal backends). `rmpd deps` lists what a build contains.
