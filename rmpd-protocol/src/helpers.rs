// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared `pub(crate)` helpers for protocol command handlers.

use crate::commands::utils::{
    ACK_ERROR_ARG, ACK_ERROR_SYS, SortKey, filter_parse_ack, internal_error, open_db,
    parse_filter_args, parse_sort_tag,
};
use crate::response::ResponseBuilder;
use crate::state::AppState;
use rmpd_core::event::Event;
use rmpd_core::filter::FilterExpression;
use rmpd_core::song::{AudioFormat, Song};
use rmpd_core::state::PlayerState;

/// Bump the queue (playlist) version and length, then notify the `playlist`
/// idle subsystem so event-driven clients (rmpc, ncmpcpp, …) refetch the queue
/// after it changes. Acquires a write lock on `state.status` and a read lock on
/// `state.queue`.
pub(crate) async fn update_playlist_version(state: &AppState) {
    {
        let mut status = state.status.write().await;
        let queue = state.queue.read().await;
        // Track the queue's own version: per-item versions (`plchanges`) are
        // stamped on that scale.
        status.playlist_version = queue.version();
        status.playlist_length = queue.len() as u32;
    }
    // Keep the current song anchored on the same queue item through the edit.
    crate::queue_playback::sync_current_with_queue(state).await;
    state.event_bus.emit(Event::QueueChanged);
}

pub(crate) fn is_known_uri_scheme(scheme: &str) -> bool {
    // Every scheme an input plugin opens (`slsk`, ...) is accepted, besides MPD's list.
    rmpd_stream::input_for_scheme(scheme).is_some()
        || matches!(
            scheme,
            "http"
                | "https"
                | "ftp"
                | "ftps"
                | "rtsp"
                | "rtsps"
                | "rtmp"
                | "rtmpe"
                | "rtmps"
                | "rtmpt"
                | "rtmpte"
                | "rtmpts"
                | "rtp"
                | "mms"
                | "mmsh"
                | "mmst"
                | "mmsu"
                | "hls+http"
                | "hls+https"
                | "nfs"
                | "smb"
                | "scp"
                | "sftp"
                | "srtp"
                | "gopher"
                | "alsa"
                | "cdda"
                | "file"
        )
}

/// `true` for a `<scheme>://` network stream URI with a known non-`file`
/// scheme (what `add` queues as a synthetic stream song).
pub(crate) fn is_stream_uri(uri: &str) -> bool {
    uri.split_once("://")
        .is_some_and(|(scheme, _)| scheme != "file" && is_known_uri_scheme(scheme))
}

pub(crate) fn create_stream_song(uri: &str) -> Song {
    Song {
        id: 0,
        path: camino::Utf8PathBuf::from(uri),
        duration: None,
        sample_rate: None,
        channels: None,
        bits_per_sample: None,
        bitrate: None,
        replay_gain_track_gain: None,
        replay_gain_track_peak: None,
        replay_gain_album_gain: None,
        replay_gain_album_peak: None,
        added_at: 0,
        last_modified: 0,
        range: None,
        tags: vec![],
    }
}

/// Sets `status.state` and emits `PlayerStateChanged`. Call-sites needing
/// additional status mutations (e.g. clearing `current_song`) do so separately.
pub(crate) async fn update_player_state(state: &AppState, new_state: PlayerState) {
    state.status.write().await.state = new_state;
    state.event_bus.emit(Event::PlayerStateChanged(new_state));
}

pub(crate) fn extract_audio_format(song: &Song) -> Option<AudioFormat> {
    match (song.sample_rate, song.channels, song.bits_per_sample) {
        (Some(sr), Some(ch), Some(bps)) => Some(AudioFormat {
            sample_rate: sr,
            channels: ch,
            bits_per_sample: bps as u8,
        }),
        _ => None,
    }
}

/// `case_sensitive=true` → `find`-family semantics (case-sensitive equality
/// by default), `false` → `search`-family (case-insensitive substring by
/// default). Accepts both the modern `(...)` expression syntax and the
/// legacy `TAG VALUE [TAG VALUE ...]` pair syntax; see
/// [`rmpd_core::filter::FilterExpression`] for the shared grammar.
pub(crate) fn resolve_filters(
    db: &rmpd_library::Database,
    filters: &[(String, String)],
    command: &str,
    case_sensitive: bool,
) -> Result<Vec<Song>, String> {
    let expr =
        parse_filter_args(filters, !case_sensitive).map_err(|e| filter_parse_ack(command, &e))?;
    db.find_songs_filter(&expr).map_err(|e| {
        ResponseBuilder::error(ACK_ERROR_SYS, 0, command, &format!("query error: {e}"))
    })
}

/// The database songs matching `expr`, then the matching songs of the
/// on-demand sources, queried concurrently. Errors are ACK responses for
/// `cmd`.
pub(crate) async fn find_songs(
    state: &AppState,
    expr: FilterExpression,
    cmd: &'static str,
) -> Result<Vec<Song>, String> {
    let filter = if state.sources.has_on_demand() {
        Some(expr.compile().map_err(|e| filter_parse_ack(cmd, &e))?)
    } else {
        None
    };
    let db_state = state.clone();
    let database = tokio::task::spawn_blocking(move || {
        open_db(&db_state, cmd)?
            .find_songs_filter(&expr)
            .map_err(|e| {
                ResponseBuilder::error(ACK_ERROR_SYS, 0, cmd, &format!("query error: {e}"))
            })
    });
    let sources = async {
        match &filter {
            Some(filter) => state.sources.find_on_demand(filter).await,
            None => Vec::new(),
        }
    };
    let (database, sources) = tokio::join!(database, sources);
    let mut songs = database.map_err(|_| internal_error(cmd))??;
    songs.extend(sources);
    Ok(songs)
}

/// The parsed `sort` argument; an unknown tag is an ACK response for `cmd`.
pub(crate) fn parse_sort_arg(
    sort: Option<&str>,
    cmd: &str,
) -> Result<Option<(SortKey, bool)>, String> {
    sort.map(|arg| {
        parse_sort_tag(arg)
            .ok_or_else(|| ResponseBuilder::error(ACK_ERROR_ARG, 0, cmd, "Unknown sort tag"))
    })
    .transpose()
}
