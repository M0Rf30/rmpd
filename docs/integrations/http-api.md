# HTTP / WebSocket API

Opt-in integration (`--features http-api`, pure Rust on axum) exposing a Mopidy-compatible JSON-RPC 2.0 API so Mopidy web clients and scripts can drive rmpd. Settings: `bind` (default `127.0.0.1:6680`), `allowed_origins`, `static_dir` (serves a web client at `/`), `token` (optional bearer auth for the API).

- `POST /rmpd/rpc` (alias `/mopidy/rpc`): `core.playback.{play,pause,resume,stop,next,previous,seek,get_state,get_time_position,get_current_track,get_current_tl_track}`, `core.mixer.{get_volume,set_volume}`, `core.tracklist.{get_length,get_tl_tracks,get_tracks,add,clear,index,get_/set_random,repeat,single}`, `core.library.{browse,search}`, `core.history.{get_history,get_length}`, `core.describe`. `core.history.get_history` returns `[[timestamp_ms, Ref], ...]` for the most recently started songs, newest first (see `history_length`).
- `GET /rmpd/ws` (alias `/mopidy/ws`): the same JSON-RPC over WebSocket, plus pushed events: `track_playback_started/paused/resumed/ended`, `playback_state_changed`, `volume_changed`, `tracklist_changed`, `options_changed`, `seeked`, `stream_title_changed`.

```sh
curl -s localhost:6680/rmpd/rpc -d '{"jsonrpc":"2.0","id":1,"method":"core.playback.get_state"}'
```
