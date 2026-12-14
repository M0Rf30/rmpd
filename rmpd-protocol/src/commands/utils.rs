// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared utility functions and constants for command handlers

use crate::response::ResponseBuilder;

/// MPD protocol error codes (ACK error types)
/// Reference: <https://mpd.readthedocs.io/en/latest/protocol.html#ack-errors>
pub const ACK_ERROR_ARG: i32 = 2;
pub const ACK_ERROR_PASSWORD: i32 = 3;
pub const ACK_ERROR_PERMISSION: i32 = 4;
pub const ACK_ERROR_UNKNOWN: i32 = 5;
pub const ACK_ERROR_NO_EXIST: i32 = 50;
pub const ACK_ERROR_SYS: i32 = 52;
pub const ACK_ERROR_PLAYER_SYNC: i32 = 55;
pub const ACK_ERROR_EXIST: i32 = 56;
/// MPD's default `max_playlist_length` (mpd.conf). The effective cap is
/// `AppState::max_playlist_length`, which this seeds.
pub const DEFAULT_MAX_QUEUE_LEN: u32 = 16384;
pub const ACK_ERROR_PLAYLIST_MAX: i32 = 51;

/// Wrap an operation failure as an `ACK_ERROR_SYS` response, using the
/// common `"Error: {e}"` wording repeated at dozens of call sites. Sites
/// with a more specific message keep their own `ResponseBuilder::error`
/// call instead of normalizing through this helper.
pub fn sys_error(command: &str, e: impl std::fmt::Display) -> String {
    ResponseBuilder::error(ACK_ERROR_SYS, 0, command, &format!("Error: {e}"))
}

/// Wrap a `spawn_blocking` join failure (the blocking task panicked or was
/// cancelled) as an `ACK_ERROR_SYS` "internal error" response — the common
/// shape used at every plain join-error site.
pub fn internal_error(command: &str) -> String {
    ResponseBuilder::error(ACK_ERROR_SYS, 0, command, "internal error")
}

/// Borrow a pooled database connection, returning an error response string on
/// failure. Reuses connections from the shared pool instead of opening a fresh
/// SQLite connection (and re-running schema init) on every command.
pub fn open_db(
    state: &crate::state::AppState,
    command: &str,
) -> Result<rmpd_library::Database, String> {
    let pool = state.db_pool.as_ref().ok_or_else(|| {
        ResponseBuilder::error(ACK_ERROR_SYS, 0, command, "database not configured")
    })?;
    rmpd_library::Database::from_pool(pool)
        .map(|db| db.with_hide_playlist_targets(state.hide_playlist_targets))
        .map_err(|e| {
            ResponseBuilder::error(ACK_ERROR_SYS, 0, command, &format!("database error: {e}"))
        })
}

pub use rmpd_core::time::format_iso8601 as format_iso8601_timestamp;

/// Build a `FilterExpression` from a command's parsed argument list,
/// detecting whether it's a single modern `(...)` expression token (per
/// `parser::parse_find_search_filters`'s convention: `[(expr, "")]`) or
/// legacy `TAG VALUE [TAG VALUE ...]` pairs — mirroring the dispatch
/// `SongFilter::Parse` itself does on `args.front()[0] == '('`.
///
/// `fold_case`: `true` for `search`-family commands (case-insensitive),
/// `false` for `find`-family commands (case-sensitive).
pub fn parse_filter_args(
    filters: &[(String, String)],
    fold_case: bool,
) -> rmpd_core::error::Result<rmpd_core::filter::FilterExpression> {
    if filters.len() == 1 && filters[0].0.starts_with('(') {
        rmpd_core::filter::FilterExpression::parse(&filters[0].0, fold_case)
    } else {
        rmpd_core::filter::FilterExpression::from_pairs(filters, fold_case)
    }
}

/// Convert a filter-expression parse error into an `ACK_ERROR_ARG` response,
/// using the raw MPD-style message text (stripping the `RmpdError` Display
/// wrapper, same convention used for `RmpdError::Library` elsewhere).
pub fn filter_parse_ack(command: &str, err: &rmpd_core::error::RmpdError) -> String {
    let msg = err.to_string();
    let msg = msg.strip_prefix("Parse error: ").unwrap_or(&msg);
    ResponseBuilder::error(ACK_ERROR_ARG, 0, command, msg)
}

/// A resolved `sort TAG` clause: either one of MPD's two synthetic sort
/// keys (`Last-Modified`, `Added`) or a real tag name (already validated
/// and lowercased).
pub enum SortKey {
    LastModified,
    Added,
    Tag(String),
}

/// Parse a `sort TAG` argument, mirroring `ParseSortTag()`: a leading `-`
/// requests descending order; `Last-Modified`/`Added` are synthetic sort
/// keys, anything else must be a known tag name. Returns `None` for an
/// unknown tag — the caller reports MPD's exact `"Unknown sort tag"` text.
pub fn parse_sort_tag(s: &str) -> Option<(SortKey, bool)> {
    let (descending, rest) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let key = if rest.eq_ignore_ascii_case("last-modified") {
        SortKey::LastModified
    } else if rest.eq_ignore_ascii_case("added") {
        SortKey::Added
    } else {
        let tag_lower = rest.to_lowercase();
        if rmpd_core::song::canonical_tag_name(&tag_lower) == "Unknown" {
            return None;
        }
        SortKey::Tag(tag_lower)
    };
    Some((key, descending))
}

/// Sort songs in place by a resolved `sort` key, reversing for descending
/// order. Only the first value of a multi-valued tag is used (matches
/// MPD's documented behaviour).
pub fn sort_songs(songs: &mut [rmpd_core::song::Song], key: &SortKey, descending: bool) {
    match key {
        SortKey::LastModified => songs.sort_by_key(|s| s.last_modified),
        SortKey::Added => songs.sort_by_key(|s| s.added_at),
        SortKey::Tag(tag) => {
            songs.sort_by(|a, b| a.tag_with_fallback(tag).cmp(&b.tag_with_fallback(tag)))
        }
    }
    if descending {
        songs.reverse();
    }
}

/// Apply a range/window filter to a slice, returning the filtered sub-slice.
pub fn apply_range<T>(items: &[T], range: Option<(u32, u32)>) -> &[T] {
    if let Some((start, end)) = range {
        let start_idx = start as usize;
        let end_idx = end.min(items.len() as u32) as usize;
        if start_idx < items.len() {
            &items[start_idx..end_idx]
        } else {
            &[]
        }
    } else {
        items
    }
}

/// `Number too large: N`, MPD's `ParseCommandArgUnsigned` overflow ACK.
pub(crate) fn number_too_large(command: &str, n: u32) -> String {
    ResponseBuilder::error(ACK_ERROR_ARG, 0, command, &format!("Number too large: {n}"))
}

/// The current song's queue position and the queue length, read together
/// (one queue lock, so `position < len` always holds) — MPD's
/// `RequireCurrentPosition` (PositionArg.cxx).
///
/// The song is found by id first: `status.current_song.position` can be stale
/// between a queue edit and the re-anchoring that follows it. Only when the id
/// is not queued is the recorded position used, and only if it still lies in
/// the queue; otherwise there is "No current song". Either way
/// `position < len` holds, so callers' `len - position - 1` cannot underflow.
pub(crate) async fn require_current_position(
    state: &crate::state::AppState,
    command: &str,
) -> Result<(u32, u32), String> {
    let current = state.status.read().await.current_song;
    let queue = state.queue.read().await;
    let len = queue.len() as u32;
    current
        .and_then(|c| {
            queue
                .get_by_id(c.id)
                .map(|item| item.position)
                .or((c.position < len).then_some(c.position))
        })
        .map(|position| (position, len))
        .ok_or_else(|| ResponseBuilder::error(ACK_ERROR_PLAYER_SYNC, 0, command, "No current song"))
}

/// Resolve an insert POSITION argument (`+N`/`-N`/absolute: `add`, `addid`,
/// `load`, `findadd`, `searchadd`, `searchaddpl`) into an absolute queue
/// index, mirroring MPD's `ParseInsertPosition` (PositionArg.cxx). The error
/// is a ready-made ACK response.
pub async fn resolve_insert_position(
    state: &crate::state::AppState,
    spec: crate::parser::InsertPosition,
    command: &str,
) -> Result<u32, String> {
    use crate::parser::InsertPosition;

    match spec {
        InsertPosition::Absolute(n) => {
            let queue_len = state.queue.read().await.len() as u32;
            if n > queue_len {
                return Err(number_too_large(command, n));
            }
            Ok(n)
        }
        InsertPosition::After(n) => {
            let (current, queue_len) = require_current_position(state, command).await?;
            // `current < queue_len` by construction.
            if n > queue_len - current - 1 {
                return Err(number_too_large(command, n));
            }
            Ok(current + 1 + n)
        }
        InsertPosition::Before(n) => {
            let (current, _) = require_current_position(state, command).await?;
            if n > current {
                return Err(number_too_large(command, n));
            }
            Ok(current - n)
        }
    }
}

/// Resolve the optional `position` argument of the add family; `None` means
/// "append" and passes through unchanged.
pub async fn resolve_add_position(
    state: &crate::state::AppState,
    spec: Option<crate::parser::InsertPosition>,
    command: &str,
) -> Result<Option<u32>, String> {
    match spec {
        Some(spec) => resolve_insert_position(state, spec, command)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Move the half-open range `[start, end)` to destination `to` (already
/// resolved, absolute, and bounds-checked against `queue_len - (end -
/// start)`) by repeatedly moving individual items — mirrors MPD's
/// `Queue::MoveRange`. `to` is the range's final absolute start position
/// in the *resulting* queue (i.e. the moved block ends up occupying
/// `[to, to + range_size)`), not an index into the post-removal array.
/// Returns `false` if a move failed (shouldn't happen for validated inputs).
pub(crate) fn move_range_in_queue(
    queue: &mut rmpd_core::queue::Queue,
    start: u32,
    end: u32,
    to: u32,
) -> bool {
    let range_size = end - start;
    if to <= start {
        // Each move removes the item now sitting at `start + i` (the next
        // not-yet-moved member of the range — items already moved out no
        // longer occupy `start`) and reinserts it at `to + i`.
        for i in 0..range_size {
            if !queue.move_item(start + i, to + i) {
                return false;
            }
        }
    } else {
        // Moving forward: repeatedly pop the item still at `start` (every
        // prior pop shifts the next range member down into `start`) and
        // reinsert it at the block's final last slot, `to + range_size -
        // 1`; later reinsertions push earlier ones back to keep the whole
        // block landing at `[to, to + range_size)` in order.
        let target = to + range_size - 1;
        for _ in 0..range_size {
            if !queue.move_item(start, target) {
                return false;
            }
        }
    }
    true
}

/// Append `songs` to the queue, moving the new block to `position` when that
/// is before the queue's prior end. Mirrors MPD's `handle_match_add`
/// (`AddFromDatabase` followed by `Partition::MoveRange`). `position` beyond
/// the queue's prior length is rejected with MPD's `"Bad song index"`
/// instead of silently clamping.
///
/// Everything — the length checks, the append and the move — happens under
/// one queue write lock, so concurrent adds can neither push the queue past
/// `max_playlist_length` nor displace the block between append and move.
pub async fn add_songs_at_position(
    state: &crate::state::AppState,
    songs: Vec<rmpd_core::song::Song>,
    position: Option<u32>,
    command: &str,
) -> Result<(), String> {
    {
        let mut queue = state.queue.write().await;
        let start = queue.len() as u32;
        if position.is_some_and(|pos| pos > start) {
            return Err(ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                command,
                "Bad song index",
            ));
        }
        if songs.is_empty() {
            return Ok(());
        }
        if start as usize + songs.len() > state.max_playlist_length as usize {
            return Err(ResponseBuilder::error(
                ACK_ERROR_PLAYLIST_MAX,
                0,
                command,
                "playlist is at the max size",
            ));
        }
        for song in songs {
            queue.add(song);
        }
        let end = queue.len() as u32;
        if let Some(pos) = position
            && pos < start
        {
            // Best-effort like MPD's `catch (...) { /* ignore */ }`; the
            // validated range cannot fail.
            move_range_in_queue(&mut queue, start, end, pos);
        }
    }
    crate::helpers::update_playlist_version(state).await;
    Ok(())
}

/// Insert `song` into the queue at `position`, rejecting an out-of-range
/// position instead of letting `Queue::add_at` silently clamp it to an
/// append. Real MPD replies `Bad song index` when `position > queue length`;
/// `position == queue length` (append) and `None` (append) still succeed.
/// The length check and the insert share one write-lock acquisition so a
/// concurrent `add`/`addid` can't race between "check" and "act".
pub async fn add_at_checked(
    state: &crate::state::AppState,
    song: rmpd_core::song::Song,
    position: Option<u32>,
    command: &str,
) -> Result<u32, String> {
    let mut queue = state.queue.write().await;
    if queue.len() as u32 >= state.max_playlist_length {
        return Err(ResponseBuilder::error(
            ACK_ERROR_PLAYLIST_MAX,
            0,
            command,
            "playlist is at the max size",
        ));
    }
    if let Some(pos) = position
        && pos as usize > queue.len()
    {
        return Err(ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            command,
            "Bad song index",
        ));
    }
    Ok(queue.add_at(song, position))
}

/// Append the queue-item priority to the response (Prio, only if non-zero).
/// Range is emitted by `ResponseBuilder::song()` itself, positioned right
/// after the `file` field per MPD's SongPrint.cxx.
pub fn add_queue_item_metadata(
    resp: &mut crate::response::ResponseBuilder,
    item: &rmpd_core::queue::QueueItem,
) {
    if item.priority > 0 {
        resp.field("Prio", item.priority);
    }
}

/// Update next_song in status based on the current position in the queue.
pub fn update_next_song(
    status: &mut rmpd_core::state::PlayerStatus,
    queue: &rmpd_core::queue::Queue,
    current_pos: u32,
) {
    status.next_song =
        queue
            .get(current_pos + 1)
            .map(|next_item| rmpd_core::state::QueuePosition {
                position: current_pos + 1,
                id: next_item.id,
            });
}

/// Prepare a song for playback by resolving its path.
///
/// When `song.path` is a mount-style virtual path owned by a live music source
/// (e.g. `alarm-music/Artist/Album/<id>.flac`), the path is resolved to a
/// directly-playable `http(s)://` stream URL via the source registry. All other
/// paths (local files or plain `http(s)://` radio streams) are left unchanged.
///
/// Returns a `PlaybackSong` with the resolved path and an optional playback
/// range (CUE virtual tracks / `rangeid`).  Errors when the owning source
/// cannot resolve the URI (unreachable server, unknown id).
pub async fn prepare_song_for_playback(
    song: &rmpd_core::song::Song,
    music_dir: Option<&str>,
    range: Option<(f64, f64)>,
    sources: &std::sync::Arc<rmpd_source::SourceRegistry>,
) -> Result<rmpd_core::playback::PlaybackSong, rmpd_source::SourceError> {
    use std::sync::Arc;
    let path = song.path.as_str();
    // Mount-style source paths (e.g. `alarm-music/Artist/Album/id.flac`) are
    // owned by a live source and resolve to a real `http(s)://` stream URL.
    // Everything else — local relative/absolute paths and plain radio URIs —
    // passes through `resolve_path` unchanged.
    let resolved_path: String = if sources.owns_path(path) {
        // Spawn the resolution onto a Tokio task so the non-Sync async_trait
        // future does not poison the outer future with a non-Sync bound
        // (required by the MPRIS interface).
        let sources = sources.clone();
        let path = path.to_owned();
        tokio::spawn(async move { sources.resolve_stream_uri(&path).await })
            .await
            .map_err(|e| {
                rmpd_source::SourceError::Protocol(format!("resolve task panicked: {e}"))
            })?? // JoinError then SourceError
    } else if song.range.is_some() && !rmpd_core::path::is_uri(path) {
        // Embedded-cue virtual track (`rmpd_library::embedded_cue`): `path`
        // is a synthetic `<container>/trackNNNN` child that has no file of
        // its own on disk. Resolve against the real container file (its own
        // parent path) instead; `range` alone restricts playback to this
        // track's slice of it.
        let container = song.path.parent().map(|p| p.as_str()).unwrap_or(path);
        resolve_path(container, music_dir)
    } else {
        resolve_path(path, music_dir)
    };
    Ok(rmpd_core::playback::PlaybackSong {
        song: Arc::new(song.clone()),
        resolved_path: resolved_path.into(),
        range,
    })
}

pub use rmpd_core::path::resolve_path;
