# Installation and first run

## Prerequisites

Rust 1.85+ (edition 2024) and a C compiler (SQLite is compiled from source).

**System dependencies:**

```bash
# Ubuntu/Debian
sudo apt-get install libasound2-dev pkg-config

# macOS
brew install pkg-config
```

Fingerprinting (`getfingerprint`) uses the pure-Rust [chromaprint-next](https://github.com/attilagyorffy/chromaprint-next); no C library or `cmake`.

## Build

```bash
cargo build --release
```

## Run

```bash
./target/release/rmpd -b 127.0.0.1 -p 6600 -o general.music_directory=~/Music
```

## Try it

```bash
# Check status
mpc status

# Update library
mpc update

# Add and play music
mpc add /
mpc play

# Play internet radio (any HTTP/HTTPS stream URL)
mpc add https://stream.example/radio.mp3
mpc play
mpc current   # shows the live ICY "now playing" title for streams
```
