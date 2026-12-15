# Internet radio

`http://` and `https://` URLs play as radio streams with Shoutcast/Icecast
(ICY) "now playing" titles. Playlist URLs — `.pls`, `.m3u`/`.m3u8`, `.asx`,
`.xspf`, or anything served with a matching `Content-Type` — are fetched (1 MiB
cap), unwrapped, and their entries tried in order until one opens (nesting is
limited to 3 levels). HLS (adaptive) playlists play natively: a master playlist
is reduced to one variant (audio-only preferred, capped by `hls_max_bandwidth`
when set), live playlists are reloaded at their target duration, and segments
may be ADTS-AAC, MP3, fragmented MP4 or MPEG-TS (the audio stream is extracted
in pure Rust); `AES-128` encrypted playlists are decrypted, `SAMPLE-AES` is
rejected with a clear error.

```toml
[stream]
timeout_ms = 5000                                  # connect / per-read timeout
hls_max_bandwidth = 128000                         # optional HLS ceiling, bits/s
metadata_blacklist = ["*://ads.example.com/*"]     # fnmatch globs: ignore ICY titles

[stream.proxy]                                     # optional HTTP proxy
url = "http://proxy.example.com:3128"
username = "alice"                                 # optional
password = "s3cr3t"                                # optional
```
