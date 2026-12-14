// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stored playlist management command handlers

use crate::response::ResponseBuilder;
use crate::state::AppState;

use super::utils::{
    ACK_ERROR_ARG, ACK_ERROR_EXIST, ACK_ERROR_NO_EXIST, ACK_ERROR_PLAYLIST_MAX, ACK_ERROR_SYS,
    apply_range, format_iso8601_timestamp, internal_error, open_db, parse_sort_tag, sort_songs,
    sys_error,
};
use crate::parser::InsertPosition;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Most distinct on-demand entries resolved per playlist command.
const ON_DEMAND_LOOKUP_LIMIT: usize = 500;
/// Concurrent `MusicSource::lookup` calls per playlist command.
const ON_DEMAND_LOOKUP_CONCURRENCY: usize = 8;

/// `true` when `path` lies under a mount owned by an on-demand source.
fn is_on_demand_path(sources: &rmpd_source::SourceRegistry, path: &str) -> bool {
    sources
        .owning_source(path)
        .is_some_and(|s| s.sync_policy() == rmpd_source::SyncPolicy::OnDemand)
}

/// Resolve stored-playlist entries that belong to on-demand sources through
/// `MusicSource::lookup` (bounded: at most [`ON_DEMAND_LOOKUP_LIMIT`] distinct
/// paths, [`ON_DEMAND_LOOKUP_CONCURRENCY`] in flight). Paths that are not
/// on-demand, or whose lookup fails / finds nothing, are simply absent from
/// the result so callers can fall back. Spawned tasks keep the non-Sync
/// `async_trait` futures out of the caller's bounds.
async fn lookup_on_demand_entries(
    sources: &Arc<rmpd_source::SourceRegistry>,
    paths: &[String],
) -> HashMap<String, rmpd_core::song::Song> {
    let permits = Arc::new(tokio::sync::Semaphore::new(ON_DEMAND_LOOKUP_CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if seen.len() >= ON_DEMAND_LOOKUP_LIMIT {
            break;
        }
        if !is_on_demand_path(sources, path) || !seen.insert(path.as_str()) {
            continue;
        }
        let (sources, permits, path) = (sources.clone(), permits.clone(), path.clone());
        set.spawn(async move {
            let _permit = permits.acquire_owned().await.ok()?;
            match sources.lookup_on_demand(&path).await {
                Some(Ok(Some(song))) => Some((path, song)),
                _ => None,
            }
        });
    }
    let mut out = HashMap::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some((path, song))) = joined {
            out.insert(path, song);
        }
    }
    out
}

/// Notify idle clients that the set or contents of stored playlists changed,
/// mirroring MPD's `idle_add(IDLE_STORED_PLAYLIST)` after a successful mutation.
fn notify_stored_playlist(state: &AppState) {
    state
        .event_bus
        .emit(rmpd_core::event::Event::StoredPlaylistChanged);
}

/// Reject playlist names that could escape `playlist_directory` or otherwise
/// misbehave. Mirrors MPD's `spl_valid_name()` (PlaylistFile.cxx) exactly:
/// on a non-Windows build the only forbidden character is '/' (the
/// directory separator), plus the name must be non-empty. Names like "."
/// or ".." are valid single path components once the ".m3u" suffix is
/// appended, so MPD does not special-case them.
pub(crate) fn validate_playlist_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') {
        return Err("Bad playlist name".to_string());
    }
    Ok(())
}

/// Per-entry metadata parsed from an extended M3U's `#EXTINF` lines.
/// Mirrors the `Tag` MPD attaches in `ExtM3uPlaylistPlugin.cxx`. Only used
/// as a fallback for entries the database has no record of (typically
/// remote URLs) — a database hit always has better tags and wins.
struct ExtM3uMeta {
    title: Option<String>,
    duration_secs: Option<u32>,
}

/// Parse `#EXTINF` metadata out of an extended M3U playlist, mirroring
/// MPD's `ExtM3uPlaylist::NextSong()`. Returns `None` when the file's very
/// first line isn't exactly `#EXTM3U` — MPD then falls back to the plain
/// `M3uPlaylistPlugin`, which carries no metadata at all.
///
/// The returned vec is index-aligned with the `m3u` parser's entries:
/// element `i` is the metadata (if any) for the `i`th returned path. An
/// `#EXTINF` with no following URI (e.g. at end of file) contributes no
/// element, matching `NextSong()` returning end-of-stream without ever
/// producing a song for it.
fn parse_extm3u_metadata(playlist_dir: &str, name: &str) -> Option<Vec<Option<ExtM3uMeta>>> {
    let path = std::path::Path::new(playlist_dir).join(format!("{name}.m3u"));
    let content = std::fs::read_to_string(&path).ok()?;
    if content.lines().next()?.trim_end() != "#EXTM3U" {
        return None;
    }
    let entries = read_parsed_entries(playlist_dir, name, "m3u").ok()?;
    Some(
        entries
            .into_iter()
            .map(|e| {
                if e.title.is_none() && e.duration.is_none() {
                    None
                } else {
                    Some(ExtM3uMeta {
                        title: e.title,
                        duration_secs: e.duration.map(|d| d.as_secs() as u32),
                    })
                }
            })
            .collect(),
    )
}

/// Read `<playlist_dir>/<name>.<suffix>` and parse it with the playlist
/// parser registered for `suffix` (see `rmpd_plugin::playlist`).
fn read_parsed_entries(
    playlist_dir: &str,
    name: &str,
    suffix: &str,
) -> Result<Vec<rmpd_plugin::playlist::PlaylistEntry>, String> {
    let path = std::path::Path::new(playlist_dir).join(format!("{name}.{suffix}"));
    let content = std::fs::read_to_string(&path).map_err(|_| "No such playlist".to_string())?;
    let parser = rmpd_plugin::playlist::parser_for_suffix(suffix)
        .ok_or_else(|| "No such playlist".to_string())?;
    Ok(parser.parse(&path.to_string_lossy(), &content))
}

/// Like [`read_parsed_entries`], keeping only the entry URIs.
fn read_parsed_playlist(
    playlist_dir: &str,
    name: &str,
    suffix: &str,
) -> Result<Vec<String>, String> {
    Ok(read_parsed_entries(playlist_dir, name, suffix)?
        .into_iter()
        .map(|e| e.uri)
        .collect())
}

/// Parse an .m3u playlist file and return the list of relative paths.
/// Comment lines (`#...`) are skipped.
fn read_m3u_playlist(playlist_dir: &str, name: &str) -> Result<Vec<String>, String> {
    read_parsed_playlist(playlist_dir, name, "m3u")
}

/// Serialize `paths` as a plain `.m3u` body (one entry per line).
fn m3u_content(paths: &[String]) -> String {
    let mut content = paths.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    content
}

/// Serializes every read-modify-write of the stored-playlist directory.
/// MPD is single-threaded, so concurrent edits can never interleave there;
/// our handlers run on blocking-pool threads, so without this two clients
/// editing the same playlist would lose one of the updates. One lock for the
/// whole directory is plenty: edits are rare and short.
static PLAYLIST_EDIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take [`PLAYLIST_EDIT_LOCK`]. The guarded state lives on disk and every
/// write is atomic, so a poisoned lock carries no broken invariant.
fn lock_playlist_edits() -> std::sync::MutexGuard<'static, ()> {
    PLAYLIST_EDIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Replace `pl_path` with `paths` atomically: write a uniquely named sibling
/// temp file, then rename it over the target, so a crash never leaves a
/// truncated playlist and overlapping writers (even from another process)
/// never share a temp file.
fn write_m3u_atomic(pl_path: &Path, paths: &[String]) -> std::io::Result<()> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file_name = pl_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = pl_path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result =
        std::fs::write(&tmp, m3u_content(paths)).and_then(|()| std::fs::rename(&tmp, pl_path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Existing entries of the `.m3u` stored playlist at `pl_path` (empty when it
/// does not exist yet). A playlist that exists but cannot be read is an error
/// rather than "empty", so an edit never overwrites it with only the new entries.
fn read_m3u_for_edit(
    playlist_dir: &str,
    name: &str,
    pl_path: &Path,
) -> Result<Vec<String>, String> {
    if pl_path.exists() {
        read_m3u_playlist(playlist_dir, name)
    } else {
        Ok(Vec::new())
    }
}

fn read_cue_playlist(playlist_dir: &str, name: &str) -> Result<Vec<String>, String> {
    let cue_path = std::path::Path::new(playlist_dir).join(format!("{name}.cue"));
    let content = std::fs::read_to_string(&cue_path).map_err(|_| "No such playlist".to_string())?;
    let mut paths = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim_start();
        if !trimmed
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"file"))
        {
            continue;
        }

        if let Some(start_quote) = trimmed.find('"') {
            let rest = &trimmed[start_quote + 1..];
            if let Some(end_quote) = rest.find('"') {
                let file_ref = &rest[..end_quote];
                let file_path = std::path::Path::new(file_ref);
                let resolved = if file_path.is_absolute() {
                    file_path.to_path_buf()
                } else {
                    std::path::Path::new(playlist_dir).join(file_path)
                };
                let resolved_str = resolved.to_string_lossy().to_string();
                if !paths.contains(&resolved_str) {
                    paths.push(resolved_str);
                }
            }
        }
    }

    Ok(paths)
}

/// Parse a `.cue` sheet into virtual-track songs paired with playback ranges.
/// Each track becomes a `Song` whose `path` is the referenced audio file plus
/// CUE-derived tags (title/artist/album/albumartist/track), paired with its
/// `(start, end)` range in seconds. A file's last track uses `end == start`
/// to mean "play to the end of the file".
fn read_cue_tracks(
    playlist_dir: &str,
    name: &str,
) -> Result<Vec<(rmpd_core::song::Song, (f64, f64))>, String> {
    use std::borrow::Cow;
    let cue_path = Path::new(playlist_dir).join(format!("{name}.cue"));
    let content = std::fs::read_to_string(&cue_path).map_err(|_| "No such playlist".to_string())?;
    let mut out = Vec::new();
    for t in rmpd_library::parse_cue(&content) {
        let file_path = Path::new(&t.file);
        let resolved = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            Path::new(playlist_dir).join(file_path)
        };
        let mut tags: Vec<(Cow<'static, str>, String)> = Vec::new();
        if let Some(v) = t.title {
            tags.push((Cow::Borrowed("title"), v));
        }
        if let Some(v) = t.performer {
            tags.push((Cow::Borrowed("artist"), v));
        }
        if let Some(v) = t.album {
            tags.push((Cow::Borrowed("album"), v));
        }
        if let Some(v) = t.album_performer {
            tags.push((Cow::Borrowed("albumartist"), v));
        }
        tags.push((Cow::Borrowed("track"), t.number.to_string()));
        let duration = t
            .end
            .map(|e| std::time::Duration::from_secs_f64((e - t.start).max(0.0)));
        let song = rmpd_core::song::Song {
            id: 0,
            path: camino::Utf8PathBuf::from(resolved.to_string_lossy().to_string()),
            duration,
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
            tags,
        };
        out.push((song, (t.start, t.end.unwrap_or(t.start))));
    }
    Ok(out)
}

fn read_playlist(playlist_dir: &str, name: &str) -> Result<Vec<String>, String> {
    let exists = |suffix: &str| {
        std::path::Path::new(playlist_dir)
            .join(format!("{name}.{suffix}"))
            .exists()
    };

    if exists("m3u") {
        read_parsed_playlist(playlist_dir, name, "m3u")
    } else if exists("pls") {
        read_parsed_playlist(playlist_dir, name, "pls")
    } else if exists("xspf") {
        read_parsed_playlist(playlist_dir, name, "xspf")
    } else if exists("cue") {
        read_cue_playlist(playlist_dir, name)
    } else if exists("asx") {
        read_parsed_playlist(playlist_dir, name, "asx")
    } else {
        Err(format!("No such playlist: {name}"))
    }
}

pub async fn handle_listplaylists_command(state: &AppState) -> String {
    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "listplaylists",
                "playlist directory not configured",
            );
        }
    };

    match tokio::task::spawn_blocking(move || {
        let mut resp = ResponseBuilder::new();

        // Read playlist files from playlist directory, matching MPD's filesystem-based approach
        let dir = match std::fs::read_dir(&playlist_dir) {
            Ok(d) => d,
            Err(e) => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "listplaylists",
                    &format!("Error reading playlist directory: {e}"),
                );
            }
        };

        let mut entries: Vec<(String, i64)> = Vec::new();
        for entry in dir.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            // MPD's `listplaylists` enumerates only the stored-playlist
            // directory's `.m3u` files (`ListPlaylistFiles()` in
            // PlaylistFile.cxx filters on `PLAYLIST_FILE_SUFFIX`); playlist
            // plugin files (.pls/.xspf/.cue/.asx) are readable via
            // `listplaylist`/`load` but are not "stored playlists".
            if ext == Some("m3u")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                entries.push((stem.to_string(), mtime));
            }
        }

        // Sort alphabetically to match MPD ordering
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, mtime) in &entries {
            resp.field("playlist", name);
            let timestamp_str = format_iso8601_timestamp(*mtime);
            resp.field("Last-Modified", &timestamp_str);
        }
        resp.ok()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("listplaylists"),
    }
}

pub async fn handle_save_command(state: &AppState, name: &str, mode: Option<String>) -> String {
    use crate::parser::SaveMode;

    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "save", &e);
    }

    // Mode names are matched case-sensitively, as MPD does with
    // `StringIsEqual` in `handle_save` (PlaylistCommands.cxx).
    let mode = match mode.as_deref() {
        None => SaveMode::Create,
        Some("create") => SaveMode::Create,
        Some("append") => SaveMode::Append,
        Some("replace") => SaveMode::Replace,
        Some(_) => {
            return ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                "save",
                "Unrecognized save mode, expected one of 'create', 'append', 'replace'",
            );
        }
    };

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "save",
                "playlist directory not configured",
            );
        }
    };
    let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));

    // Collect current queue paths
    let new_paths: Vec<String> = {
        let queue = state.queue.read().await;
        queue
            .items()
            .iter()
            .map(|item| item.song.path.to_string())
            .collect()
    };

    let name_owned = name.to_string();
    let result = tokio::task::spawn_blocking(move || {
        // The precondition check and the write form one critical section, so
        // two concurrent `save`s of the same new name cannot both pass the
        // "does not exist" check and clobber each other.
        let _guard = lock_playlist_edits();

        // Enforce mode preconditions (matching MPD's PlaylistSave.cxx
        // spl_save_queue: CREATE fails if the playlist exists; APPEND and
        // REPLACE both fail unless it already exists — "replace" is not a
        // create-or-overwrite despite the name).
        match mode {
            SaveMode::Create => {
                if pl_path.exists() {
                    return Err((ACK_ERROR_EXIST, "Playlist already exists".to_string()));
                }
            }
            SaveMode::Append | SaveMode::Replace => {
                if !pl_path.exists() {
                    return Err((ACK_ERROR_NO_EXIST, "No such playlist".to_string()));
                }
            }
        }

        // For append mode, prepend existing paths
        let paths_to_write: Vec<String> = if matches!(mode, SaveMode::Append) {
            let mut existing = read_m3u_for_edit(&playlist_dir, &name_owned, &pl_path)
                .map_err(|e| (ACK_ERROR_SYS, format!("Error reading playlist: {e}")))?;
            existing.extend(new_paths);
            existing
        } else {
            new_paths
        };

        write_m3u_atomic(&pl_path, &paths_to_write)
            .map_err(|e| (ACK_ERROR_SYS, format!("Error writing playlist: {e}")))
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            notify_stored_playlist(state);
            ResponseBuilder::new().ok()
        }
        Ok(Err((code, msg))) => ResponseBuilder::error(code, 0, "save", &msg),
        Err(_) => internal_error("save"),
    }
}

pub async fn handle_load_command(
    state: &AppState,
    name: &str,
    range: Option<(u32, u32)>,
    position: Option<InsertPosition>,
) -> String {
    // Resolve a relative (+N/-N) or absolute POSITION against the queue's
    // pre-load length and current song, mirroring MPD's ParseInsertPosition
    // call (which runs before the songs are loaded into the queue). Needed
    // by every path below, so this runs before any name-shape branching.
    let resolved_position = match position {
        None => None,
        Some(pos) => match super::utils::resolve_insert_position(state, pos, "load").await {
            Ok(p) => Some(p),
            Err(resp) => return resp,
        },
    };

    // `name` may be a path (relative to `music_directory`, or absolute) to a
    // FLAC file with an embedded cue sheet -- MPD's `embcue`/`flac` playlist
    // plugins expand exactly this on `load`, regardless of whether the
    // scanner also exposes it as a virtual directory
    // (`[playlist].embedded_cue_as_directory`; see
    // `rmpd_library::embedded_cue`). Tried *before* `validate_playlist_name`
    // (which forbids `/`, like MPD's `spl_valid_name`): a real path
    // legitimately contains slashes, mirroring MPD's `LocateUri` trying the
    // path/URI form first and only falling back to a bare stored-playlist
    // name afterwards. Falls through when `name` isn't such a file (not
    // found, no embedded cue, or not a `.flac` at all).
    if name.to_ascii_lowercase().ends_with(".flac") {
        let music_dir = state.music_dir.clone();
        let name_owned = name.to_string();
        let probe = tokio::task::spawn_blocking(move || {
            read_embedded_cue_flac_tracks(music_dir.as_deref(), &name_owned)
        })
        .await;
        if let Ok(Ok(tracks)) = probe {
            return load_embedded_cue_virtual_tracks(state, tracks, name, range, resolved_position)
                .await;
        }
    }

    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "load", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "load",
                "playlist directory not configured",
            );
        }
    };

    // A `.cue` sheet (when no higher-priority playlist of the same name exists)
    // expands into virtual tracks with playback ranges instead of plain paths.
    let cue_only = {
        let p = |ext: &str| Path::new(&playlist_dir).join(format!("{name}.{ext}"));
        p("cue").exists()
            && !p("m3u").exists()
            && !p("pls").exists()
            && !p("xspf").exists()
            && !p("asx").exists()
    };
    if cue_only {
        return load_cue_virtual_tracks(state, &playlist_dir, name, range, resolved_position).await;
    }

    let state_clone = state.clone();
    let playlist_dir_clone = playlist_dir.clone();
    let name_owned = name.to_string();
    let handle = tokio::runtime::Handle::current();
    let songs = match tokio::task::spawn_blocking(move || {
        let mut paths = read_playlist(&playlist_dir_clone, &name_owned).map_err(|_| {
            ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "load", "No such playlist")
        })?;

        // Apply the optional range, clamping like MPD's playlist enumerator:
        // a start beyond the playlist's length simply yields nothing, not an
        // error (`playlist_load_into_queue` never validates the range).
        if let Some((start, end)) = range {
            let total = paths.len();
            let start = (start as usize).min(total);
            let end = (end as usize).min(total).max(start);
            paths = paths[start..end].to_vec();
        }

        // Look up songs (from the DB, or from disk in filesystem mode); fall
        // back to stub Song if not found
        let db = open_db(&state_clone, "load")?;
        let found = state_clone.lookup_songs(Some(&db), &paths);
        let missing: Vec<String> = paths
            .iter()
            .zip(&found)
            .filter(|(_, f)| f.is_none())
            .map(|(p, _)| p.clone())
            .collect();
        // Entries of on-demand sources are resolved through the source; if
        // that fails the bare path is still queued (playback resolves it
        // through the owning source by path).
        let on_demand = handle.block_on(lookup_on_demand_entries(&state_clone.sources, &missing));
        let songs: Vec<rmpd_core::song::Song> = paths
            .iter()
            .zip(found)
            .filter_map(|(path, found)| {
                found
                    .or_else(|| on_demand.get(path.as_str()).cloned())
                    .or_else(|| {
                        (is_on_demand_path(&state_clone.sources, path)
                            || crate::helpers::is_stream_uri(path))
                        .then(|| crate::helpers::create_stream_song(path))
                    })
            })
            .collect();
        Ok(songs)
    })
    .await
    {
        Ok(Ok(songs)) => songs,
        Ok(Err(e)) => return e,
        Err(_) => return internal_error("load"),
    };
    enqueue_loaded(
        state,
        name,
        songs.into_iter().map(|song| (song, None)).collect(),
        resolved_position,
    )
    .await
}

/// Queue the songs a `load` expanded, each optionally restricted to a
/// `(start, end)` playback range (cue tracks). The `max_playlist_length` check
/// and the insertion share one queue write lock, so concurrent adds cannot
/// push the queue past the cap between them. `position` is already an
/// absolute queue index (see `utils::resolve_insert_position`).
async fn enqueue_loaded(
    state: &AppState,
    name: &str,
    songs: Vec<(rmpd_core::song::Song, Option<(f64, f64)>)>,
    position: Option<u32>,
) -> String {
    {
        let mut queue = state.queue.write().await;
        if queue.len() as u64 + songs.len() as u64 > u64::from(state.max_playlist_length) {
            return ResponseBuilder::error(
                ACK_ERROR_PLAYLIST_MAX,
                0,
                "load",
                "playlist is at the max size",
            );
        }
        for (i, (song, song_range)) in songs.into_iter().enumerate() {
            let id = match position {
                Some(p) => queue.add_at(song, Some(p + i as u32)),
                None => queue.add(song),
            };
            if song_range.is_some() {
                queue.set_range_by_id(id, song_range);
            }
        }
        // Mirrors MPD's unconditional `SetLastLoadedPlaylist(uri)` at the
        // end of `playlist_load_into_queue`: recorded once the playlist
        // file was successfully read, regardless of how many songs (if
        // any) actually matched the range/database.
        queue.set_last_loaded_playlist(name);
    }

    crate::helpers::update_playlist_version(state).await;
    ResponseBuilder::new().ok()
}

/// Load a `.cue` sheet as virtual tracks: each track is added to the queue with
/// its own playback range (start/end in seconds) so playback is restricted to
/// that segment of the underlying audio file. `position` is already an
/// absolute queue index, resolved by `utils::resolve_insert_position`.
async fn load_cue_virtual_tracks(
    state: &AppState,
    playlist_dir: &str,
    name: &str,
    range: Option<(u32, u32)>,
    position: Option<u32>,
) -> String {
    let playlist_dir_owned = playlist_dir.to_string();
    let name_owned = name.to_string();
    let mut tracks = match tokio::task::spawn_blocking(move || {
        read_cue_tracks(&playlist_dir_owned, &name_owned)
    })
    .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(_)) => {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "load", "No such playlist");
        }
        Err(_) => return internal_error("load"),
    };

    if let Some((start, end)) = range {
        let total = tracks.len();
        let start = (start as usize).min(total);
        let end = (end as usize).min(total).max(start);
        tracks = tracks[start..end].to_vec();
    }

    enqueue_loaded(
        state,
        name,
        tracks
            .into_iter()
            .map(|(song, song_range)| (song, Some(song_range)))
            .collect(),
        position,
    )
    .await
}

/// Resolve `name` (relative to `music_dir`, or absolute) as a FLAC file with
/// an embedded cue sheet and return its per-track virtual songs paired with
/// their `(start, end)` ranges -- the embedded-cue analogue of
/// `read_cue_tracks`, backing `load`/`listplaylist(info)` on a `.flac` path
/// exactly like MPD's `embcue`/`flac` playlist plugins, independent of
/// `[playlist].embedded_cue_as_directory` (which only controls whether the
/// *scanner* also exposes these as virtual directory rows).
fn read_embedded_cue_flac_tracks(
    music_dir: Option<&str>,
    name: &str,
) -> Result<Vec<(rmpd_core::song::Song, (f64, f64))>, String> {
    // Confined to `music_directory`: an absolute name is accepted only when
    // it lies inside it, and `..` or symlink escapes are rejected.
    let dir = music_dir.ok_or_else(|| "No such playlist".to_string())?;
    let rel = Path::new(name)
        .strip_prefix(dir)
        .ok()
        .and_then(|p| p.to_str())
        .unwrap_or(name);
    let resolved = super::database::resolve_safe_music_path(dir, rel)
        .map_err(|()| "No such playlist".to_string())?;
    if !resolved.is_file() {
        return Err("No such playlist".to_string());
    }
    let abs =
        camino::Utf8PathBuf::from_path_buf(resolved).map_err(|_| "No such playlist".to_string())?;
    let container = rmpd_library::metadata::MetadataExtractor::extract_from_file(&abs)
        .map_err(|_| "No such playlist".to_string())?;
    let cue_tracks = rmpd_library::embedded_cue::read_embedded_cue_tracks(&abs, container.duration)
        .ok_or_else(|| "No such playlist".to_string())?;
    let songs = rmpd_library::embedded_cue::build_container_tracks(&container, &cue_tracks);
    Ok(songs
        .into_iter()
        .map(|s| {
            let range = s.range.unwrap_or((0.0, 0.0));
            (s, range)
        })
        .collect())
}

/// Queue `tracks` (already resolved by `read_embedded_cue_flac_tracks`) as
/// range-restricted virtual songs, mirroring `load_cue_virtual_tracks`.
async fn load_embedded_cue_virtual_tracks(
    state: &AppState,
    mut tracks: Vec<(rmpd_core::song::Song, (f64, f64))>,
    name: &str,
    range: Option<(u32, u32)>,
    position: Option<u32>,
) -> String {
    if let Some((start, end)) = range {
        let total = tracks.len();
        let start = (start as usize).min(total);
        let end = (end as usize).min(total).max(start);
        tracks = tracks[start..end].to_vec();
    }

    enqueue_loaded(
        state,
        name,
        tracks
            .into_iter()
            .map(|(song, song_range)| (song, Some(song_range)))
            .collect(),
        position,
    )
    .await
}

pub async fn handle_searchaddpl_command(
    state: &AppState,
    name: &str,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
    position: Option<u32>,
) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "searchaddpl", &e);
    }

    let state_db = state.clone();
    let filters = filters.to_vec();
    let sort = sort.map(|s| s.to_string());
    let songs = match tokio::task::spawn_blocking(move || {
        let db = open_db(&state_db, "searchaddpl")?;
        // `searchaddpl`'s parameters have the same meaning as `search`
        // (case-insensitive).
        let mut songs = crate::helpers::resolve_filters(&db, &filters, "searchaddpl", false)?;
        if let Some(sort_arg) = sort.as_deref() {
            match parse_sort_tag(sort_arg) {
                Some((key, descending)) => sort_songs(&mut songs, &key, descending),
                None => {
                    return Err(ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "searchaddpl",
                        "Unknown sort tag",
                    ));
                }
            }
        }
        Ok(songs)
    })
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return e,
        Err(_) => return internal_error("searchaddpl"),
    };
    let new_paths: Vec<String> = apply_range(&songs, window)
        .iter()
        .map(|s| s.path.to_string())
        .collect();

    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let playlist_dir = match &state.playlist_dir {
            Some(d) => d.clone(),
            None => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "searchaddpl",
                    "playlist directory not configured",
                );
            }
        };
        let _guard = lock_playlist_edits();
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        let mut paths = match read_m3u_for_edit(&playlist_dir, &name, &pl_path) {
            Ok(p) => p,
            Err(e) => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "searchaddpl",
                    &format!("Error reading playlist: {e}"),
                );
            }
        };

        if let Some(pos) = position
            && pos as usize > paths.len()
        {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "searchaddpl", "Bad position");
        }

        if let Some(pos) = position {
            for (i, p) in new_paths.into_iter().enumerate() {
                paths.insert(pos as usize + i, p);
            }
        } else {
            paths.extend(new_paths);
        }

        match write_m3u_atomic(&pl_path, &paths) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("searchaddpl", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("searchaddpl"),
    }
}

pub async fn handle_listplaylist_command(
    state: &AppState,
    name: &str,
    range: Option<(u32, u32)>,
) -> String {
    let playlist_dir = state.playlist_dir.clone();
    let name = name.to_string();
    let music_dir = state.music_dir.clone();

    match tokio::task::spawn_blocking(move || {
        // Embedded-cue FLAC path (see `handle_load_command`'s comment):
        // tried before the stored-playlist directory so `listplaylist` on a
        // `.flac` path shows its cue-derived track paths, matching `load`.
        if name.to_ascii_lowercase().ends_with(".flac")
            && let Ok(tracks) = read_embedded_cue_flac_tracks(music_dir.as_deref(), &name)
        {
            let total = tracks.len();
            let (start, end) = if let Some((s, e)) = range {
                (s as usize, (e as usize).min(total))
            } else {
                (0, total)
            };
            let mut resp = ResponseBuilder::new();
            for (song, _range) in tracks.iter().take(end.min(total)).skip(start.min(total)) {
                resp.field("file", &song.path);
            }
            return resp.ok();
        }

        // Past the embedded-cue probe, `name` must be a bare stored-playlist
        // name inside `playlist_directory`.
        if let Err(e) = validate_playlist_name(&name) {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "listplaylist", &e);
        }
        let Some(playlist_dir) = playlist_dir else {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "listplaylist",
                "playlist directory not configured",
            );
        };
        let paths = match read_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "listplaylist",
                    "No such playlist",
                );
            }
        };

        let total = paths.len();
        let (start, end) = if let Some((s, e)) = range {
            (s as usize, (e as usize).min(total))
        } else {
            (0, total)
        };
        let slice = &paths[start.min(total)..end.min(total)];

        let mut resp = ResponseBuilder::new();
        for path in slice {
            resp.field("file", path);
        }
        resp.ok()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("listplaylist"),
    }
}
pub async fn handle_listplaylistinfo_command(
    state: &AppState,
    name: &str,
    range: Option<(u32, u32)>,
) -> String {
    let state = state.clone();
    let name = name.to_string();
    let handle = tokio::runtime::Handle::current();
    match tokio::task::spawn_blocking(move || {
        // Embedded-cue FLAC path (see `handle_load_command`'s comment). Tried
        // before the name validation and the `playlist_directory`
        // requirement: it is a path under `music_directory`, not a stored
        // playlist.
        if name.to_ascii_lowercase().ends_with(".flac")
            && let Ok(tracks) = read_embedded_cue_flac_tracks(state.music_dir.as_deref(), &name)
        {
            let total = tracks.len();
            let (start, end) = if let Some((s, e)) = range {
                (s as usize, (e as usize).min(total))
            } else {
                (0, total)
            };
            let mut resp = ResponseBuilder::new();
            for (song, _range) in tracks.iter().take(end.min(total)).skip(start.min(total)) {
                resp.song(song, None, None, None);
            }
            return resp.ok();
        }

        if let Err(e) = validate_playlist_name(&name) {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "listplaylistinfo", &e);
        }
        let playlist_dir = match &state.playlist_dir {
            Some(d) => d.clone(),
            None => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "listplaylistinfo",
                    "playlist directory not configured",
                );
            }
        };
        let paths = match read_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "listplaylistinfo",
                    "No such playlist",
                );
            }
        };
        // Extended M3U (#EXTINF) metadata, used only as a fallback below for
        // entries the database doesn't know about (typically remote URLs).
        let ext_meta = parse_extm3u_metadata(&playlist_dir, &name);
        let db = match open_db(&state, "listplaylistinfo") {
            Ok(d) => d,
            Err(e) => return e,
        };

        let total = paths.len();
        let (start, end) = if let Some((s, e)) = range {
            (s as usize, (e as usize).min(total))
        } else {
            (0, total)
        };
        let start = start.min(total);
        let end = end.min(total);

        let on_demand =
            handle.block_on(lookup_on_demand_entries(&state.sources, &paths[start..end]));
        // Filesystem mode: local entries are read from disk (`None` for every
        // other path, which the database lookup below answers).
        let live = state.lookup_songs(None, &paths[start..end]);
        let mut resp = ResponseBuilder::new();
        for (i, path) in paths.iter().enumerate().take(end).skip(start) {
            // On-demand source entries are never in the database: use what
            // the source's `lookup` returned (absent on failure -> falls
            // through to the #EXTINF / bare `file:` fallbacks below).
            if let Some(song) = on_demand.get(path.as_str()).or(live[i - start].as_ref()) {
                resp.song(song, None, None, None);
                continue;
            }
            match db.find_songs("file", path) {
                Ok(songs) if !songs.is_empty() => {
                    // Database entry always wins over playlist-provided metadata.
                    resp.song(&songs[0], None, None, None);
                }
                _ => {
                    match ext_meta
                        .as_ref()
                        .and_then(|m| m.get(i))
                        .and_then(|e| e.as_ref())
                    {
                        Some(meta) => {
                            // No database record (e.g. a remote URL): fall back to
                            // the playlist's own #EXTINF title/duration, mirroring
                            // MPD's ExtM3uPlaylistPlugin.
                            let mut song = crate::helpers::create_stream_song(path);
                            if let Some(secs) = meta.duration_secs {
                                song.duration = Some(std::time::Duration::from_secs(secs as u64));
                            }
                            if let Some(title) = &meta.title {
                                song.tags
                                    .push((std::borrow::Cow::Borrowed("title"), title.clone()));
                            }
                            resp.song(&song, None, None, None);
                        }
                        None => {
                            // Song not in DB — emit just the file path like MPD does for unknown tracks
                            resp.field("file", path);
                        }
                    }
                }
            }
        }
        resp.ok()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("listplaylistinfo"),
    }
}

pub async fn handle_playlistadd_command(
    state: &AppState,
    name: &str,
    uri: &str,
    position: Option<u32>,
) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistadd", &e);
    }

    // Songs under an on-demand source mount are not in the database: resolve
    // them through the source (lookup / bounded browse expansion).
    let on_demand_songs =
        match super::queue::resolve_on_demand(state, uri, "playlistadd", true).await {
            Some(Ok(super::queue::AddOutcome::Song(s))) => Some(vec![s]),
            Some(Ok(super::queue::AddOutcome::Directory(v))) if !v.is_empty() => Some(v),
            Some(Ok(super::queue::AddOutcome::Directory(_))) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "playlistadd",
                    "No such directory",
                );
            }
            Some(Err(resp)) => return resp,
            None => None,
        };
    let state = state.clone();
    let name = name.to_string();
    let uri = uri.to_string();
    match tokio::task::spawn_blocking(move || {
        let playlist_dir = match &state.playlist_dir {
            Some(d) => d.clone(),
            None => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "playlistadd",
                    "playlist directory not configured",
                );
            }
        };

        let _guard = lock_playlist_edits();
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        let mut paths = match read_m3u_for_edit(&playlist_dir, &name, &pl_path) {
            Ok(p) => p,
            Err(e) => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "playlistadd",
                    &format!("Error reading playlist: {e}"),
                );
            }
        };

        // Bound-check POSITION against the playlist's current size ahead of
        // any lookup, matching MPD's `handle_playlistadd_position` (checked
        // once, before either the scheme-URI or database-search path runs).
        if let Some(pos) = position
            && pos as usize > paths.len()
        {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistadd", "Bad position");
        }

        let db = match open_db(&state, "playlistadd") {
            Ok(d) => d,
            Err(e) => return e,
        };

        let no_such_directory =
            || ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "playlistadd", "No such directory");
        // Collect new paths to insert/append (matching MPD behavior)
        let new_paths: Vec<String> = if let Some(songs) = on_demand_songs {
            songs.iter().map(|s| s.path.to_string()).collect()
        } else if crate::helpers::is_stream_uri(&uri) {
            // A network stream (radio) is not in the database: store the URL
            // itself, as `add` queues it.
            vec![crate::helpers::create_stream_song(&uri).path.to_string()]
        } else if let Some(live) = state.live_for(&uri) {
            // Filesystem mode: the file, or every file below the directory
            // (the root also takes the remote catalog, as from the database).
            // Only paths are stored, so no file is read.
            let mut found = if live.file(&uri).is_some() {
                vec![uri.clone()]
            } else {
                match live.files_under(&uri) {
                    Ok(files) => files,
                    Err(e) => return super::database::directory_lookup_ack("playlistadd", &e),
                }
            };
            if uri.is_empty() {
                match db.find_songs_by_prefix("") {
                    Ok(songs) => found.extend(songs.iter().map(|s| s.path.to_string())),
                    Err(e) => return sys_error("playlistadd", e),
                }
            }
            if found.is_empty() {
                return no_such_directory();
            }
            found
        } else {
            // Song or directory prefix in the database.
            match db.find_songs_by_prefix(&uri) {
                Ok(s) if !s.is_empty() => s.iter().map(|s| s.path.to_string()).collect(),
                Ok(_) => return no_such_directory(),
                Err(e) => {
                    return sys_error("playlistadd", e);
                }
            }
        };
        if let Some(pos) = position {
            let pos = pos as usize;
            for (i, p) in new_paths.into_iter().enumerate() {
                paths.insert(pos + i, p);
            }
        } else {
            paths.extend(new_paths);
        }

        match write_m3u_atomic(&pl_path, &paths) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("playlistadd", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("playlistadd"),
    }
}

pub async fn handle_playlistclear_command(state: &AppState, name: &str) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistclear", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "playlistclear",
                "playlist directory not configured",
            );
        }
    };
    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let _guard = lock_playlist_edits();
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        if !pl_path.exists() {
            return ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "playlistclear",
                "No such playlist",
            );
        }
        match write_m3u_atomic(&pl_path, &[]) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("playlistclear", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("playlistclear"),
    }
}

pub async fn handle_playlistdelete_command(
    state: &AppState,
    name: &str,
    range: (u32, u32),
) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistdelete", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "playlistdelete",
                "playlist directory not configured",
            );
        }
    };
    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let _guard = lock_playlist_edits();
        let mut paths = match read_m3u_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "playlistdelete",
                    "No such playlist",
                );
            }
        };
        // Mirrors `RangeArg::CheckClip`: only the start bound is validated;
        // the end is silently clipped to the playlist's length (so e.g. a
        // single index one past the end is accepted as a no-op removal).
        let (start, end) = range;
        let start = start as usize;
        if start > paths.len() {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistdelete", "Bad song index");
        }
        let end = (end as usize).min(paths.len());
        paths.drain(start..end);
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        match write_m3u_atomic(&pl_path, &paths) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("playlistdelete", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("playlistdelete"),
    }
}

pub async fn handle_playlistmove_command(
    state: &AppState,
    name: &str,
    from: (u32, u32),
    to: u32,
) -> String {
    // MPD doesn't support an open-ended FROM range for playlistmove, and an
    // empty range or a move to its own start position succeeds as a no-op
    // without even checking the playlist name/existence (MPD's comment:
    // "this doesn't check whether the playlist exists, but what the
    // hell.."). Both checks run before `PlaylistFileEditor` (which is what
    // validates the name) is ever constructed, so they must precede our own
    // name validation too.
    if from.1 == u32::MAX {
        return ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            "playlistmove",
            "Open-ended range not supported",
        );
    }
    if from.0 >= from.1 || from.0 == to {
        return ResponseBuilder::new().ok();
    }

    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistmove", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "playlistmove",
                "playlist directory not configured",
            );
        }
    };
    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let _guard = lock_playlist_edits();
        let mut paths = match read_m3u_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "playlistmove",
                    "No such playlist",
                );
            }
        };
        // Mirrors `PlaylistFileEditor::MoveIndex`: `src.end` must fit inside
        // the playlist, and `dest` is bounded by the size *after* removing
        // the moved range (not the original length).
        let (start, end) = from;
        let (start, end) = (start as usize, end as usize);
        let to = to as usize;
        let total = paths.len();
        let count = end - start;
        if end > total || to > total - count {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistmove", "Bad range");
        }
        let moved: Vec<String> = paths.drain(start..end).collect();
        paths.splice(to..to, moved);
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        match write_m3u_atomic(&pl_path, &paths) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("playlistmove", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("playlistmove"),
    }
}

pub async fn handle_rm_command(state: &AppState, name: &str) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "rm", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "rm",
                "playlist directory not configured",
            );
        }
    };
    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let _guard = lock_playlist_edits();
        let pl_path = Path::new(&playlist_dir).join(format!("{name}.m3u"));
        if !pl_path.exists() {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "rm", "No such playlist");
        }
        match std::fs::remove_file(&pl_path) {
            Ok(_) => {
                super::stickers::delete_playlist_stickers(&state, &name);
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("rm", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("rm"),
    }
}

pub async fn handle_rename_command(state: &AppState, from: &str, to: &str) -> String {
    if let Err(e) = validate_playlist_name(from) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "rename", &e);
    }
    if let Err(e) = validate_playlist_name(to) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "rename", &e);
    }

    let playlist_dir = match &state.playlist_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "rename",
                "playlist directory not configured",
            );
        }
    };
    let state = state.clone();
    let from = from.to_string();
    let to = to.to_string();
    match tokio::task::spawn_blocking(move || {
        let _guard = lock_playlist_edits();
        let from_path = Path::new(&playlist_dir).join(format!("{from}.m3u"));
        let to_path = Path::new(&playlist_dir).join(format!("{to}.m3u"));
        if !from_path.exists() {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "rename", "No such playlist");
        }
        if to_path.exists() {
            return ResponseBuilder::error(ACK_ERROR_EXIST, 0, "rename", "Playlist exists already");
        }
        match std::fs::rename(&from_path, &to_path) {
            Ok(_) => {
                notify_stored_playlist(&state);
                ResponseBuilder::new().ok()
            }
            Err(e) => sys_error("rename", e),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("rename"),
    }
}

// Stored playlist search and utility commands
pub async fn handle_searchplaylist_command(
    state: &AppState,
    name: &str,
    filters: &[(String, String)],
    window: Option<(u32, u32)>,
) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "searchplaylist", &e);
    }
    if filters.is_empty() {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "searchplaylist", "missing arguments");
    }

    let state = state.clone();
    let name = name.to_string();
    let filters = filters.to_vec();
    match tokio::task::spawn_blocking(move || {
        let playlist_dir = match &state.playlist_dir {
            Some(d) => d.clone(),
            None => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "searchplaylist",
                    "playlist directory not configured",
                );
            }
        };
        let paths = match read_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "searchplaylist",
                    "No such playlist",
                );
            }
        };
        let db = match open_db(&state, "searchplaylist") {
            Ok(d) => d,
            Err(e) => return e,
        };

        // Same filter grammar and case-insensitivity as `search` (MPD's
        // `filter.Parse(args, /*fold_case=*/true)`), matched against the DB
        // then intersected with this playlist's own songs so the printed
        // "Pos:" reflects the playlist's order, not a DB query order.
        let matched = match crate::helpers::resolve_filters(&db, &filters, "searchplaylist", false)
        {
            Ok(s) => s,
            Err(e) => return e,
        };
        let matched_by_path: std::collections::HashMap<&str, &rmpd_core::song::Song> =
            matched.iter().map(|s| (s.path.as_str(), s)).collect();

        // Mirrors `playlist_provider_search_print`: `position` walks every
        // playlist entry regardless of match; `window` skips/limits matches.
        let (win_start, win_end) = window.unwrap_or((0, u32::MAX));
        let mut skip = win_start as u64;
        let mut remaining = (win_end as u64).saturating_sub(win_start as u64);

        let mut resp = ResponseBuilder::new();
        for (pos, path) in paths.iter().enumerate() {
            if remaining == 0 {
                break;
            }
            let Some(song) = matched_by_path.get(path.as_str()).copied() else {
                continue;
            };
            if skip > 0 {
                skip -= 1;
                continue;
            }
            resp.song(song, Some(pos as u32), None, None);
            remaining -= 1;
        }
        resp.ok()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("searchplaylist"),
    }
}

/// Whole-second playtime as MPD prints it (`std::chrono::round<seconds>` in
/// `src/playlist/Length.cxx`: nearest, ties to even).
fn round_playtime_secs(total_secs: f64) -> u64 {
    total_secs.round_ties_even().max(0.0) as u64
}

pub async fn handle_playlistlength_command(state: &AppState, name: &str) -> String {
    if let Err(e) = validate_playlist_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "playlistlength", &e);
    }

    let state = state.clone();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || {
        let playlist_dir = match &state.playlist_dir {
            Some(d) => d.clone(),
            None => {
                return ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "playlistlength",
                    "playlist directory not configured",
                );
            }
        };
        let paths = match read_playlist(&playlist_dir, &name) {
            Ok(p) => p,
            Err(_) => {
                return ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "playlistlength",
                    "No such playlist",
                );
            }
        };
        let db = match open_db(&state, "playlistlength") {
            Ok(d) => d,
            Err(e) => return e,
        };

        // Every entry counts, known or not; only known songs add playtime.
        let total_duration: f64 = state
            .lookup_songs(Some(&db), &paths)
            .iter()
            .flatten()
            .filter_map(|song| song.duration)
            .map(|d| d.as_secs_f64())
            .sum();

        let mut resp = ResponseBuilder::new();
        resp.field("songs", paths.len().to_string());
        resp.field("playtime", round_playtime_secs(total_duration));
        resp.ok()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => internal_error("playlistlength"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlistlength_playtime_is_whole_seconds() {
        assert_eq!(round_playtime_secs(0.0), 0);
        assert_eq!(round_playtime_secs(179.999), 180);
        assert_eq!(round_playtime_secs(180.4), 180);
        assert_eq!(round_playtime_secs(180.6), 181);
        // ties-to-even, like std::chrono::round
        assert_eq!(round_playtime_secs(0.5), 0);
        assert_eq!(round_playtime_secs(1.5), 2);
    }

    fn write_playlist(dir: &std::path::Path, name: &str, content: &str) {
        std::fs::write(dir.join(format!("{name}.m3u")), content).unwrap();
    }

    #[test]
    fn extended_m3u_attaches_title_and_duration_to_remote_url() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_playlist(
            tmp.path(),
            "radio",
            "#EXTM3U\n#EXTINF:123,Artist - Title\nhttp://example.com/stream.mp3\n",
        );
        let dir = tmp.path().to_str().unwrap();

        let paths = read_m3u_playlist(dir, "radio").unwrap();
        assert_eq!(paths, vec!["http://example.com/stream.mp3".to_string()]);

        let meta = parse_extm3u_metadata(dir, "radio").unwrap();
        assert_eq!(meta.len(), 1);
        let entry = meta[0].as_ref().unwrap();
        assert_eq!(entry.title.as_deref(), Some("Artist - Title"));
        assert_eq!(entry.duration_secs, Some(123));
    }

    #[test]
    fn extended_m3u_negative_or_zero_duration_is_unknown() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_playlist(
            tmp.path(),
            "radio",
            "#EXTM3U\n#EXTINF:-1,Live Stream\nhttp://a.example/1\n#EXTINF:0,Zero Duration\nhttp://a.example/2\n",
        );
        let dir = tmp.path().to_str().unwrap();

        let meta = parse_extm3u_metadata(dir, "radio").unwrap();
        assert_eq!(meta.len(), 2);
        let first = meta[0].as_ref().unwrap();
        assert_eq!(first.duration_secs, None);
        assert_eq!(first.title.as_deref(), Some("Live Stream"));
        let second = meta[1].as_ref().unwrap();
        assert_eq!(second.duration_secs, None);
        assert_eq!(second.title.as_deref(), Some("Zero Duration"));
    }

    #[test]
    fn extended_m3u_extinf_without_following_uri_is_dropped() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_playlist(tmp.path(), "radio", "#EXTM3U\n#EXTINF:120,Dangling Entry\n");
        let dir = tmp.path().to_str().unwrap();

        let paths = read_m3u_playlist(dir, "radio").unwrap();
        assert!(paths.is_empty());
        let meta = parse_extm3u_metadata(dir, "radio").unwrap();
        assert!(meta.is_empty());
    }

    #[test]
    fn plain_m3u_parsing_is_unchanged() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_playlist(tmp.path(), "list", "# a comment\nsong1.mp3\n\nsong2.mp3\n");
        let dir = tmp.path().to_str().unwrap();

        let paths = read_m3u_playlist(dir, "list").unwrap();
        assert_eq!(
            paths,
            vec!["song1.mp3".to_string(), "song2.mp3".to_string()]
        );
        // No #EXTM3U header: no extended metadata parsed at all (falls back
        // to the plain M3uPlaylistPlugin path, exactly like before).
        assert!(parse_extm3u_metadata(dir, "list").is_none());
    }

    #[tokio::test]
    async fn listplaylistinfo_uses_extm3u_fallback_only_for_unknown_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let music_dir = tmp.path().join("music");
        let playlist_dir = tmp.path().join("playlists");
        std::fs::create_dir_all(&music_dir).unwrap();
        std::fs::create_dir_all(&playlist_dir).unwrap();

        {
            let db = rmpd_library::Database::open(db_path.to_str().unwrap()).unwrap();
            db.add_song(&rmpd_core::test_utils::make_test_song("song1.flac", 1))
                .unwrap();
        }

        write_playlist(
            &playlist_dir,
            "mixed",
            "#EXTM3U\n#EXTINF:999,Ignored Title\nsong1.flac\n#EXTINF:123,Remote Title\nhttp://example.com/stream.mp3\n",
        );

        let state = AppState::with_all_paths(
            db_path.to_str().unwrap().to_string(),
            music_dir.to_str().unwrap().to_string(),
            playlist_dir.to_str().unwrap().to_string(),
        );

        let resp = handle_listplaylistinfo_command(&state, "mixed", None).await;

        // Library song's own tags win over the playlist's #EXTINF metadata.
        assert!(resp.contains("Title: Track 1"));
        assert!(!resp.contains("Ignored Title"));
        // Remote entry, absent from the DB, falls back to #EXTINF metadata.
        assert!(resp.contains("file: http://example.com/stream.mp3"));
        assert!(resp.contains("Title: Remote Title"));
        assert!(resp.contains("Time: 123"));
    }
}
