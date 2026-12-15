# Scrobbling & webhooks

Three opt-in [integration plugins](../PLUGIN_ARCHITECTURE.md) (pure Rust, off by default; enable with `cargo build --release --features listenbrainz,lastfm,webhook`):

- **`listenbrainz`** — `token` (from <https://listenbrainz.org/settings/>), optional `api_url`. Sends *playing now* and listens, including MusicBrainz IDs from your tags.
- **`lastfm`** — `api_key`, `api_secret`, `session_key`; optional `api_url` (`https://libre.fm/2.0/` for libre.fm). Signed `track.updateNowPlaying` / `track.scrobble`.
- **`webhook`** — `url`, optional `events` filter, `headers`, and `secret` (adds `X-Rmpd-Signature: sha256=<HMAC-SHA256 of the body>`). POSTs `{"event", "timestamp", "payload"}` through a bounded, non-blocking queue.

A listen is submitted once a track of at least 30 s has been *actually played* for `min(duration/2, 4 min)`; paused time and seeks don't count. Listens that can't be delivered are kept in a JSONL queue under the state directory and retried with exponential backoff (cap: `max_queue`, default 10000). `scrobble_streams = true` also scrobbles radio streams from their ICY `Artist - Title`.

To get a Last.fm `session_key` (web auth flow): create an API account at <https://www.last.fm/api/account/create>; open `https://ws.audioscrobbler.com/2.0/?method=auth.getToken&api_key=KEY&format=json` to get a `TOKEN`; authorise it at `https://www.last.fm/api/auth/?api_key=KEY&token=TOKEN`; compute `SIG` with `echo -n 'api_keyKEYmethodauth.getSessiontokenTOKENSECRET' | md5sum` and open `https://ws.audioscrobbler.com/2.0/?method=auth.getSession&api_key=KEY&token=TOKEN&api_sig=SIG&format=json`. The returned `session.key` does not expire. Secrets are never logged.
