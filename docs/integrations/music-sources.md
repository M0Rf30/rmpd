# Music sources

## OpenSubsonic Music Sources

rmpd can aggregate a remote [OpenSubsonic](https://opensubsonic.netlify.app/)
server (Navidrome, Airsonic, gonic, …) into its library as a *music source*.
The remote catalog is synced into the database at startup and on `update`, and
tracks stream on demand through the same HTTP path used for internet radio — so
any MPD client browses and plays them like local files (under mount-style paths
such as `home/Artist/Album/<id>.flac`, where the source name is the mount point).

Build with the `subsonic` feature, then add one or more `[[source]]` blocks:

```bash
cargo build --release --features subsonic
```

```toml
[[source]]
name = "home"                      # becomes the mount point (top-level directory)
type = "subsonic"
enabled = true
url = "https://music.example.com"
username = "alice"
password = "secret"                # or use `api_key = "..."` instead
# max_bitrate = 320                 # optional server-side transcode cap (kbps)
# format = "mp3"                    # optional transcode target ("raw" = no transcode)
# layout = "folders"                # "tags" (default) or "folders", see below
```

**Browse layout.** `layout` picks how the source's tree under its mount point
is built:

- `"tags"` (default) — a virtual `home/<Artist>/<Album>/<id>.<ext>` tree built
  from the server's ID3 tags (`getAlbumList2` / `getAlbum`).
- `"folders"` — mirrors the server's own directory hierarchy, like a
  filesystem (e.g. `home/Electronic/Bill Laswell/Deuce Avenue/<id>.flac`), and
  the Artist/Album tree is *not* created. It uses the Subsonic folder API
  (`getIndexes` + `getMusicDirectory`, one request per directory), so it works
  with servers that organise music by folder, such as gonic, and does not
  depend on the optional per-track `path` field. Servers that only emulate
  folders from tags (Navidrome currently answers these calls with its
  artist/album tree) just show that tree.

In both layouts the leaf is `<id>.<ext>`, never the real file name: the id
must round-trip through the path for streaming and cover art. Tracks keep
their full tags, so tag queries (`find`, `search`, `list artist`, …) work the
same whichever layout you pick. Only one tree is exposed per source (each
track is one database row with one path); to get both, declare the server
twice with different `name` and `layout`. Changing `layout` (or renaming
folders on the server) takes effect on the next `update`, which replaces the
source's rows and drops the directories the old tree left behind. Per-path
data such as stickers does not carry over to the new paths.

Credentials are never written to logs. An unreachable server is skipped at
startup without aborting (previously-synced tracks remain browsable).

## Jellyfin, Podcast & Radio Sources

Three more pure-Rust (reqwest/rustls, no C libraries) music sources, each behind
its own Cargo feature: `jellyfin`, `podcast` and `radio` (which also provides
`somafm`). Enable them with e.g. `cargo build --release --features jellyfin,podcast,radio`.

- **`jellyfin`** — like Subsonic: the catalog is synced into the database.
  Authenticates with `username`/`password` (`/Users/AuthenticateByName`) or an
  `api_key` (+ `user_id`); `max_bitrate`/`format` request `/Audio/{id}/universal`
  transcoding, otherwise the original file streams. Cover art and server-side
  playlists are supported.
- **`podcast`** — on-demand: `feeds` lists RSS URLs and/or OPML files; each
  podcast is a directory of episodes (newest first, `max_episodes`), with
  `itunes:image` cover art. Feeds are cached for `cache_ttl` seconds.
- **`radio`** — on-demand [Radio-Browser](https://www.radio-browser.info/)
  tree (favourites from `stations`, top voted/clicked, by country, by tag) plus
  `search`; **`somafm`** lists SomaFM channels. Entries are live streams.

```toml
[[source]]
name = "podcasts"
type = "podcast"
feeds = ["https://example.com/feed.xml", "~/subscriptions.opml"]

[[source]]
name = "radio"
type = "radio"
```

See `rmpd.toml` for every setting.

## Library queries on on-demand sources

On-demand sources are never in the database, so `list`, `find` and `search`
ask them separately. A source takes part by implementing two default-bodied
methods of `MusicSource`; none of the bundled sources does yet.

- `tag_entries(tag, groups)` answers an unfiltered `list TAG`, grouped or
  not. Each entry is one value of the tag, plus that value's group tags, such
  as an album's `albumartist` and `date`.
- `find_songs(filter)` answers the filtered queries: `list TAG FILTER`,
  `find`, `search`, `findadd`, `searchadd`, `searchaddpl`, `count`,
  `searchcount` and the plugin host's search. rmpd applies the filter to the
  returned songs again, so a source may return more songs than match.

The database and the sources are queried concurrently. Source results follow
the database's, then `sort` and `window` apply. A source that fails, or takes
longer than 10 seconds, is logged and left out; the command still succeeds.

`searchplaylist` and an unfiltered `count group TAG` cover database songs
only.
