// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::event::{Event as RmpdEvent, EventBus};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::database::Database;
use crate::metadata::MetadataExtractor;
use crate::scanner::Visibility;

const DEBOUNCE_DURATION: Duration = Duration::from_millis(300);
const EVENT_CHANNEL_SIZE: usize = 1024;

/// How watched changes are filtered and indexed; the same knobs the full
/// scan takes, so a watched change never indexes what a scan would skip.
#[derive(Debug, Clone, Copy)]
struct WatchPolicy {
    /// Maximum directory depth handled below the music directory. `None`
    /// (the default) is unlimited. Matches mpd.conf's `auto_update_depth`
    /// (mpd `src/db/update/InotifyUpdate.cxx`).
    max_depth: Option<u32>,
    /// Mirrors `[playlist].embedded_cue_as_directory` (default `true`): when
    /// `false`, a watched FLAC create/modify never creates embedded-cue
    /// virtual track rows (and clears any that already exist for it).
    embedded_cue_as_directory: bool,
    /// Follow symlinks that resolve inside / outside the music directory
    /// (`follow_inside_symlinks` / `follow_outside_symlinks`, default `true`).
    follow_inside_symlinks: bool,
    follow_outside_symlinks: bool,
}

impl Default for WatchPolicy {
    fn default() -> Self {
        Self {
            max_depth: None,
            embedded_cue_as_directory: true,
            follow_inside_symlinks: true,
            follow_outside_symlinks: true,
        }
    }
}

pub struct FilesystemWatcher {
    music_dir: PathBuf,
    db: Arc<Mutex<Database>>,
    event_bus: EventBus,
    debouncer: Option<Debouncer<RecommendedWatcher, RecommendedCache>>,
    policy: WatchPolicy,
}

impl fmt::Debug for FilesystemWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilesystemWatcher")
            .field("music_dir", &self.music_dir)
            .field("event_bus", &self.event_bus)
            .field("debouncer_active", &self.debouncer.is_some())
            .finish_non_exhaustive()
    }
}

impl FilesystemWatcher {
    pub fn new(music_dir: PathBuf, db: Arc<Mutex<Database>>, event_bus: EventBus) -> Result<Self> {
        Ok(Self {
            music_dir,
            db,
            event_bus,
            debouncer: None,
            policy: WatchPolicy::default(),
        })
    }

    /// Mirrors `[playlist].embedded_cue_as_directory` (default `true`).
    pub fn set_embedded_cue_as_directory(&mut self, enabled: bool) {
        self.policy.embedded_cue_as_directory = enabled;
    }

    /// Mirrors the `follow_inside_symlinks` / `follow_outside_symlinks`
    /// settings the scanner uses (both default `true`): watched changes under
    /// a symlink the policy refuses are ignored, as a full scan would.
    pub fn set_symlink_policy(&mut self, follow_inside: bool, follow_outside: bool) {
        self.policy.follow_inside_symlinks = follow_inside;
        self.policy.follow_outside_symlinks = follow_outside;
    }

    /// Bounds event processing to `depth` directory levels below the music
    /// directory (`None` = unlimited, the default). Matches mpd.conf's
    /// `auto_update_depth`.
    pub fn set_max_depth(&mut self, depth: Option<u32>) {
        self.policy.max_depth = depth;
    }

    /// Start watching the music directory.
    ///
    /// Registering the watches visits every directory below it, which takes
    /// minutes on a slow network mount, so that part runs on a blocking
    /// thread. Dropping the returned future abandons the setup.
    pub async fn start(&mut self) -> Result<()> {
        info!("starting filesystem watcher for {:?}", self.music_dir);

        let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_SIZE);
        let db = Arc::clone(&self.db);
        let event_bus = self.event_bus.clone();
        let music_dir = self.music_dir.clone();
        let policy = self.policy;

        let watch_root = self.music_dir.clone();
        let watcher = tokio::task::spawn_blocking(move || {
            let mut watcher = new_debouncer(
                DEBOUNCE_DURATION,
                None,
                move |result: DebounceEventResult| {
                    // This callback runs on notify's own dedicated thread, which has
                    // no Tokio runtime — so we must NOT `tokio::spawn` here (that
                    // panics with "no reactor running"). `blocking_send` bridges the
                    // event into the async handler task below.
                    if let Err(e) = tx.blocking_send(result) {
                        error!("failed to send watch event: {}", e);
                    }
                },
            )
            .map_err(|e| RmpdError::Library(format!("Failed to create watcher: {e}")))?;

            watcher
                .watch(&watch_root, RecursiveMode::Recursive)
                .map_err(|e| RmpdError::Library(format!("Failed to watch directory: {e}")))?;
            Ok::<_, RmpdError>(watcher)
        })
        .await
        .map_err(|e| RmpdError::Library(format!("Watcher setup task failed: {e}")))??;

        self.debouncer = Some(watcher);

        // Emit start event
        self.event_bus.emit(RmpdEvent::FilesystemWatchStarted);

        // Spawn event handler task
        tokio::spawn(async move {
            while let Some(result) = rx.recv().await {
                match result {
                    Ok(events) => {
                        for event in events {
                            if let Err(e) =
                                handle_fs_event(&event, &music_dir, &db, &event_bus, &policy).await
                            {
                                error!("failed to handle filesystem event: {}", e);
                            }
                        }
                    }
                    Err(errors) => {
                        for error in errors {
                            error!("filesystem watch error: {}", error);
                        }
                    }
                }
            }
        });

        Ok(())
    }

    /// Stop watching (graceful shutdown)
    pub fn stop(&mut self) {
        if self.debouncer.is_some() {
            info!("stopping filesystem watcher");
            self.debouncer = None;
            self.event_bus.emit(RmpdEvent::FilesystemWatchStopped);
        }
    }
}

impl Drop for FilesystemWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether `path`'s directory depth below `music_dir` exceeds `max_depth`
/// levels. Approximates mpd's inotify `remaining_depth` cutoff (mpd
/// `src/db/update/InotifyUpdate.cxx`): beyond that depth mpd stops
/// maintaining individual directory watches and relies on the next full
/// scan instead. rmpd uses one recursive `notify` watch rather than
/// per-directory ones, so the equivalent here is simply ignoring events
/// past the configured depth (a periodic or manual full scan still picks
/// such changes up).
fn exceeds_max_depth(music_dir: &Path, path: &Path, max_depth: Option<u32>) -> bool {
    let Some(max_depth) = max_depth else {
        return false;
    };
    let Ok(rel) = path.strip_prefix(music_dir) else {
        return false;
    };
    let depth = rel.components().count().saturating_sub(1) as u32;
    depth > max_depth
}

/// Whether a change at `path` may touch the database: every component below
/// `music_dir` is visible to the scanner (not hidden, not matched by an own or
/// inherited `.mpdignore`, not a symlink the policy refuses; see
/// [`Visibility`]), so a watched change under a skipped path never resurrects
/// it between scans. `music_dir` itself and paths outside it are left to the
/// callers' own checks.
fn is_path_visible(music_dir: &Path, path: &Path, policy: &WatchPolicy) -> bool {
    let Ok(rel) = path.strip_prefix(music_dir) else {
        return true;
    };
    if rel.as_os_str().is_empty() {
        return true;
    }
    let Some(rel) = rel.to_str() else {
        return false;
    };
    Visibility::new(
        music_dir,
        policy.follow_inside_symlinks,
        policy.follow_outside_symlinks,
    )
    .entry_visible(rel)
}

async fn handle_fs_event(
    event: &Event,
    music_dir: &Path,
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
    policy: &WatchPolicy,
) -> Result<()> {
    let embedded_cue_as_directory = policy.embedded_cue_as_directory;
    // Hidden names and ignored paths are rejected up front by
    // `is_path_visible`, so this only classifies by extension.
    let is_audio_file = |path: &Path| -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(crate::metadata::MetadataExtractor::is_supported_extension)
    };

    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) => {
            for path in &event.paths {
                if exceeds_max_depth(music_dir, path, policy.max_depth)
                    || !is_path_visible(music_dir, path, policy)
                {
                    continue;
                }
                if !is_audio_file(path) {
                    prune_if_vanished_directory(path, music_dir, db, event_bus).await?;
                    // A directory that appeared (created, or renamed/moved in) has
                    // no per-file events for its contents: scan it, as MPD's inotify
                    // schedules an update for the destination of a move.
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
                    ) {
                        rescan_appeared_directory(path, music_dir, db, event_bus, policy).await?;
                    }
                    continue;
                }

                // Make path relative to music directory
                let relative_path = match path.strip_prefix(music_dir) {
                    Ok(p) => p,
                    Err(_) => {
                        debug!("path outside music directory: {:?}", path);
                        continue;
                    }
                };

                let path_str = relative_path.to_string_lossy().to_string();

                // `notify` reports a rename/move-away as a modify (sometimes a
                // create for the source path), not a remove. If the path is no
                // longer a regular file (gone, or replaced by a directory),
                // treat it exactly like `Remove`.
                if !path.is_file() {
                    debug!("file moved away: {}", path_str);
                    remove_song_row(db, event_bus, &path_str).await?;
                    continue;
                }

                debug!("file created/modified: {}", path_str);

                // Extract metadata off the async runtime: file I/O and tag parsing block.
                // Embedded-cue container tracks (see `crate::embedded_cue`) are only
                // worth checking for FLAC files, mirroring the scanner's own gate; their
                // sources come from the same probe as the tags, so the file opens once.
                let abs_path = camino::Utf8PathBuf::from(path.to_string_lossy().to_string());
                // Store the same music-dir-relative path the scanner uses, so
                // get_song_by_path lookups (lsinfo/add/playlistinfo/stickers) find it.
                let stored_path = camino::Utf8PathBuf::from(path_str.clone());
                let wants_cue = embedded_cue_as_directory
                    && Path::new(&path_str)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"));
                let extraction = tokio::task::spawn_blocking(move || {
                    // Stat before reading so a concurrent change leaves the
                    // stored stamp stale and the next scan re-reads the file.
                    let file_size = std::fs::metadata(&abs_path).ok().map(|m| m.len());
                    let (mut song, cue_sources) = if wants_cue {
                        let (song, sources) =
                            MetadataExtractor::extract_with_cue_sources(&abs_path)?;
                        (song, Some(sources))
                    } else {
                        (MetadataExtractor::extract_from_file(&abs_path)?, None)
                    };
                    song.path = stored_path;
                    let container_tracks = cue_sources
                        .and_then(|sources| {
                            crate::embedded_cue::embedded_cue_tracks_from_sources(
                                &abs_path,
                                song.duration,
                                &sources,
                            )
                        })
                        .map(|tracks| crate::embedded_cue::build_container_tracks(&song, &tracks))
                        .unwrap_or_default();
                    Ok::<_, RmpdError>((song, container_tracks, file_size))
                })
                .await;

                let (song, container_tracks, file_size) = match extraction {
                    Ok(Ok(extracted)) => extracted,
                    Ok(Err(e)) => {
                        // The file may have vanished between the `is_file` check
                        // above and the extraction: then it is a removal, not an
                        // extraction failure.
                        if !path.is_file() {
                            debug!("file moved away during extraction: {}", path_str);
                            remove_song_row(db, event_bus, &path_str).await?;
                            continue;
                        }
                        warn!("failed to extract metadata from {}: {}", path_str, e);
                        continue;
                    }
                    Err(e) => {
                        warn!("metadata extraction task panicked for {}: {}", path_str, e);
                        continue;
                    }
                };

                // Database operations run synchronous rusqlite I/O; do them on a
                // blocking-pool thread instead of the async runtime worker.
                let db_for_task = Arc::clone(db);
                let path_for_db = path_str.clone();
                let song_for_db = song.clone();
                let exists = tokio::task::spawn_blocking(move || -> Result<bool> {
                    let db_guard = db_for_task.blocking_lock();
                    let exists = db_guard.get_song_by_path(&path_for_db)?.is_some();
                    // One transaction: a failure between the row upsert and the
                    // container-track sync must not leave a half-updated container.
                    db_guard.with_transaction(|db| {
                        db.add_song_with_size(&song_for_db, file_size)?;
                        db.sync_container_tracks(&path_for_db, &container_tracks)?;
                        db.touch_db_update()
                    })?;
                    Ok(exists)
                })
                .await
                .map_err(|e| RmpdError::Library(format!("db task panicked: {e}")))??;

                // Emit appropriate event
                if exists {
                    debug!("song updated: {}", path_str);
                    event_bus.emit(RmpdEvent::SongUpdated(song));
                } else {
                    debug!("song added: {}", path_str);
                    event_bus.emit(RmpdEvent::SongAdded(song));
                }
            }
        }
        EventKind::Remove(_) => {
            for path in &event.paths {
                if exceeds_max_depth(music_dir, path, policy.max_depth)
                    || !is_path_visible(music_dir, path, policy)
                {
                    continue;
                }
                if !is_audio_file(path) {
                    prune_if_vanished_directory(path, music_dir, db, event_bus).await?;
                    continue;
                }

                let relative_path = match path.strip_prefix(music_dir) {
                    Ok(p) => p,
                    Err(_) => continue,
                };

                let path_str = relative_path.to_string_lossy().to_string();

                debug!("file removed: {}", path_str);

                remove_song_row(db, event_bus, &path_str).await?;
            }
        }
        _ => {
            // Ignore other event types (access, metadata changes, etc.)
        }
    }

    Ok(())
}

/// Delete a song's row and emit `SongDeleted`. Shared by the `Remove` branch
/// and the `Create | Modify` branch's vanished-path check, so a file that
/// disappears from disk is handled identically regardless of which `notify`
/// event kind reported it.
async fn remove_song_row(
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
    path_str: &str,
) -> Result<()> {
    let db_for_task = Arc::clone(db);
    let path_for_db = path_str.to_string();
    tokio::task::spawn_blocking(move || {
        let db_guard = db_for_task.blocking_lock();
        db_guard.delete_song_by_path(&path_for_db)
    })
    .await
    .map_err(|e| RmpdError::Library(format!("db task panicked: {e}")))??;

    event_bus.emit(RmpdEvent::SongDeleted {
        path: path_str.to_string(),
    });

    Ok(())
}

/// If `path` is not an audio file (the caller already checked that) and no
/// longer exists on disk, it denotes a directory (or some other non-audio
/// path) that was removed or moved away out from under the watcher: `notify`
/// reports the event on the directory path itself, not on each audio file
/// inside it, so none of those files' own `Remove`/`Modify` events ever fire
/// and `is_audio_file` never sees them. Prune every local row under it.
/// A path that still exists (e.g. a directory that is untouched, or some
/// other non-audio file) is left alone — the caller already skips it.
/// If `path` *is* the music directory itself, `strip_prefix` yields `""`,
/// and pruning `""` would delete every local row in the library — but the
/// music directory can be a transiently-unmounted mount point, so a watcher
/// event on it is not proof the whole library is gone. Refuse to prune in
/// that case instead of trusting it.
async fn prune_if_vanished_directory(
    path: &Path,
    music_dir: &Path,
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    let relative_path = match path.strip_prefix(music_dir) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let rel_str = relative_path.to_string_lossy().to_string();

    if rel_str.is_empty() {
        warn!(
            "music directory {:?} vanished; refusing to prune the entire library",
            music_dir
        );
        return Ok(());
    }

    debug!("directory vanished, pruning rows under: {}", rel_str);
    remove_rows_under(db, event_bus, music_dir, &rel_str).await
}

/// If `path` is an existing directory strictly below `music_dir` (and not
/// hidden), scan that subtree so its audio files are added to the database.
/// Handles a directory created with content already inside it and a directory
/// moved/renamed into the library, neither of which yields per-file events.
async fn rescan_appeared_directory(
    path: &Path,
    music_dir: &Path,
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
    policy: &WatchPolicy,
) -> Result<()> {
    let Ok(rel) = path.strip_prefix(music_dir) else {
        return Ok(());
    };
    // Visibility (hidden, ignored, symlink policy) is checked by the caller
    // and again by `scan_subtree`.
    if rel.as_os_str().is_empty() || !path.is_dir() {
        return Ok(());
    }

    debug!("directory appeared, scanning: {}", rel.display());
    let db_for_task = Arc::clone(db);
    let scan_bus = event_bus.clone();
    let music_dir = music_dir.to_path_buf();
    let path = path.to_path_buf();
    let policy = *policy;
    let parent_rel = rel
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let deleted = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let scanner = crate::scanner::Scanner::new(scan_bus, true)
            .with_symlink_policy(
                policy.follow_inside_symlinks,
                policy.follow_outside_symlinks,
            )
            .with_embedded_cue_as_directory(policy.embedded_cue_as_directory);
        let db_guard = db_for_task.blocking_lock();
        scanner.scan_subtree(&db_guard, &music_dir, &path)?;
        prune_vanished_sibling_dirs(&db_guard, &music_dir, &parent_rel)
    })
    .await
    .map_err(|e| RmpdError::Library(format!("scan task panicked: {e}")))??;

    for path in deleted {
        event_bus.emit(RmpdEvent::SongDeleted { path });
    }

    Ok(())
}

/// Delete local rows that live in a directory directly under `parent_rel`
/// which no longer exists on disk.
///
/// A directory that appears may be the destination of a rename whose source
/// event never arrives: FSEvents reports a directory created shortly before
/// being renamed as created at its new path only, so the old path's rows
/// would otherwise linger until a full `update`. Only immediate
/// subdirectories of the parent are checked, one `exists` call each.
fn prune_vanished_sibling_dirs(
    db: &Database,
    music_dir: &Path,
    parent_rel: &str,
) -> Result<Vec<String>> {
    let prefix_len = if parent_rel.is_empty() {
        0
    } else {
        parent_rel.len() + 1
    };
    let mut checked: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut stale = Vec::new();
    for song_path in db.list_local_song_paths_under(parent_rel)? {
        let Some(rest) = song_path.get(prefix_len..) else {
            continue;
        };
        // Files directly in the parent are handled by their own events.
        let Some((child, _)) = rest.split_once('/') else {
            continue;
        };
        let child_rel = &song_path[..prefix_len + child.len()];
        let gone = *checked
            .entry(child_rel.to_owned())
            .or_insert_with(|| !music_dir.join(child_rel).exists());
        if gone {
            stale.push(song_path);
        }
    }
    if stale.is_empty() {
        return Ok(stale);
    }
    debug!(
        "pruning {} rows under vanished directories in '{}'",
        stale.len(),
        parent_rel
    );
    db.delete_songs_by_paths(&stale)
}

/// Delete every local row whose path is `rel` itself or starts with `rel/`,
/// in one lock acquisition and one transaction, then emit `SongDeleted` for
/// each row actually deleted — used when `rel` denotes a directory that
/// vanished from disk. `list_local_song_paths_under` and
/// `delete_songs_by_paths` are both already scoped to local rows
/// (`source IS NULL`), so remote catalog rows are never touched. A `rel`
/// under which nothing matches (e.g. a non-audio file that vanished) is a
/// no-op.
async fn remove_rows_under(
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
    music_dir: &Path,
    rel: &str,
) -> Result<()> {
    let db_for_task = Arc::clone(db);
    let rel_for_db = rel.to_string();
    let music_dir = music_dir.to_path_buf();
    let deleted = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let db_guard = db_for_task.blocking_lock();
        // Only rows whose file is really gone: a sibling that merely shares a
        // name prefix, or one recreated meanwhile, must keep its row.
        let paths: Vec<String> = db_guard
            .list_local_song_paths_under(&rel_for_db)?
            .into_iter()
            .filter(|path| !music_dir.join(path).exists())
            .collect();
        db_guard.delete_songs_by_paths(&paths)
    })
    .await
    .map_err(|e| RmpdError::Library(format!("db task panicked: {e}")))??;

    for path in deleted {
        event_bus.emit(RmpdEvent::SongDeleted { path });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{ModifyKind, RemoveKind, RenameMode};
    use rmpd_core::song::Song;

    fn local_song(path: &str) -> Song {
        Song {
            id: 0,
            path: path.into(),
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
            tags: Vec::new(),
        }
    }

    /// A rename/move-away arrives from `notify` as a modify event for a path
    /// that no longer exists (backends differ; inotify reports `MOVED_FROM`).
    /// Independently of the backend, that event must delete the row and emit
    /// `SongDeleted`, exactly like a `Remove` would.
    #[tokio::test]
    async fn modify_event_for_a_vanished_path_removes_the_row() {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let music_dir = temp_dir.path().join("music");
        std::fs::create_dir(&music_dir).expect("create music dir");
        let db_path = temp_dir.path().join("test.db");
        let database = Database::open(db_path.to_str().unwrap()).expect("open database");
        database
            .add_song(&local_song("song.flac"))
            .expect("insert the row the file used to have");
        let db = Arc::new(Mutex::new(database));
        let event_bus = EventBus::new();
        let mut rx = event_bus.subscribe();

        // The file was never created on disk: the path no longer exists.
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(music_dir.join("song.flac"));
        handle_fs_event(&event, &music_dir, &db, &event_bus, &WatchPolicy::default())
            .await
            .expect("handle the synthetic event");

        assert!(
            db.lock()
                .await
                .get_song_by_path("song.flac")
                .expect("query")
                .is_none(),
            "the row of a vanished path must be deleted"
        );
        match rx.try_recv() {
            Ok(RmpdEvent::SongDeleted { path }) => assert_eq!(path, "song.flac"),
            other => panic!("expected SongDeleted for song.flac, got {other:?}"),
        }
    }

    /// FSEvents (via the debouncer) can report a recently created directory that
    /// was renamed as a bare `Create` at its destination, with no event for the
    /// source. Rows under the vanished sibling must still be pruned, while rows
    /// under siblings that exist, and files directly in the parent, survive.
    #[tokio::test]
    async fn directory_created_without_rename_source_prunes_vanished_siblings() {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let music_dir = temp_dir.path().join("music");
        std::fs::create_dir_all(music_dir.join("new")).expect("create music/new");
        std::fs::create_dir_all(music_dir.join("kept")).expect("create music/kept");
        let db_path = temp_dir.path().join("test.db");
        let database = Database::open(db_path.to_str().unwrap()).expect("open database");
        for path in ["old/a.flac", "old/sub/b.flac", "kept/c.flac", "top.flac"] {
            database.add_song(&local_song(path)).expect("seed row");
        }
        let db = Arc::new(Mutex::new(database));
        let event_bus = EventBus::new();
        let mut rx = event_bus.subscribe();

        let event = Event::new(EventKind::Create(notify::event::CreateKind::Folder))
            .add_path(music_dir.join("new"));
        handle_fs_event(&event, &music_dir, &db, &event_bus, &WatchPolicy::default())
            .await
            .expect("handle the synthetic event");

        let db_guard = db.lock().await;
        for gone in ["old/a.flac", "old/sub/b.flac"] {
            assert!(
                db_guard.get_song_by_path(gone).expect("query").is_none(),
                "{gone} is under a vanished directory and must be pruned"
            );
        }
        for kept in ["kept/c.flac", "top.flac"] {
            assert!(
                db_guard.get_song_by_path(kept).expect("query").is_some(),
                "{kept} must survive"
            );
        }
        drop(db_guard);

        let mut deleted = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let RmpdEvent::SongDeleted { path } = event {
                deleted.push(path);
            }
        }
        deleted.sort();
        assert_eq!(deleted, ["old/a.flac", "old/sub/b.flac"]);
    }

    /// Shared body for the two vanished-directory tests below: seed `dir/a.flac`,
    /// `dir/b.flac` and a control row `other/c.flac`, feed `handle_fs_event` a
    /// synthetic event of `kind` whose path is `music_dir/dir` (a directory that
    /// does not exist on disk, since nothing was ever created there), and assert
    /// both rows under `dir/` are gone, the control row survives, and a
    /// `SongDeleted` was emitted for each pruned row.
    async fn assert_vanished_directory_prunes_rows_under_it(kind: EventKind) {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let music_dir = temp_dir.path().join("music");
        std::fs::create_dir(&music_dir).expect("create music dir");
        let db_path = temp_dir.path().join("test.db");
        let database = Database::open(db_path.to_str().unwrap()).expect("open database");
        database
            .add_song(&local_song("dir/a.flac"))
            .expect("insert dir/a.flac");
        database
            .add_song(&local_song("dir/b.flac"))
            .expect("insert dir/b.flac");
        database
            .add_song(&local_song("other/c.flac"))
            .expect("insert control row other/c.flac");
        let db = Arc::new(Mutex::new(database));
        let event_bus = EventBus::new();
        let mut rx = event_bus.subscribe();

        // `dir` was never created on disk: the directory no longer exists.
        let event = Event::new(kind).add_path(music_dir.join("dir"));
        handle_fs_event(&event, &music_dir, &db, &event_bus, &WatchPolicy::default())
            .await
            .expect("handle the synthetic event");

        let db_guard = db.lock().await;
        assert!(
            db_guard
                .get_song_by_path("dir/a.flac")
                .expect("query")
                .is_none(),
            "dir/a.flac should be pruned along with the vanished directory"
        );
        assert!(
            db_guard
                .get_song_by_path("dir/b.flac")
                .expect("query")
                .is_none(),
            "dir/b.flac should be pruned along with the vanished directory"
        );
        assert!(
            db_guard
                .get_song_by_path("other/c.flac")
                .expect("query")
                .is_some(),
            "other/c.flac is outside the vanished directory and must survive"
        );
        drop(db_guard);

        let mut deleted_paths = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                RmpdEvent::SongDeleted { path } => deleted_paths.push(path),
                other => panic!("expected only SongDeleted events, got {other:?}"),
            }
        }
        deleted_paths.sort();
        assert_eq!(
            deleted_paths,
            vec!["dir/a.flac".to_string(), "dir/b.flac".to_string()],
            "a SongDeleted event should be emitted for each pruned row"
        );
    }

    /// A directory removed or moved away arrives from `notify` as a modify/rename
    /// event on the directory's own path (backends differ; inotify reports
    /// `MOVED_FROM`), not one event per file inside it — `is_audio_file` never
    /// matches a directory, so without special handling every row under it would
    /// be left behind (issue #12 follow-up).
    #[tokio::test]
    async fn modify_event_for_a_vanished_directory_prunes_rows_under_it() {
        assert_vanished_directory_prunes_rows_under_it(EventKind::Modify(ModifyKind::Name(
            RenameMode::From,
        )))
        .await;
    }

    /// Same as above, but for the `Remove` event kind `notify` reports when a
    /// watched directory is deleted outright (e.g. `IN_DELETE_SELF` on inotify).
    #[tokio::test]
    async fn remove_event_for_a_vanished_directory_prunes_rows_under_it() {
        assert_vanished_directory_prunes_rows_under_it(EventKind::Remove(RemoveKind::Folder)).await;
    }

    /// A watcher event on the music directory path itself must never wipe the
    /// whole library: `strip_prefix` yields `""` for that path, which without
    /// the guard in `prune_if_vanished_directory` would match every local row.
    #[tokio::test]
    async fn modify_event_for_the_music_directory_itself_leaves_all_rows() {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let music_dir = temp_dir.path().join("music");
        std::fs::create_dir(&music_dir).expect("create music dir");
        let db_path = temp_dir.path().join("test.db");
        let database = Database::open(db_path.to_str().unwrap()).expect("open database");
        database
            .add_song(&local_song("dir/a.flac"))
            .expect("insert dir/a.flac");
        let db = Arc::new(Mutex::new(database));
        let event_bus = EventBus::new();
        let mut rx = event_bus.subscribe();

        // Simulate the music directory itself vanishing (e.g. an unmounted
        // mount point): the event path is the music directory, so its
        // relative path is "".
        std::fs::remove_dir(&music_dir).expect("remove music dir to simulate vanish");
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(music_dir.clone());
        handle_fs_event(&event, &music_dir, &db, &event_bus, &WatchPolicy::default())
            .await
            .expect("handle the synthetic event");

        assert!(
            db.lock()
                .await
                .get_song_by_path("dir/a.flac")
                .expect("query")
                .is_some(),
            "a vanished music directory must not wipe the library"
        );
        assert!(
            rx.try_recv().is_err(),
            "no SongDeleted should be emitted when refusing to prune the whole library"
        );
    }

    fn db_with_music() -> (tempfile::TempDir, std::path::PathBuf, Arc<Mutex<Database>>) {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let music_dir = temp_dir.path().join("music");
        std::fs::create_dir(&music_dir).expect("create music dir");
        let database = Database::open(temp_dir.path().join("test.db").to_str().unwrap())
            .expect("open database");
        (temp_dir, music_dir, Arc::new(Mutex::new(database)))
    }

    fn fixture_flac() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/samples/basic.flac")
    }

    async fn created(music_dir: &Path, rel: &str, policy: &WatchPolicy, db: &Arc<Mutex<Database>>) {
        let event = Event::new(EventKind::Create(notify::event::CreateKind::File))
            .add_path(music_dir.join(rel));
        handle_fs_event(&event, music_dir, db, &EventBus::new(), policy)
            .await
            .expect("handle the synthetic event");
    }

    /// A file below a hidden directory is hidden, whatever its own name.
    #[tokio::test]
    async fn file_below_a_hidden_directory_is_not_indexed() {
        let (_t, music_dir, db) = db_with_music();
        std::fs::create_dir(music_dir.join(".hid")).unwrap();
        std::fs::copy(fixture_flac(), music_dir.join(".hid/a.flac")).unwrap();
        std::fs::copy(fixture_flac(), music_dir.join("b.flac")).unwrap();

        created(&music_dir, ".hid/a.flac", &WatchPolicy::default(), &db).await;
        created(&music_dir, "b.flac", &WatchPolicy::default(), &db).await;

        let db = db.lock().await;
        assert!(db.get_song_by_path(".hid/a.flac").unwrap().is_none());
        assert!(db.get_song_by_path("b.flac").unwrap().is_some());
    }

    /// The scanner's symlink policy applies to watched changes too.
    #[tokio::test]
    async fn symlink_policy_applies_to_watched_files() {
        let (_t, music_dir, db) = db_with_music();
        std::fs::create_dir(music_dir.join("real")).unwrap();
        std::fs::copy(fixture_flac(), music_dir.join("real/x.flac")).unwrap();
        std::os::unix::fs::symlink(music_dir.join("real"), music_dir.join("link")).unwrap();

        let refuse = WatchPolicy {
            follow_inside_symlinks: false,
            ..WatchPolicy::default()
        };
        created(&music_dir, "link/x.flac", &refuse, &db).await;
        assert!(
            db.lock()
                .await
                .get_song_by_path("link/x.flac")
                .unwrap()
                .is_none()
        );

        created(&music_dir, "link/x.flac", &WatchPolicy::default(), &db).await;
        assert!(
            db.lock()
                .await
                .get_song_by_path("link/x.flac")
                .unwrap()
                .is_some()
        );
    }

    /// A vanished `rock` directory must not take the `Rock` rows with it
    /// (case-exact prefix), and only rows whose file is gone are deleted.
    #[tokio::test]
    async fn vanished_directory_prunes_only_its_own_case_exact_rows() {
        let (_t, music_dir, db) = db_with_music();
        std::fs::create_dir(music_dir.join("Rock")).unwrap();
        std::fs::copy(fixture_flac(), music_dir.join("Rock/a.flac")).unwrap();
        if music_dir.join("rock").exists() {
            // Case-insensitive filesystem (default APFS): `rock` and `Rock`
            // are the same directory, so it cannot have vanished.
            return;
        }
        {
            let db = db.lock().await;
            db.add_song(&local_song("Rock/a.flac")).unwrap();
            db.add_song(&local_song("rock/b.flac")).unwrap();
        }
        let event =
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(music_dir.join("rock"));
        handle_fs_event(
            &event,
            &music_dir,
            &db,
            &EventBus::new(),
            &WatchPolicy::default(),
        )
        .await
        .unwrap();

        let db = db.lock().await;
        assert!(db.get_song_by_path("rock/b.flac").unwrap().is_none());
        assert!(db.get_song_by_path("Rock/a.flac").unwrap().is_some());
    }

    /// Removing an embedded-cue container FLAC leaves no virtual directory row.
    #[tokio::test]
    async fn removed_container_drops_its_virtual_directory_row() {
        let (_t, music_dir, db) = db_with_music();
        {
            let db = db.lock().await;
            db.add_song(&local_song("x.flac")).unwrap();
            let mut track = local_song("x.flac/track0001");
            track.range = Some((0.0, 1.0));
            db.sync_container_tracks("x.flac", &[track]).unwrap();
        }
        let event =
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(music_dir.join("x.flac"));
        handle_fs_event(
            &event,
            &music_dir,
            &db,
            &EventBus::new(),
            &WatchPolicy::default(),
        )
        .await
        .unwrap();

        let db = db.lock().await;
        assert!(db.get_song_by_path("x.flac/track0001").unwrap().is_none());
        assert!(db.get_directory_mtime("x.flac").unwrap().is_none());
    }
}
