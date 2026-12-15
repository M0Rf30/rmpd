# Multi-room, HTTP streaming & Snapcast

rmpd plays to **all enabled outputs simultaneously**, so local audio and a
network stream can run at once. Two routes to networked/multi-room playback:

- **HTTP streaming** — enable a `type = "httpd"` output (default port 8000) and
  point any browser, phone, or another MPD/VLC client at `http://<host>:8000`.
  No extra daemon (`encoder = "wav"` or `"pcm"`). The same
  output also serves Shoutcast/Icecast clients (`ICY 200 OK` greeting plus
  interleaved `StreamTitle` metadata).
- **Snapcast (synchronized)** — enable a `type = "fifo"` output writing to
  `/tmp/snapfifo` and run an external [Snapcast](https://github.com/badaix/snapcast)
  `snapserver` reading that FIFO for sample-accurate multi-room sync.
- **Encoders** — `httpd`, `recorder` and `shout` outputs take an `encoder`
  setting from the compile-time encoder registry: `wav` (default), `pcm`,
  `flac` (pure Rust, streamable native FLAC; tune with `compression = 0..8`),
  or `opus` (pure Rust Ogg Opus, `audio/ogg`; `bitrate` in kbps, default 128,
  `complexity` 0..10, default 9, `vbr = "vbr" | "cvbr" | "cbr"`). Opus runs at
  48 kHz: other rates are resampled and multichannel input is folded to
  stereo. Use `opus` for Icecast/`shout` when bandwidth matters.
- **Icecast source (`shout`)** — a `type = "shout"` output pushes the encoded
  stream to an Icecast2 server over an HTTP `PUT` source connection
  (`host`, `port`, `mount`, `user` = `source`, `password`, `name`, `genre`,
  `description`, `public`, `encoder`) and updates the title via
  `/admin/metadata` on every song change. Plain HTTP only (no TLS); the
  default `flac` encoder needs a server/mount that accepts `audio/flac`;
  `encoder = "opus"` publishes an Ogg Opus mount (`audio/ogg`) at a fraction of
  the bandwidth.
