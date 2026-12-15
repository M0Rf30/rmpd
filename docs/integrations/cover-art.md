# Cover art providers

`albumart` serves a `cover.*` file next to the song and `readpicture` the
embedded picture. When a song has neither, rmpd can ask online
[artwork plugins](../PLUGIN_ARCHITECTURE.md) (pure Rust, off by default;
enable with `cargo build --release --features coverart`). `coverartarchive`
fetches `https://coverartarchive.org/release/<MUSICBRAINZ_ALBUMID>/front-500`;
with `lookup = true` it also finds songs lacking that tag through a MusicBrainz
search on album artist + album (limited to one request per second, with a
descriptive `User-Agent`). Results are cached per album in the database — hits
permanently, "no art" for 7 days, transient failures for 10 minutes.

```toml
[[artwork]]
name = "caa"
type = "coverartarchive"
lookup = true                  # MusicBrainz search when MUSICBRAINZ_ALBUMID is missing
size = "500"                   # 250, 500, 1200 or "original"
contact = "you@example.org"    # added to the User-Agent
```
