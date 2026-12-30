<p align="center">
  <img src="assets/rmpd-logo.png" alt="rmpd — music player daemon" width="420">
</p>

<h1 align="center">rmpd</h1>

<p align="center">
  <b>A music server in Rust that speaks the MPD protocol.</b><br>
  Works with any MPD client. Decoders are pure Rust, outputs, sources and integrations are compile-time plugins.
</p>

<p align="center">
  <a href="https://github.com/M0Rf30/rmpd/actions/workflows/ci.yml"><img src="https://github.com/M0Rf30/rmpd/workflows/CI/badge.svg" alt="CI"></a>
  <a href="https://github.com/M0Rf30/rmpd/actions/workflows/security.yml"><img src="https://github.com/M0Rf30/rmpd/workflows/Security%20Audit/badge.svg" alt="Security Audit"></a>
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License"></a>
  <a href="https://github.com/M0Rf30/rmpd/releases/latest"><img src="https://img.shields.io/github/v/release/M0Rf30/rmpd" alt="Latest release"></a>
  <a href="https://ko-fi.com/W7W61U8IUL"><img src="https://img.shields.io/badge/Ko--fi-Support%20Me-ff5e5b?logo=ko-fi&logoColor=white" alt="Ko-fi"></a>
</p>

<p align="center">
  <a href="#quickstart">Quickstart</a> ·
  <a href="#features">Features</a> ·
  <a href="#relation-to-mpd">Relation to MPD</a> ·
  <a href="docs/usage/formats.md">Formats</a> ·
  <a href="docs/configuration/overview.md">Configuration</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="CI.md">Contributing</a>
</p>

**rmpd** is a Music Player Daemon (MPD) protocol server written in Rust, with a compile-time plugin architecture. Audio decoding, including APE and WavPack, uses pure-Rust decoders with no C audio libraries.

## Relation to MPD

rmpd is an independent implementation of the [MPD](https://www.musicpd.org/) protocol, not a fork. The aim is to build on MPD, not to turn it into something else.

- **Compatibility comes first.** Any MPD client should work unchanged. If rmpd behaves differently from MPD and the difference isn't documented, it's a bug: please [report it](https://github.com/M0Rf30/rmpd/issues).
- **Extras stay outside the protocol.** rmpd adds no commands of its own. Some extras are inspired by [Mopidy](https://mopidy.com/): Subsonic, Jellyfin, podcasts and radio appear in the library next to local files, and an optional [HTTP API](docs/integrations/http-api.md) speaks a subset of Mopidy's JSON-RPC. These are [build options](docs/getting-started/cargo-features.md), off by default.
- **Rust wherever practical.** Decoding, encoding, resampling and tag reading are pure Rust, with no FFmpeg or C codec libraries. On Linux, C is still used for system audio (ALSA, optional PipeWire), SQLite and TLS cryptography.

Known differences from MPD:

- The configuration is TOML. `mpd.conf` is not read, but its keys get a hint pointing to the rmpd equivalent.
- Partitions group outputs; they all share one queue and player.
- A FLAC file with an embedded cue sheet appears as a folder of tracks. Set `embedded_cue_as_directory = false` under `[playlist]` for MPD's behaviour.

## Features

- 🎵 **MPD protocol** — works with any MPD client ([status](docs/usage/status.md))
- 🔌 **Extensible** — compile-time registries for outputs, decoders, music sources ([plugin architecture](docs/PLUGIN_ARCHITECTURE.md))
- 🎧 **Audio** — DSD (DoP + PCM fallback), ReplayGain, gapless playback, crossfade ([formats](docs/usage/formats.md), [volume & filters](docs/configuration/audio.md))
- 🎼 **Formats** — FLAC, MP3, Vorbis, Opus, WAV, AAC, ALAC, APE, WavPack, DSD and more ([format support](docs/usage/formats.md))
- 🏠 **Multi-room** — HTTP streaming, Icecast, Snapcast ([multi-room](docs/integrations/multi-room.md))
- 🖥️ **Desktop** — MPRIS and mDNS ([MPRIS & mDNS](docs/integrations/desktop.md))
- ⚙️ **systemd** — `Type=notify` and socket activation ([systemd](docs/integrations/systemd.md))
- 🌐 **Remote libraries** — OpenSubsonic, Jellyfin, podcasts, radio ([music sources](docs/integrations/music-sources.md))
- 📻 **Internet radio** — ICY titles, playlists, HLS ([internet radio](docs/integrations/internet-radio.md))
- 🔭 **Scrobbling, webhooks and an HTTP/WebSocket API** — opt-in ([scrobbling](docs/integrations/scrobbling-webhooks.md), [HTTP API](docs/integrations/http-api.md))

## Quickstart

Needs Rust 1.85+ (edition 2024), a C compiler and, on Debian/Ubuntu, `libasound2-dev pkg-config` (macOS: `pkg-config`).

```bash
cargo build --release
./target/release/rmpd -b 127.0.0.1 -p 6600 -o general.music_directory=~/Music

mpc update          # scan the library
mpc add /
mpc play
```

rmpd needs no config file: on first start it writes a commented starter config to `~/.config/rmpd/rmpd.toml` (Linux) and logs the path.

More: [installation and first run](docs/getting-started/installation.md), [Cargo features](docs/getting-started/cargo-features.md), [configuration](docs/configuration/overview.md), [command line](docs/configuration/command-line.md), [annotated `rmpd.toml`](rmpd.toml).

## Documentation

| Section | Contents |
|---|---|
| [Getting started](docs/getting-started/installation.md) | Prerequisites, build, run, [Cargo features](docs/getting-started/cargo-features.md), [architecture](docs/getting-started/architecture.md) |
| [Usage](docs/usage/formats.md) | [Format support](docs/usage/formats.md) (DSD/DoP), [status](docs/usage/status.md) |
| [Configuration](docs/configuration/overview.md) | Search order, keys, diagnostics, [command line and logging](docs/configuration/command-line.md), [volume, mixers and DSP filters](docs/configuration/audio.md) |
| [Integrations](docs/integrations/desktop.md) | [MPRIS & mDNS](docs/integrations/desktop.md), [scrobbling & webhooks](docs/integrations/scrobbling-webhooks.md), [HTTP/WebSocket API](docs/integrations/http-api.md), [systemd](docs/integrations/systemd.md) |
| [Sources and streaming](docs/integrations/music-sources.md) | [Music sources](docs/integrations/music-sources.md), [internet radio](docs/integrations/internet-radio.md), [cover art](docs/integrations/cover-art.md), [multi-room](docs/integrations/multi-room.md) |
| [Plugin architecture](docs/PLUGIN_ARCHITECTURE.md) | Compile-time plugin registries and how to add a plugin |
| [Development](docs/development/contributing.md) | Tests, linting, CI/CD ([CI.md](CI.md)) |

The full index is in [docs/README.md](docs/README.md).

## Contributing, security, license

- Contributing: fork, branch, make your change with tests, run `cargo fmt` and `cargo clippy`, open a pull request ([development guide](docs/development/contributing.md), [CI.md](CI.md))
- Issues: <https://github.com/M0Rf30/rmpd/issues>
- Support the project on [Ko-fi](https://ko-fi.com/W7W61U8IUL)
- License: [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option

Inspired by [MPD](https://www.musicpd.org/); built on [Symphonia](https://github.com/pdeljanov/Symphonia) and [cpal](https://github.com/RustAudio/cpal).
