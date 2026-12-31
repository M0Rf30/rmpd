// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Database and library browsing command handlers

use tracing::{debug, error};

use crate::helpers;
use crate::response::{Response, ResponseBuilder};
use crate::state::AppState;

/// Strip music directory prefix from absolute path
fn strip_music_dir_prefix<'a>(path: &'a str, music_dir: Option<&str>) -> &'a str {
    if let Some(music_dir) = music_dir {
        // Normalize music_dir to end with /
        let music_dir_with_slash = if music_dir.ends_with('/') {
            music_dir
        } else {
            // Need to handle this case by checking both variants
            if let Some(stripped) = path.strip_prefix(music_dir) {
                return stripped.trim_start_matches('/');
            }
            music_dir
        };

        if let Some(stripped) = path.strip_prefix(music_dir_with_slash) {
            return stripped;
        }
    }
    path
}

/// Maps a database directory-lookup failure to the right ACK code, mirroring
/// MPD's `CommandError.cxx` exception mapping: `DatabaseErrorCode::NOT_FOUND`
/// (a directory that isn't in the database tree) becomes `ACK_ERROR_NO_EXIST`
/// (50), while any other failure (a real SQL/IO error) keeps `ACK_ERROR_SYS`
/// (52) — MPD reserves 52 for genuine `std::system_error` failures, not
/// "not found". `rmpd_library::Database::list_directory`/`walk_recursive`
/// only ever produce the literal `"No such directory"` message for the
/// former; any other message is the latter.
pub(super) fn directory_lookup_ack(command: &str, err: &rmpd_core::error::RmpdError) -> String {
    let msg = err.to_string();
    let msg = msg.strip_prefix("Library error: ").unwrap_or(&msg);
    if msg == "No such directory" {
        ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, command, msg)
    } else {
        ResponseBuilder::error(ACK_ERROR_SYS, 0, command, msg)
    }
}

/// `key: uri` plus `Last-Modified` for each entry of a live listing.
fn live_entries(resp: &mut ResponseBuilder, key: &str, entries: &[rmpd_library::LiveEntry]) {
    for entry in entries {
        resp.field(key, &entry.uri);
        if entry.mtime > 0 {
            resp.field("Last-Modified", format_iso8601_timestamp(entry.mtime));
        }
    }
}

/// `listall`/`listallinfo` lines for every entry under live directory `uri`
/// (`file`/`directory`, plus `Last-Modified` when `info`).
fn live_walk(
    resp: &mut ResponseBuilder,
    live: &rmpd_library::LiveLibrary,
    uri: &str,
    info: bool,
) -> rmpd_core::error::Result<()> {
    live.walk(uri, &mut |entry| {
        let (key, entry) = match entry {
            rmpd_library::LiveWalkEntry::File(e) => ("file", e),
            rmpd_library::LiveWalkEntry::Directory(e) => ("directory", e),
        };
        if info {
            live_entries(resp, key, std::slice::from_ref(entry));
        } else {
            resp.field(key, &entry.uri);
        }
        Ok(())
    })
}

/// `listall`/`listallinfo` of a non-root local path in filesystem mode. A
/// file path lists just that file (`listallinfo` reads its tags).
fn listall_live(live: &rmpd_library::LiveLibrary, uri: &str, info: bool) -> String {
    let cmd = if info { "listallinfo" } else { "listall" };
    let mut resp = ResponseBuilder::new();
    resp.field("directory", uri);
    let Err(e) = live_walk(&mut resp, live, uri, info) else {
        return resp.ok();
    };
    let mut resp = ResponseBuilder::new();
    if info {
        match live.song(uri) {
            Ok(Some(song)) => {
                resp.song(&song, None, None, None);
                return resp.ok();
            }
            Ok(None) => {}
            Err(err) => return ResponseBuilder::error(ACK_ERROR_SYS, 0, cmd, &err.to_string()),
        }
    } else if live.file(uri).is_some() {
        resp.field("file", uri);
        return resp.ok();
    }
    directory_lookup_ack(cmd, &e)
}

/// `lsinfo` of a non-root local path in filesystem mode: the directory read
/// from disk, or the song when `uri` is a file.
async fn lsinfo_live(state: &AppState, uri: &str) -> String {
    let Some(live) = state.live_library.clone() else {
        return internal_error("lsinfo");
    };
    let uri = uri.to_owned();
    let result = tokio::task::spawn_blocking(move || match live.list_directory(&uri) {
        Ok(listing) => {
            let mut resp = ResponseBuilder::new();
            live_entries(&mut resp, "file", &listing.files);
            live_entries(&mut resp, "directory", &listing.directories);
            resp.ok()
        }
        Err(e) => match live.song(&uri) {
            Ok(Some(song)) => {
                let mut resp = ResponseBuilder::new();
                resp.song(&song, None, None, None);
                resp.ok()
            }
            Ok(None) => directory_lookup_ack("lsinfo", &e),
            Err(err) => ResponseBuilder::error(ACK_ERROR_SYS, 0, "lsinfo", &err.to_string()),
        },
    })
    .await;
    result.unwrap_or_else(|_| internal_error("lsinfo"))
}
use super::utils::{
    ACK_ERROR_ARG, ACK_ERROR_NO_EXIST, ACK_ERROR_PLAYLIST_MAX, ACK_ERROR_SYS,
    add_songs_at_position, apply_range, filter_parse_ack, format_iso8601_timestamp, internal_error,
    open_db, parse_filter_args, resolve_add_position, sort_songs,
};

/// Resolve a client-supplied relative URI to a path within `music_dir`,
/// rejecting absolute URIs and `.`/`..` segments (mirrors MPD's
/// `uri_safe_local`), then canonicalizing and bounds-checking the result
/// like `getfingerprint`'s resolver does. If the resolved path does not
/// exist yet, the lexical (non-canonicalized) join is returned so callers
/// can still produce a "no such file" error instead of "malformed" — but
/// only when its deepest existing ancestor canonicalizes inside the music
/// directory. A missing leaf under a symlinked directory that points
/// outside (`link/nonexistent.mp3`) fails closed, so callers never go on to
/// read siblings (e.g. `cover.*`) from outside the music tree.
pub(crate) fn resolve_safe_music_path(
    music_dir: &str,
    uri: &str,
) -> Result<std::path::PathBuf, ()> {
    if !rmpd_core::path::uri_safe_local(uri) {
        return Err(());
    }
    let music_dir_canonical = std::path::PathBuf::from(music_dir)
        .canonicalize()
        .map_err(|_| ())?;
    let path = std::path::PathBuf::from(music_dir).join(uri);
    match path.canonicalize() {
        Ok(canonical) => {
            if canonical.starts_with(&music_dir_canonical) {
                Ok(canonical)
            } else {
                Err(())
            }
        }
        Err(_) => {
            // `ancestors()` yields `path` itself first, which just failed.
            let existing = path
                .ancestors()
                .skip(1)
                .find_map(|a| a.canonicalize().ok())
                .ok_or(())?;
            if existing.starts_with(&music_dir_canonical) {
                Ok(path)
            } else {
                Err(())
            }
        }
    }
}

async fn handle_find_search_core(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
    case_sensitive: bool,
) -> String {
    let cmd = if case_sensitive { "find" } else { "search" };
    let expr = match parse_filter_args(filters, !case_sensitive) {
        Ok(e) => e,
        Err(e) => return filter_parse_ack(cmd, &e),
    };
    let sort = match helpers::parse_sort_arg(sort, cmd) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut songs = match helpers::find_songs(state, expr, cmd).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    match tokio::task::spawn_blocking(move || {
        if let Some((key, descending)) = &sort {
            sort_songs(&mut songs, key, *descending);
        }
        let mut resp = ResponseBuilder::new();
        for song in apply_range(&songs, window) {
            resp.song(song, None, None, None);
        }
        resp.ok()
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error(cmd),
    }
}

pub async fn handle_find_command(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
) -> String {
    handle_find_search_core(state, filters, sort, window, true).await
}

pub async fn handle_search_command(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
) -> String {
    handle_find_search_core(state, filters, sort, window, false).await
}

/// Nested tag-value tree for `list`'s (repeatable) grouping, mirroring
/// MPD's `RecursiveMap<std::string>` (`std::map<std::string,
/// RecursiveMap<std::string>>`): each level groups by one tag type in
/// `names` order (innermost = the requested tag), sorted byte-wise like
/// `std::map` — MPD applies no locale collation here.
#[derive(Default)]
#[allow(clippy::disallowed_types)] // `list ... group` output must be key-ordered
struct TagTree(std::collections::BTreeMap<String, TagTree>);

impl TagTree {
    /// `values[0]` is the set of values for this level's tag (usually one,
    /// but a multi-valued tag fans out into multiple branches, each
    /// continuing with the same remaining `values[1..]`).
    fn insert_path(&mut self, values: &[Vec<&str>]) {
        let Some((first, rest)) = values.split_first() else {
            return;
        };
        let keys: &[&str] = if first.is_empty() { &[""] } else { first };
        for &key in keys {
            self.0.entry(key.to_string()).or_default().insert_path(rest);
        }
    }
}

/// Prints `name: key` for every entry at this level, recursing into deeper
/// levels. `window` restricts only the outermost level (matches MPD, which
/// passes `RangeArg::All()` to every recursive call after the first).
fn print_tag_tree(
    resp: &mut ResponseBuilder,
    names: &[&str],
    tree: &TagTree,
    window: Option<(u32, u32)>,
) {
    let Some((&name, rest_names)) = names.split_first() else {
        return;
    };
    let (start, end) = window.unwrap_or((0, u32::MAX));
    for (i, (key, child)) in tree.0.iter().enumerate() {
        let pos = i as u32;
        if pos < start {
            continue;
        }
        if pos >= end {
            break;
        }
        resp.field(name, key);
        if !rest_names.is_empty() {
            print_tag_tree(resp, rest_names, child, None);
        }
    }
}

/// The values of `name` in a source's `list` entry, with MPD's tag fallback
/// (`albumartist` falls back to `artist`, ...).
fn entry_values<'a>(entry: &'a rmpd_source::TagEntry, name: &str) -> Vec<&'a str> {
    rmpd_core::tag::tag_fallback_chain(name)
        .into_iter()
        .map(|tag| {
            entry
                .iter()
                .filter(|(key, _)| key == tag)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        })
        .find(|values| !values.is_empty())
        .unwrap_or_default()
}

pub async fn handle_list_command(
    state: &AppState,
    tag: &str,
    filters: &[(String, String)],
    groups: &[String],
    window: Option<(u32, u32)>,
) -> String {
    // Deprecated `list file`/`list filename`: lists matching file URIs.
    // Never grouped/sorted in MPD (handle_list_file has no such concept).
    let is_file = tag.eq_ignore_ascii_case("file") || tag.eq_ignore_ascii_case("filename");
    let tag_lower = tag.to_lowercase();
    let mut group_lowers: Vec<String> = Vec::with_capacity(groups.len());
    if !is_file {
        if rmpd_core::song::canonical_tag_name(&tag_lower) == "Unknown" {
            return ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                "list",
                &format!("Unknown tag type: {tag}"),
            );
        }
        for g in groups {
            let gl = g.to_lowercase();
            if rmpd_core::song::canonical_tag_name(&gl) == "Unknown" {
                return ResponseBuilder::error(
                    ACK_ERROR_ARG,
                    0,
                    "list",
                    &format!("Unknown tag type: {g}"),
                );
            }
            if gl == tag_lower || group_lowers.contains(&gl) {
                return ResponseBuilder::error(ACK_ERROR_ARG, 0, "list", "Conflicting group");
            }
            group_lowers.push(gl);
        }
    }

    // `list`'s filter is always parsed case-sensitively, regardless of
    // tag/value casing (MPD hardcodes `fold_case=false` for both call sites
    // in handle_list).
    let expr = if filters.is_empty() {
        None
    } else {
        match parse_filter_args(filters, false) {
            Ok(e) => Some(e),
            Err(e) => return filter_parse_ack("list", &e),
        }
    };

    // Unfiltered, ungrouped `list TAG` (by far the most common form:
    // `list artist`, `list album`) is a `SELECT DISTINCT` over the tag
    // table; it must not materialize every song with all of its tags.
    if expr.is_none() && !is_file && group_lowers.is_empty() {
        let db_state = state.clone();
        let db_tag = tag_lower.clone();
        let database = tokio::task::spawn_blocking(move || {
            open_db(&db_state, "list")?
                .list_tag_values(&db_tag)
                .map_err(|e| {
                    ResponseBuilder::error(ACK_ERROR_SYS, 0, "list", &format!("query error: {e}"))
                })
        });
        let entries = state.sources.tag_entries_on_demand(&tag_lower, &[]);
        let (mut values, entries) = match tokio::join!(database, entries) {
            (Ok(Ok(values)), entries) => (values, entries),
            (Ok(Err(e)), _) => return e,
            (Err(_), _) => return internal_error("list"),
        };
        return match tokio::task::spawn_blocking(move || {
            if !entries.is_empty() {
                values.extend(
                    entries
                        .iter()
                        .flat_map(|e| entry_values(e, &tag_lower))
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned),
                );
                values.sort();
                values.dedup();
            }
            let name = rmpd_core::song::canonical_tag_name(&tag_lower);
            let (start, end) = window.unwrap_or((0, u32::MAX));
            let mut resp = ResponseBuilder::new();
            for value in values
                .drain(..)
                .skip(start as usize)
                .take(end.saturating_sub(start) as usize)
            {
                resp.field(name, value);
            }
            resp.ok()
        })
        .await
        {
            Ok(s) => s,
            Err(_) => internal_error("list"),
        };
    }

    // The songs matching the filter (database and sources), or every
    // database song plus the sources' `list` entries.
    let (songs, entries) = match expr {
        Some(expr) => match helpers::find_songs(state, expr, "list").await {
            Ok(songs) => (songs, Vec::new()),
            Err(e) => return e,
        },
        None => {
            let db_state = state.clone();
            let database = tokio::task::spawn_blocking(move || {
                open_db(&db_state, "list")?.get_all_songs().map_err(|e| {
                    ResponseBuilder::error(ACK_ERROR_SYS, 0, "list", &format!("query error: {e}"))
                })
            });
            let entries = async {
                if is_file {
                    Vec::new()
                } else {
                    state
                        .sources
                        .tag_entries_on_demand(&tag_lower, &group_lowers)
                        .await
                }
            };
            match tokio::join!(database, entries) {
                (Ok(Ok(songs)), entries) => (songs, entries),
                (Ok(Err(e)), _) => return e,
                (Err(_), _) => return internal_error("list"),
            }
        }
    };

    match tokio::task::spawn_blocking(move || {
        let mut resp = ResponseBuilder::new();
        if is_file {
            for song in apply_range(&songs, window) {
                resp.field("file", &song.path);
            }
            return resp.ok();
        }

        // tag_types order: groups first, then the requested tag (the
        // requested tag is always the innermost/leaf level).
        let mut names = group_lowers;
        names.push(tag_lower);

        let mut tree = TagTree::default();
        for song in &songs {
            let value_sets: Vec<Vec<&str>> = names
                .iter()
                .map(|n| song.tag_values_with_fallback(n))
                .collect();
            tree.insert_path(&value_sets);
        }
        // An entry without a value for the listed tag lists nothing.
        for entry in &entries {
            let mut value_sets: Vec<Vec<&str>> =
                names.iter().map(|n| entry_values(entry, n)).collect();
            if let Some(listed) = value_sets.last_mut() {
                listed.retain(|v| !v.is_empty());
                if listed.is_empty() {
                    continue;
                }
            }
            tree.insert_path(&value_sets);
        }

        let display_names: Vec<&str> = names
            .iter()
            .map(|n| rmpd_core::song::canonical_tag_name(n))
            .collect();
        print_tag_tree(&mut resp, &display_names, &tree, window);
        resp.ok()
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error("list"),
    }
}

async fn handle_count_core(
    state: &AppState,
    filters: &[(String, String)],
    group: Option<&str>,
    fold_case: bool,
) -> String {
    let cmd = if fold_case { "searchcount" } else { "count" };
    // MPD validates the group tag before touching the filter/database.
    let group_lower = match group {
        Some(g) => {
            let gl = g.to_lowercase();
            if rmpd_core::song::canonical_tag_name(&gl) == "Unknown" {
                return ResponseBuilder::error(
                    ACK_ERROR_ARG,
                    0,
                    cmd,
                    &format!("Unknown tag type: {g}"),
                );
            }
            Some(gl)
        }
        None => None,
    };

    // Bare "count"/"searchcount" with no filter and no group is an
    // error; "count group TAG" (empty filter, grouped) counts everything.
    if filters.is_empty() && group_lower.is_none() {
        return ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            cmd,
            &format!("too few arguments for \"{cmd}\""),
        );
    }
    // Note: an empty string value is valid (e.g. `count title ""` finds
    // songs with a blank title).

    // `count group TAG` with no filter: aggregate in SQL instead of
    // loading every song. On-demand sources are not counted.
    if filters.is_empty()
        && let Some(group_tag) = group_lower.clone()
    {
        let state = state.clone();
        return match tokio::task::spawn_blocking(move || {
            let db = match open_db(&state, cmd) {
                Ok(d) => d,
                Err(e) => return e,
            };
            let rows = match db.count_by_tag(&group_tag) {
                Ok(r) => r,
                Err(e) => {
                    return ResponseBuilder::error(
                        ACK_ERROR_SYS,
                        0,
                        cmd,
                        &format!("query error: {e}"),
                    );
                }
            };
            let tag_key = rmpd_core::song::canonical_tag_name(&group_tag);
            let mut resp = ResponseBuilder::new();
            for (value, count, playtime) in &rows {
                resp.field(tag_key, value);
                resp.field("songs", count);
                resp.field("playtime", playtime.floor() as u64);
            }
            resp.ok()
        })
        .await
        {
            Ok(s) => s,
            Err(_) => internal_error(cmd),
        };
    }

    let expr = match parse_filter_args(filters, fold_case) {
        Ok(e) => e,
        Err(e) => return filter_parse_ack(cmd, &e),
    };
    let songs = match helpers::find_songs(state, expr, cmd).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    match tokio::task::spawn_blocking(move || {
        let mut resp = ResponseBuilder::new();

        if let Some(group_tag) = group_lower.as_deref() {
            // Group by specified tag — sorted output to match MPD
            use std::collections::HashMap;
            let mut groups: HashMap<String, (usize, f64)> = HashMap::new();
            for song in &songs {
                let vals = song.tag_values_with_fallback(group_tag);
                let vals: Vec<&str> = if vals.is_empty() { vec![""] } else { vals };
                for group_value in vals {
                    let entry = groups.entry(group_value.to_string()).or_insert((0, 0.0));
                    entry.0 += 1;
                    if let Some(duration) = song.duration {
                        entry.1 += duration.as_secs_f64();
                    }
                }
            }
            // Sort by tag value (MPD uses std::map which sorts lexicographically)
            let mut sorted: Vec<_> = groups.into_iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            let tag_key = rmpd_core::song::canonical_tag_name(group_tag);
            for (value, (count, playtime)) in &sorted {
                resp.field(tag_key, value);
                resp.field("songs", count);
                resp.field("playtime", playtime.floor() as u64);
            }
        } else {
            // No grouping - return totals
            // Sum fractional seconds, then truncate (MPD uses duration_cast<seconds> = truncation)
            let total_duration: u64 = songs
                .iter()
                .filter_map(|s| s.duration)
                .map(|d| d.as_secs_f64())
                .sum::<f64>()
                .floor() as u64;
            resp.field("songs", songs.len());
            resp.field("playtime", total_duration);
        }

        resp.ok()
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error(cmd),
    }
}

pub async fn handle_count_command(
    state: &AppState,
    filters: &[(String, String)],
    group: Option<&str>,
) -> String {
    handle_count_core(state, filters, group, false).await
}

pub async fn handle_update_command(state: &AppState, path: Option<&str>, discard: bool) -> String {
    let cmd = if discard { "rescan" } else { "update" };
    if state.db_path.is_none() {
        return ResponseBuilder::error(ACK_ERROR_SYS, 0, cmd, "database not configured");
    }
    if let Some(proxy) = state.database_proxy.as_deref() {
        // The server owns the files: it scans, and the mirror follows.
        state.spawn_source_sync();
        let path = path.filter(|p| *p != "/").unwrap_or("");
        return match crate::proxy::forward_update(proxy, cmd, path).await {
            Ok(job_id) => {
                let mut resp = ResponseBuilder::new();
                resp.field("updating_db", job_id);
                resp.ok()
            }
            Err(crate::proxy::ProxyError::Ack { code, message, .. }) => {
                ResponseBuilder::error(code, 0, cmd, &message)
            }
            Err(e) => ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                cmd,
                &format!("database server unavailable: {e}"),
            ),
        };
    }
    let Some(music_dir) = state.music_dir.as_deref() else {
        return ResponseBuilder::error(ACK_ERROR_SYS, 0, cmd, "music directory not configured");
    };

    // Backward-compat aliases for "the whole music directory" (MPD 0.15).
    let path = match path {
        Some(p) if !p.is_empty() && p != "/" => p,
        _ => "",
    };
    if !path.is_empty() {
        if !rmpd_core::path::uri_safe_local(path) {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, cmd, "Malformed path");
        }
        if !std::path::Path::new(music_dir).join(path).exists() {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, cmd, "No such directory");
        }
    }

    // Also sync enabled music sources.
    state.spawn_source_sync();

    match state.spawn_library_update_at(discard, Some(path)).await {
        Some(job_id) => {
            let mut resp = ResponseBuilder::new();
            resp.field("updating_db", job_id);
            resp.ok()
        }
        None => ResponseBuilder::error(ACK_ERROR_SYS, 0, cmd, "database not configured"),
    }
}

/// Derive a plausible cover filename from a MIME type, for the synthetic
/// `file` field on source-backed (remote) albumart responses where there is
/// no real on-disk directory to report a filename from.
fn synth_cover_filename(uri: &str, mime_type: &str) -> String {
    let ext = match mime_type {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    };
    match uri.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/cover.{ext}"),
        None => format!("cover.{ext}"),
    }
}

/// Key for the per-song artwork cache: the canonicalized path *relative to the
/// music directory* (what `songs.path` stores, and what the `artwork` table's
/// foreign key references), falling back to the request URI.
fn local_cache_key(music_dir: &str, absolute_path: &str, uri: &str) -> String {
    std::path::Path::new(music_dir)
        .canonicalize()
        .ok()
        .and_then(|root| {
            std::path::Path::new(absolute_path)
                .strip_prefix(root)
                .ok()
                .map(|rel| rel.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| uri.to_string())
}

/// What the remote-artwork cache decided for a song (see
/// [`remote_artwork_for`]).
enum RemoteStep {
    /// Nothing to do: no usable metadata, or embedded art exists.
    Skip,
    /// Cached image bytes and MIME type.
    Cached(Vec<u8>, String),
    /// A still-valid negative cache entry.
    Miss,
    /// Not cached: ask the providers (song, cache key).
    Fetch(Box<rmpd_core::song::Song>, String),
}

/// Cover art from the configured `[[artwork]]` providers, used by `albumart`
/// and `readpicture` when a local song has no cover file / embedded picture.
///
/// Results — hits and misses alike — are cached per album in the artwork
/// database, so providers are asked at most once per album per negative-cache
/// window (7 days for a definitive miss, 10 minutes for a transient failure).
/// `embedded`, when given as `(cache_key, absolute_path)`, makes the lookup
/// yield nothing if the file has an embedded picture (used by `albumart`,
/// which does not itself serve embedded art).
async fn remote_artwork_for(
    state: &AppState,
    uri: &str,
    command: &'static str,
    embedded: Option<(String, String)>,
) -> Option<(Vec<u8>, String)> {
    if state.artwork.is_empty() {
        return None;
    }
    let step = {
        let state = state.clone();
        let uri = uri.to_string();
        tokio::task::spawn_blocking(move || {
            let db = open_db(&state, command).ok()?;
            let song = state
                .lookup_songs(Some(&db), std::slice::from_ref(&uri))
                .pop()
                .flatten()?;
            let key = rmpd_plugin::artwork_cache_key(&song)?;
            let extractor = rmpd_library::AlbumArtExtractor::new(db);
            if let Some((cache_key, absolute_path)) = embedded
                && matches!(
                    extractor.extract_and_cache(&cache_key, &absolute_path),
                    Ok(Some(_))
                )
            {
                return Some(RemoteStep::Skip);
            }
            Some(
                match extractor.remote_cached(&key, rmpd_library::unix_now()) {
                    Ok(rmpd_library::RemoteArtState::Hit(data, mime)) => {
                        RemoteStep::Cached(data, mime)
                    }
                    Ok(rmpd_library::RemoteArtState::KnownMiss) => RemoteStep::Miss,
                    _ => RemoteStep::Fetch(Box::new(song), key),
                },
            )
        })
        .await
        .ok()??
    };
    match step {
        RemoteStep::Skip | RemoteStep::Miss => None,
        RemoteStep::Cached(data, mime) => Some((data, mime)),
        RemoteStep::Fetch(song, key) => {
            let outcome = state.artwork.resolve(&song).await;
            let state = state.clone();
            tokio::task::spawn_blocking(move || {
                let extractor =
                    rmpd_library::AlbumArtExtractor::new(open_db(&state, command).ok()?);
                let (stored, found) = match outcome {
                    rmpd_plugin::ArtworkOutcome::Found(data, mime) => (
                        extractor.store_remote_hit(&key, &data, &mime),
                        Some((data, mime)),
                    ),
                    rmpd_plugin::ArtworkOutcome::NotFound => {
                        (extractor.store_remote_miss(&key, false), None)
                    }
                    rmpd_plugin::ArtworkOutcome::Unavailable => {
                        (extractor.store_remote_miss(&key, true), None)
                    }
                };
                if let Err(e) = stored {
                    tracing::warn!("could not cache remote artwork for {key}: {e}");
                }
                found
            })
            .await
            .ok()
            .flatten()
        }
    }
}

/// [`remote_artwork_for`] sliced to the chunk at `offset`.
async fn remote_artwork_chunk(
    state: &AppState,
    uri: &str,
    command: &'static str,
    embedded: Option<(String, String)>,
    offset: usize,
    binary_limit: usize,
) -> Option<rmpd_library::ArtLookup<rmpd_library::ArtworkData>> {
    let (data, mime) = remote_artwork_for(state, uri, command, embedded).await?;
    Some(rmpd_library::slice_artwork(
        &data,
        &mime,
        offset,
        binary_limit,
    ))
}

/// `readpicture` fallback when a local file has no embedded picture: the
/// remote providers' art if any, else an empty OK (MPD semantics).
async fn readpicture_remote_or_empty(
    state: &AppState,
    uri: &str,
    offset: usize,
    binary_limit: usize,
) -> Response {
    match remote_artwork_chunk(state, uri, "readpicture", None, offset, binary_limit).await {
        Some(rmpd_library::ArtLookup::Found(artwork)) => {
            let mut resp = ResponseBuilder::new();
            resp.field("size", artwork.total_size);
            resp.field("type", &artwork.mime_type);
            resp.binary_field("binary", &artwork.data);
            Response::Binary(resp.to_binary_response())
        }
        Some(rmpd_library::ArtLookup::OffsetTooLarge) => Response::Text(ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            "readpicture",
            "Bad file offset",
        )),
        Some(rmpd_library::ArtLookup::NotFound) | None => {
            Response::Text(ResponseBuilder::new().ok())
        }
    }
}

pub async fn handle_albumart_command(
    state: &AppState,
    uri: &str,
    offset: usize,
    binary_limit: usize,
) -> Response {
    debug!("albumart command: uri=[{}], offset={}", uri, offset);
    let cue_audio = state.mirrored_cue_audio(uri).await;
    let uri = cue_audio.as_deref().unwrap_or(uri);

    // Source-backed mount-style paths (e.g. `alarm-music/…`): artwork is fetched
    // from the source server (once) and cached locally — never read from a file.
    if state.sources.owns_path(uri) {
        let state_open = state.clone();
        let db = match tokio::task::spawn_blocking(move || open_db(&state_open, "albumart")).await {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => return Response::Text(e),
            Err(_) => {
                return Response::Text(internal_error("albumart"));
            }
        };

        let uri_owned = uri.to_string();
        let (extractor, is_cached) = match tokio::task::spawn_blocking(move || {
            let extractor = rmpd_library::AlbumArtExtractor::new(db);
            let cached = extractor.is_cached(&uri_owned);
            (extractor, cached)
        })
        .await
        {
            Ok(v) => v,
            Err(_) => {
                return Response::Text(internal_error("albumart"));
            }
        };

        let extractor = if !is_cached && let Ok(Some(bytes)) = state.sources.cover_art(uri).await {
            let uri_owned = uri.to_string();
            match tokio::task::spawn_blocking(move || {
                let _ = extractor.cache_external(&uri_owned, &bytes);
                extractor
            })
            .await
            {
                Ok(e) => e,
                Err(_) => {
                    return Response::Text(internal_error("albumart"));
                }
            }
        } else {
            extractor
        };

        let uri_owned = uri.to_string();
        return match tokio::task::spawn_blocking(move || {
            extractor.get_artwork(&uri_owned, "", offset, binary_limit)
        })
        .await
        {
            Ok(Ok(rmpd_library::ArtLookup::Found(artwork))) => {
                let file_field = synth_cover_filename(uri, &artwork.mime_type);
                let mut resp = ResponseBuilder::new();
                resp.field("file", &file_field);
                resp.field("size", artwork.total_size);
                resp.binary_field("binary", &artwork.data);
                Response::Binary(resp.to_binary_response())
            }
            Ok(Ok(rmpd_library::ArtLookup::NotFound)) => Response::Text(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "albumart",
                "No file exists",
            )),
            Ok(Ok(rmpd_library::ArtLookup::OffsetTooLarge)) => Response::Text(
                ResponseBuilder::error(ACK_ERROR_ARG, 0, "albumart", "Offset too large"),
            ),
            Ok(Err(_)) => Response::Text(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "albumart",
                "No file exists",
            )),
            Err(_) => Response::Text(internal_error("albumart")),
        };
    }

    // Local files: `albumart` only looks at a standalone cover image
    // (cover.png/.jpg/.jxl/.webp) in the song's directory — it never reads
    // embedded tag pictures. That's `readpicture`'s job.
    let music_dir = match &state.music_dir {
        Some(d) => d.clone(),
        None => {
            return Response::Text(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "albumart",
                "music directory not configured",
            ));
        }
    };
    let path = match resolve_safe_music_path(&music_dir, uri) {
        Ok(p) => p,
        Err(()) => {
            return Response::Text(ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                "albumart",
                "Malformed URI",
            ));
        }
    };
    let dir = match path.parent() {
        Some(d) => d.to_path_buf(),
        None => {
            return Response::Text(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "albumart",
                "No file exists",
            ));
        }
    };
    let uri_dir = uri.rsplit_once('/').map(|(d, _)| d.to_string());
    // Remote provider fallback (only when `[[artwork]]` providers are
    // configured): skipped when the file carries an embedded picture.
    let embedded = (!state.artwork.is_empty()).then(|| {
        let absolute = path.to_string_lossy().into_owned();
        (local_cache_key(&music_dir, &absolute, uri), absolute)
    });

    let music_dir_for_cover = music_dir.clone();
    match tokio::task::spawn_blocking(move || {
        rmpd_library::find_external_cover(
            std::path::Path::new(&music_dir_for_cover),
            &dir,
            offset,
            binary_limit,
        )
    })
    .await
    {
        Ok(rmpd_library::ArtLookup::Found(art)) => {
            let file_field = match &uri_dir {
                Some(d) => format!("{d}/{}", art.filename),
                None => art.filename.to_string(),
            };
            let mut resp = ResponseBuilder::new();
            resp.field("file", &file_field);
            resp.field("size", art.total_size);
            resp.binary_field("binary", &art.data);
            Response::Binary(resp.to_binary_response())
        }
        Ok(rmpd_library::ArtLookup::NotFound) => {
            match remote_artwork_chunk(state, uri, "albumart", embedded, offset, binary_limit).await
            {
                Some(rmpd_library::ArtLookup::Found(artwork)) => {
                    let file_field = synth_cover_filename(uri, &artwork.mime_type);
                    let mut resp = ResponseBuilder::new();
                    resp.field("file", &file_field);
                    resp.field("size", artwork.total_size);
                    resp.binary_field("binary", &artwork.data);
                    Response::Binary(resp.to_binary_response())
                }
                Some(rmpd_library::ArtLookup::OffsetTooLarge) => Response::Text(
                    ResponseBuilder::error(ACK_ERROR_ARG, 0, "albumart", "Offset too large"),
                ),
                Some(rmpd_library::ArtLookup::NotFound) | None => Response::Text(
                    ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "albumart", "No file exists"),
                ),
            }
        }
        Ok(rmpd_library::ArtLookup::OffsetTooLarge) => Response::Text(ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            "albumart",
            "Offset too large",
        )),
        Err(_) => Response::Text(internal_error("albumart")),
    }
}

pub async fn handle_readpicture_command(
    state: &AppState,
    uri: &str,
    offset: usize,
    binary_limit: usize,
) -> Response {
    // readpicture returns embedded pictures from audio files.
    // Unlike albumart: file-not-found -> "No such song", no picture -> OK (empty)
    let cue_audio = state.mirrored_cue_audio(uri).await;
    let uri = cue_audio.as_deref().unwrap_or(uri);
    let state_open = state.clone();
    let db = match tokio::task::spawn_blocking(move || open_db(&state_open, "readpicture")).await {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => return Response::Text(e),
        Err(_) => {
            return Response::Text(internal_error("readpicture"));
        }
    };

    // Source-backed mount-style paths: serve the cached server cover art; "no
    // art" is an empty OK (matching readpicture semantics), not an error.
    if state.sources.owns_path(uri) {
        let uri_owned = uri.to_string();
        let (extractor, is_cached) = match tokio::task::spawn_blocking(move || {
            let extractor = rmpd_library::AlbumArtExtractor::new(db);
            let cached = extractor.is_cached(&uri_owned);
            (extractor, cached)
        })
        .await
        {
            Ok(v) => v,
            Err(_) => {
                return Response::Text(internal_error("readpicture"));
            }
        };

        let extractor = if !is_cached && let Ok(Some(bytes)) = state.sources.cover_art(uri).await {
            let uri_owned = uri.to_string();
            match tokio::task::spawn_blocking(move || {
                let _ = extractor.cache_external(&uri_owned, &bytes);
                extractor
            })
            .await
            {
                Ok(e) => e,
                Err(_) => {
                    return Response::Text(internal_error("readpicture"));
                }
            }
        } else {
            extractor
        };

        let uri_owned = uri.to_string();
        return match tokio::task::spawn_blocking(move || {
            extractor.get_artwork(&uri_owned, "", offset, binary_limit)
        })
        .await
        {
            Ok(Ok(rmpd_library::ArtLookup::Found(artwork))) => {
                let mut resp = ResponseBuilder::new();
                resp.field("size", artwork.total_size);
                resp.field("type", &artwork.mime_type);
                resp.binary_field("binary", &artwork.data);
                Response::Binary(resp.to_binary_response())
            }
            Ok(Ok(rmpd_library::ArtLookup::NotFound)) => {
                Response::Text(ResponseBuilder::new().ok())
            }
            Ok(Err(_)) => Response::Text(ResponseBuilder::new().ok()),
            Ok(Ok(rmpd_library::ArtLookup::OffsetTooLarge)) => Response::Text(
                ResponseBuilder::error(ACK_ERROR_ARG, 0, "readpicture", "Bad file offset"),
            ),
            Err(_) => Response::Text(internal_error("readpicture")),
        };
    }

    let music_dir = match &state.music_dir {
        Some(d) => d.clone(),
        None => {
            return Response::Text(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "readpicture",
                "music directory not configured",
            ));
        }
    };
    let absolute_path = match resolve_safe_music_path(&music_dir, uri) {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(()) => {
            return Response::Text(ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                "readpicture",
                "Malformed URI",
            ));
        }
    };

    // Key the artwork cache by the canonicalized path *relative to the music
    // directory*: that is what `songs.path` stores, and the `artwork` table has
    // a foreign key on it. Canonicalizing first still makes differing URI
    // spellings (symlinks, `.`/`..` already rejected by resolve_safe_music_path)
    // share one cache entry.
    let cache_key = local_cache_key(&music_dir, &absolute_path, uri);
    let absolute_path_for_check = absolute_path.clone();
    match tokio::task::spawn_blocking(move || {
        let extractor = rmpd_library::AlbumArtExtractor::new(db);
        extractor.get_artwork(&cache_key, &absolute_path, offset, binary_limit)
    })
    .await
    {
        Ok(Ok(rmpd_library::ArtLookup::Found(artwork))) => {
            let mut resp = ResponseBuilder::new();
            resp.field("size", artwork.total_size);
            resp.field("type", &artwork.mime_type);
            resp.binary_field("binary", &artwork.data);
            Response::Binary(resp.to_binary_response())
        }
        Ok(Ok(rmpd_library::ArtLookup::NotFound)) => {
            // File exists but no embedded picture: try the remote providers,
            // else an empty OK.
            readpicture_remote_or_empty(state, uri, offset, binary_limit).await
        }
        Ok(Ok(rmpd_library::ArtLookup::OffsetTooLarge)) => Response::Text(ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            "readpicture",
            "Bad file offset",
        )),
        Ok(Err(_)) => {
            // Check if the file actually exists
            // If it does, treat the error as "no embedded picture" -> remote
            // providers / empty OK. If it doesn't, return "No such song".
            if std::path::Path::new(&absolute_path_for_check).exists() {
                readpicture_remote_or_empty(state, uri, offset, binary_limit).await
            } else {
                Response::Text(ResponseBuilder::error(
                    ACK_ERROR_NO_EXIST,
                    0,
                    "readpicture",
                    "No such song",
                ))
            }
        }
        Err(_) => Response::Text(internal_error("readpicture")),
    }
}

// Queue inspection
pub async fn handle_currentsong_command(state: &AppState) -> String {
    let status = state.status.read().await;
    let queue = state.queue.read().await;

    if let Some(current) = status.current_song
        && let Some(item) = queue.get(current.position)
    {
        let mut resp = ResponseBuilder::new();
        // For remote streams, surface the live ICY "now playing" title as Title.
        if rmpd_core::path::is_uri(item.song.path.as_str())
            && let Some(title) = state.stream_title.read().await.clone()
        {
            let mut song = (*item.song).clone();
            if let Some(slot) = song.tags.iter_mut().find(|(k, _)| k == "title") {
                slot.1 = title;
            } else {
                song.tags.push((std::borrow::Cow::Borrowed("title"), title));
            }
            resp.song(&song, Some(current.position), Some(current.id), item.range);
        } else {
            resp.song(
                &item.song,
                Some(current.position),
                Some(current.id),
                item.range,
            );
        }
        return resp.ok();
    }

    // No current song
    ResponseBuilder::new().ok()
}

/// `lsinfo` under an [`rmpd_source::SyncPolicy::OnDemand`] mount: delegate to
/// `MusicSource::browse` instead of the database.
async fn lsinfo_on_demand(state: &AppState, path: &str) -> String {
    let sources = state.sources.clone();
    let path = path.to_owned();
    // Spawned so the (non-Sync) async_trait future does not leak into the
    // caller's future bounds.
    let result = tokio::spawn(async move { sources.browse_on_demand(&path).await }).await;
    match result {
        Ok(Some(Ok(entries))) => {
            let mut resp = ResponseBuilder::new();
            for entry in &entries {
                match entry {
                    rmpd_source::SourceEntry::Song(song) => {
                        resp.song(song, None, None, None);
                    }
                    rmpd_source::SourceEntry::Dir(dir) => {
                        resp.field("directory", dir);
                    }
                }
            }
            resp.ok()
        }
        Ok(Some(Err(e))) => ResponseBuilder::error(ACK_ERROR_SYS, 0, "lsinfo", &e.to_string()),
        Ok(None) => ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "lsinfo", "No such directory"),
        Err(_) => internal_error("lsinfo"),
    }
}

// Browsing commands
pub async fn handle_lsinfo_command(state: &AppState, path: Option<&str>) -> String {
    // A path under an on-demand source mount is answered by the source itself.
    if let Some(p) = path
        && state
            .sources
            .owning_source(p)
            .is_some_and(|s| s.sync_policy() == rmpd_source::SyncPolicy::OnDemand)
    {
        return lsinfo_on_demand(state, p).await;
    }
    if let Some(p) = path
        && !p.is_empty()
        && p != "/"
        && state.live_for(p).is_some()
    {
        return lsinfo_live(state, p).await;
    }
    let state = state.clone();
    let path = path.map(|s| s.to_string());
    match tokio::task::spawn_blocking(move || {
        let path = path.as_deref();
        let db = match open_db(&state, "lsinfo") {
            Ok(d) => d,
            Err(e) => return e,
        };

        let path_str = path.unwrap_or("");
        let music_dir = state.music_dir.as_deref();
        // Filesystem mode: the root shows `music_directory` read from disk,
        // next to the source mounts the database (now holding no local
        // songs) still lists.
        let live_root = if path_str.is_empty() || path_str == "/" {
            state
                .live_library
                .as_deref()
                .and_then(|live| match live.list_directory("") {
                    Ok(listing) => Some(listing),
                    Err(e) => {
                        tracing::warn!("cannot list music directory: {e}");
                        None
                    }
                })
        } else {
            None
        };

        // Directory listing takes priority over an exact-path song match: an
        // embedded-cue FLAC (`rmpd_library::embedded_cue`) is both a plain
        // song row AND a virtual container directory of the same name, and
        // browsing into it (following the `directory:` entry `lsinfo`
        // reported for its parent) must show the cue-derived tracks, not the
        // whole file's own info a second time.
        match db.list_directory(path_str) {
            Ok(listing) => {
                let mut resp = ResponseBuilder::new();

                // Songs first, then directories (matches MPD's lsinfo output order)
                if let Some(live) = &live_root {
                    live_entries(&mut resp, "file", &live.files);
                }
                for song in &listing.songs {
                    let display_path = strip_music_dir_prefix(song.path.as_str(), music_dir);
                    let mut display_song = song.clone();
                    display_song.path = display_path.into();
                    resp.song(&display_song, None, None, None);
                }
                if let Some(live) = &live_root {
                    live_entries(&mut resp, "directory", &live.directories);
                }
                for (dir, mtime) in &listing.directories {
                    let display_dir = strip_music_dir_prefix(dir, music_dir);
                    resp.field("directory", display_dir);
                    if *mtime > 0 {
                        let ts = format_iso8601_timestamp(*mtime);
                        resp.field("Last-Modified", &ts);
                    }
                }

                // On-demand sources are never mirrored into the database, so
                // surface their mount points at the root explicitly.
                if path_str.is_empty() || path_str == "/" {
                    for source in state.sources.iter() {
                        if source.sync_policy() == rmpd_source::SyncPolicy::OnDemand {
                            resp.field("directory", source.name());
                        }
                    }
                }

                // For root directory, also list playlists (read from filesystem, matching MPD behavior)
                if (path_str.is_empty() || path_str == "/")
                    && let Some(playlist_dir) = &state.playlist_dir
                {
                    let entries =
                        super::playlists::list_stored_playlists(playlist_dir).unwrap_or_default();
                    for (name, mtime) in &entries {
                        resp.field("playlist", name);
                        let timestamp_str = format_iso8601_timestamp(*mtime);
                        resp.field("Last-Modified", &timestamp_str);
                    }
                }

                resp.ok()
            }
            Err(e) => {
                // Not a directory (or nothing at all at this path): matching
                // MPD, `lsinfo <file>` returns just that file's info.
                if !path_str.is_empty()
                    && path_str != "/"
                    && let Ok(Some(song)) = db.get_song_by_path(path_str)
                {
                    let mut resp = ResponseBuilder::new();
                    let display_path = strip_music_dir_prefix(song.path.as_str(), music_dir);
                    let mut display_song = song.clone();
                    display_song.path = display_path.into();
                    resp.song(&display_song, None, None, None);
                    return resp.ok();
                }
                directory_lookup_ack("lsinfo", &e)
            }
        }
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error("lsinfo"),
    }
}

pub async fn handle_listall_command(state: &AppState, path: Option<&str>) -> String {
    let state = state.clone();
    let path = path.map(|s| s.to_string());
    match tokio::task::spawn_blocking(move || {
        let path = path.as_deref();
        let path_str = path.unwrap_or("");
        let is_specific_path = !path_str.is_empty() && path_str != "/";
        if is_specific_path && let Some(live) = state.live_for(path_str) {
            return listall_live(live, path_str, false);
        }
        let db = match open_db(&state, "listall") {
            Ok(d) => d,
            Err(e) => return e,
        };

        let mut resp = ResponseBuilder::new();

        if is_specific_path {
            resp.field("directory", path_str);
        } else if let Some(live) = state.live_library.as_deref()
            && let Err(e) = live_walk(&mut resp, live, "", false)
        {
            tracing::warn!("cannot list music directory: {e}");
        }

        let result = db.walk_recursive(path_str, &mut |entry| {
            match entry {
                rmpd_library::WalkEntry::Song(song) => {
                    resp.field("file", &song.path);
                }
                rmpd_library::WalkEntry::Directory(dir, _mtime) => {
                    resp.field("directory", dir);
                }
            }
            Ok(())
        });

        match result {
            Ok(()) => resp.ok(),
            Err(e) => {
                // Not a directory (or nothing at all at this path): matching
                // MPD, a plain file path returns just that file entry. See
                // `handle_lsinfo_command`'s comment for why the directory
                // check comes first (an embedded-cue container is both).
                if is_specific_path && let Ok(Some(song)) = db.get_song_by_path(path_str) {
                    let mut resp = ResponseBuilder::new();
                    resp.field("file", &song.path);
                    return resp.ok();
                }
                directory_lookup_ack("listall", &e)
            }
        }
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error("listall"),
    }
}

pub async fn handle_listallinfo_command(state: &AppState, path: Option<&str>) -> String {
    let state = state.clone();
    let path = path.map(|s| s.to_string());
    match tokio::task::spawn_blocking(move || {
        let path = path.as_deref();
        let path_str = path.unwrap_or("");
        let is_specific_path = !path_str.is_empty() && path_str != "/";
        if is_specific_path && let Some(live) = state.live_for(path_str) {
            return listall_live(live, path_str, true);
        }
        let db = match open_db(&state, "listallinfo") {
            Ok(d) => d,
            Err(e) => return e,
        };

        let mut resp = ResponseBuilder::new();

        if is_specific_path {
            resp.field("directory", path_str);
            if let Ok(Some(mtime)) = db.get_directory_mtime(path_str)
                && mtime > 0
            {
                resp.field("Last-Modified", format_iso8601_timestamp(mtime));
            }
        } else if let Some(live) = state.live_library.as_deref()
            && let Err(e) = live_walk(&mut resp, live, "", true)
        {
            tracing::warn!("cannot list music directory: {e}");
        }

        let result = db.walk_recursive(path_str, &mut |entry| {
            match entry {
                rmpd_library::WalkEntry::Song(song) => {
                    resp.song(song, None, None, None);
                }
                rmpd_library::WalkEntry::Directory(dir, mtime) => {
                    resp.field("directory", dir);
                    if mtime > 0 {
                        resp.field("Last-Modified", format_iso8601_timestamp(mtime));
                    }
                }
            }
            Ok(())
        });

        match result {
            Ok(()) => resp.ok(),
            Err(e) => {
                if is_specific_path && let Ok(Some(song)) = db.get_song_by_path(path_str) {
                    let mut resp = ResponseBuilder::new();
                    resp.song(&song, None, None, None);
                    return resp.ok();
                }
                directory_lookup_ack("listallinfo", &e)
            }
        }
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error("listallinfo"),
    }
}

async fn handle_match_add_core(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
    position: Option<crate::parser::InsertPosition>,
    case_sensitive: bool,
) -> String {
    let cmd = if case_sensitive {
        "findadd"
    } else {
        "searchadd"
    };
    let expr = match parse_filter_args(filters, !case_sensitive) {
        Ok(e) => e,
        Err(e) => return filter_parse_ack(cmd, &e),
    };
    let sort = match helpers::parse_sort_arg(sort, cmd) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut songs = match helpers::find_songs(state, expr, cmd).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Some((key, descending)) = sort {
        songs = match tokio::task::spawn_blocking(move || {
            sort_songs(&mut songs, &key, descending);
            songs
        })
        .await
        {
            Ok(s) => s,
            Err(_) => return internal_error(cmd),
        };
    }

    let position = match resolve_add_position(state, position, cmd).await {
        Ok(p) => p,
        Err(e) => return e,
    };

    let windowed = apply_range(&songs, window).to_vec();
    let queue_len = state.queue.read().await.len() as u32;
    if queue_len + windowed.len() as u32 > state.max_playlist_length {
        return ResponseBuilder::error(
            ACK_ERROR_PLAYLIST_MAX,
            0,
            cmd,
            "playlist is at the max size",
        );
    }
    match add_songs_at_position(state, windowed, position, cmd).await {
        Ok(()) => ResponseBuilder::new().ok(),
        Err(e) => e,
    }
}

pub async fn handle_searchadd_command(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
    position: Option<crate::parser::InsertPosition>,
) -> String {
    handle_match_add_core(state, filters, sort, window, position, false).await
}

pub async fn handle_findadd_command(
    state: &AppState,
    filters: &[(String, String)],
    sort: Option<&str>,
    window: Option<(u32, u32)>,
    position: Option<crate::parser::InsertPosition>,
) -> String {
    handle_match_add_core(state, filters, sort, window, position, true).await
}

pub async fn handle_listfiles_command(state: &AppState, uri: Option<&str>) -> String {
    let path = uri.unwrap_or("");
    // Prefer filesystem listing (like MPD) to show all files with size.
    if let Some(music_dir) = state.music_dir.as_deref() {
        // Safety: reject absolute paths and `..` segments (MPD's
        // `uri_safe_local`). Must happen before joining, since `Path::join`
        // discards `music_dir` entirely when `path` is absolute.
        if !path.is_empty() && !rmpd_core::path::uri_safe_local(path) {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "listfiles", "Malformed URI");
        }

        let path_owned = path.to_string();
        let full_path = if path.is_empty() {
            std::path::PathBuf::from(music_dir)
        } else {
            // Canonicalize and bounds-check: a symlinked directory pointing
            // outside the music directory must not be listed. A rejected
            // path gets the error a missing one would, so the response does
            // not reveal what lies outside.
            match resolve_safe_music_path(music_dir, path) {
                Ok(p) => p,
                Err(()) => {
                    return ResponseBuilder::error(
                        ACK_ERROR_SYS,
                        0,
                        "listfiles",
                        &format!("Failed to open {path}: No such file or directory"),
                    );
                }
            }
        };

        let fs_result = tokio::task::spawn_blocking(move || {
            match std::fs::read_dir(&full_path) {
                Ok(entries) => {
                    let mut resp = ResponseBuilder::new();
                    // MPD streams entries in readdir order with dirs and files
                    // interleaved — no sorting, no separation.
                    for entry in entries.flatten() {
                        let name = match entry.file_name().into_string() {
                            Ok(n) => n,
                            Err(_) => continue, // skip non-UTF8 names
                        };
                        // Skip hidden files and special entries (MPD skips . and ..)
                        if name.starts_with('.') {
                            continue;
                        }
                        // Skip names containing newlines (MPD does this)
                        if name.contains('\n') {
                            continue;
                        }
                        let meta = match entry.metadata() {
                            Ok(m) => m,
                            Err(_) => continue,
                        };

                        if meta.is_file() {
                            resp.field("file", &name);
                            resp.field("size", meta.len());
                        } else if meta.is_dir() {
                            resp.field("directory", &name);
                        } else {
                            continue;
                        }

                        if let Ok(mtime) = meta.modified() {
                            let ts = format_iso8601_timestamp(
                                mtime
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs() as i64,
                            );
                            resp.field("Last-Modified", &ts);
                        }
                    }
                    Some(resp.ok())
                }
                Err(e) => {
                    // If not found or not a directory, return MPD-style error immediately
                    // MPD uses ACK_ERROR_SYS (52) with message format:
                    // "Failed to open {path}: {os error}"
                    if !path_owned.is_empty() {
                        Some(ResponseBuilder::error(
                            52, // ACK_ERROR_SYS
                            0,
                            "listfiles",
                            // Strip the " (os error N)" suffix from Rust's error message.
                            // Report the client's relative path, never the
                            // absolute music directory.
                            &format!(
                                "Failed to open {}: {}",
                                path_owned,
                                e.to_string().split(" (os error ").next().unwrap_or(""),
                            ),
                        ))
                    } else {
                        // For empty path (root), fall through to DB-based listing
                        None
                    }
                }
            }
        })
        .await;

        match fs_result {
            Ok(Some(resp)) => return resp,
            Ok(None) => {} // For empty path (root), fall through to DB-based listing
            Err(_) => {
                return internal_error("listfiles");
            }
        }
    }

    // Fallback: use database listing when music_dir is not available
    let state_db = state.clone();
    let path_owned = path.to_string();
    let music_dir_owned = state.music_dir.clone();
    match tokio::task::spawn_blocking(move || {
        let db = match open_db(&state_db, "listfiles") {
            Ok(d) => d,
            Err(e) => return e,
        };
        match db.list_directory(&path_owned) {
            Ok(listing) => {
                let mut resp = ResponseBuilder::new();
                let music_dir = music_dir_owned.as_deref();
                // MPD emits directories before files in listfiles
                for (dir, mtime) in &listing.directories {
                    let display_dir = strip_music_dir_prefix(dir, music_dir);
                    let basename = display_dir.rsplit('/').next().unwrap_or(display_dir);
                    resp.field("directory", basename);
                    if *mtime > 0 {
                        let ts = format_iso8601_timestamp(*mtime);
                        resp.field("Last-Modified", &ts);
                    }
                }
                for song in &listing.songs {
                    let display_path = strip_music_dir_prefix(song.path.as_str(), music_dir);
                    let filename = display_path.rsplit('/').next().unwrap_or(display_path);
                    resp.field("file", filename);
                    if song.last_modified > 0 {
                        let ts = format_iso8601_timestamp(song.last_modified);
                        resp.field("Last-Modified", &ts);
                    }
                }
                resp.ok()
            }
            Err(e) => directory_lookup_ack("listfiles", &e),
        }
    })
    .await
    {
        Ok(s) => s,
        Err(_) => internal_error("listfiles"),
    }
}

/// Count search results with optional grouping (case-insensitive, like
/// `search`). Parameters have the same meaning as `count`.
pub async fn handle_searchcount_command(
    state: &AppState,
    filters: &[(String, String)],
    group: Option<&str>,
) -> String {
    handle_count_core(state, filters, group, true).await
}

/// Read file metadata comments
///
/// Reads raw key-value pairs directly from the audio file (not from the DB).
/// This matches MPD behavior which reads raw vorbis comments / ID3 frames / MP4 atoms.
pub async fn handle_readcomments_command(state: &AppState, uri: &str) -> String {
    use camino::Utf8PathBuf;
    use rmpd_library::MetadataExtractor;

    // Source-backed (remote) songs have no local file to read tags from; probing
    // a mount-style path would fail. readcomments returns an empty OK.
    if state.sources.owns_path(uri) {
        return ResponseBuilder::new().ok();
    }

    let music_dir = match &state.music_dir {
        Some(d) => d.clone(),
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "readcomments",
                "music directory not configured",
            );
        }
    };
    let path = match resolve_safe_music_path(&music_dir, uri) {
        Ok(p) => p,
        Err(()) => {
            return ResponseBuilder::error(ACK_ERROR_ARG, 0, "readcomments", "Malformed URI");
        }
    };

    let uri_owned = uri.to_string();
    match tokio::task::spawn_blocking(move || {
        let path = Utf8PathBuf::from(path.to_string_lossy().to_string());
        if !path.exists() {
            return Err(ResponseBuilder::error(
                ACK_ERROR_NO_EXIST,
                0,
                "readcomments",
                "No such song",
            ));
        }

        match MetadataExtractor::read_raw_comments(&path) {
            Ok(pairs) => {
                let mut resp = ResponseBuilder::new();
                for (key, value) in pairs {
                    // MPD's IsValidName: must start with alpha, all chars [A-Za-z_-]
                    // MPD's IsValidValue: no control chars (< 0x20)
                    let valid_name = !key.is_empty()
                        && key.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                        && key
                            .chars()
                            .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '-');
                    let valid_value = value.bytes().all(|b| b >= 0x20);
                    if valid_name && valid_value {
                        resp.field(&key, &value);
                    }
                }
                Ok(resp.ok())
            }
            Err(e) => {
                error!("readcomments error for {uri_owned}: {e}");
                Err(ResponseBuilder::error(
                    ACK_ERROR_SYS,
                    0,
                    "readcomments",
                    "No such song",
                ))
            }
        }
    })
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(s)) => s,
        Err(_) => internal_error("readcomments"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// `(music, outside)` temp dirs; `music/link -> outside`.
    fn music_with_escaping_link() -> (tempfile::TempDir, tempfile::TempDir) {
        let music = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("cover.jpg"), b"secret").unwrap();
        std::fs::write(outside.path().join("real.mp3"), b"x").unwrap();
        symlink(outside.path(), music.path().join("link")).unwrap();
        (music, outside)
    }

    #[test]
    fn missing_leaf_under_an_escaping_symlink_fails_closed() {
        let (music, _outside) = music_with_escaping_link();
        let dir = music.path().to_str().unwrap();
        // An existing file behind the link was already rejected...
        assert!(resolve_safe_music_path(dir, "link/real.mp3").is_err());
        // ...and so must a missing one (it used to return the lexical join).
        assert!(resolve_safe_music_path(dir, "link/nonexistent.mp3").is_err());
        assert!(resolve_safe_music_path(dir, "link/deeper/nonexistent.mp3").is_err());
    }

    #[test]
    fn missing_leaf_inside_the_music_dir_is_still_resolved() {
        let music = tempfile::tempdir().unwrap();
        std::fs::create_dir(music.path().join("album")).unwrap();
        let dir = music.path().to_str().unwrap();
        let resolved = resolve_safe_music_path(dir, "album/missing.mp3").unwrap();
        assert!(resolved.ends_with("album/missing.mp3"));
        let resolved = resolve_safe_music_path(dir, "nodir/missing.mp3").unwrap();
        assert!(resolved.ends_with("nodir/missing.mp3"));
    }

    #[tokio::test]
    async fn albumart_never_serves_a_cover_from_outside_the_music_dir() {
        let (music, outside) = music_with_escaping_link();
        // A cover.png symlink inside the tree pointing at an outside file.
        std::fs::create_dir(music.path().join("album")).unwrap();
        symlink(
            outside.path().join("real.mp3"),
            music.path().join("album/cover.png"),
        )
        .unwrap();
        let state = AppState::with_paths(
            "/tmp/unused.db".to_string(),
            music.path().to_str().unwrap().to_string(),
        );

        for uri in ["link/nonexistent.mp3", "album/song.mp3"] {
            let resp = handle_albumart_command(&state, uri, 0, 8192).await;
            let Response::Text(text) = resp else {
                panic!("{uri}: a cover outside the music dir was served");
            };
            assert!(text.starts_with("ACK"), "{uri}: {text}");
        }
    }

    #[tokio::test]
    async fn listfiles_does_not_follow_an_escaping_symlink_or_leak_the_music_dir() {
        let (music, _outside) = music_with_escaping_link();
        let state = AppState::with_paths(
            "/tmp/unused.db".to_string(),
            music.path().to_str().unwrap().to_string(),
        );

        let resp = handle_listfiles_command(&state, Some("link")).await;
        assert!(
            resp.starts_with("ACK [52@0] {listfiles} Failed to open link:"),
            "{resp}"
        );
        assert!(!resp.contains("real.mp3"), "{resp}");

        // A genuinely missing directory reports the relative path only.
        let resp = handle_listfiles_command(&state, Some("nosuch")).await;
        assert!(
            resp.starts_with("ACK [52@0] {listfiles} Failed to open nosuch:"),
            "{resp}"
        );
        assert!(!resp.contains(music.path().to_str().unwrap()), "{resp}");
    }
}
