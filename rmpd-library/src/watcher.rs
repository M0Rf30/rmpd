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

const DEBOUNCE_DURATION: Duration = Duration::from_millis(300);
const EVENT_CHANNEL_SIZE: usize = 1024;

pub struct FilesystemWatcher {
    music_dir: PathBuf,
    db: Arc<Mutex<Database>>,
    event_bus: EventBus,
    debouncer: Option<Debouncer<RecommendedWatcher, RecommendedCache>>,
    /// Maximum directory depth watched below `music_dir`. `None` (the
    /// default) is unlimited. Matches mpd.conf's `auto_update_depth`
    /// (mpd `src/db/update/InotifyUpdate.cxx`).
    max_depth: Option<u32>,
    /// Mirrors `[playlist].embedded_cue_as_directory` (default `true`): when
    /// `false`, a watched FLAC create/modify never creates embedded-cue
    /// virtual track rows (and clears any that already exist for it).
    embedded_cue_as_directory: bool,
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
            max_depth: None,
            embedded_cue_as_directory: true,
        })
    }

    /// Mirrors `[playlist].embedded_cue_as_directory` (default `true`).
    pub fn set_embedded_cue_as_directory(&mut self, enabled: bool) {
        self.embedded_cue_as_directory = enabled;
    }

    /// Bounds event processing to `depth` directory levels below the music
    /// directory (`None` = unlimited, the default). Matches mpd.conf's
    /// `auto_update_depth`.
    pub fn set_max_depth(&mut self, depth: Option<u32>) {
        self.max_depth = depth;
    }

    /// Start watching the music directory
    pub async fn start(&mut self) -> Result<()> {
        info!("starting filesystem watcher for {:?}", self.music_dir);

        let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_SIZE);
        let db = Arc::clone(&self.db);
        let event_bus = self.event_bus.clone();
        let music_dir = self.music_dir.clone();
        let embedded_cue_as_directory = self.embedded_cue_as_directory;
        let max_depth = self.max_depth;

        // Create debouncer
        let debouncer = new_debouncer(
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

        // Watch the music directory recursively
        let mut watcher = debouncer;
        watcher
            .watch(&self.music_dir, RecursiveMode::Recursive)
            .map_err(|e| RmpdError::Library(format!("Failed to watch directory: {e}")))?;

        self.debouncer = Some(watcher);

        // Emit start event
        self.event_bus.emit(RmpdEvent::FilesystemWatchStarted);

        // Spawn event handler task
        tokio::spawn(async move {
            while let Some(result) = rx.recv().await {
                match result {
                    Ok(events) => {
                        for event in events {
                            if let Err(e) = handle_fs_event(
                                &event,
                                &music_dir,
                                &db,
                                &event_bus,
                                max_depth,
                                embedded_cue_as_directory,
                            )
                            .await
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

/// Whether `path`, somewhere under `music_dir`, is excluded by a
/// `.mpdignore` file along its ancestor chain — the same parent-inherited
/// semantics `Scanner::collect_audio_files` applies during a full scan (mpd
/// `src/db/update/ExcludeList.cxx`), so a watched change under an ignored
/// path never resurrects it between scans.
fn is_path_mpdignore_excluded(music_dir: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(music_dir) else {
        return false;
    };

    let mut dir = music_dir.to_path_buf();
    let mut patterns = crate::scanner::load_mpdignore(&dir);
    let components: Vec<_> = rel.components().collect();

    for (i, component) in components.iter().enumerate() {
        let name = component.as_os_str().to_string_lossy();
        if crate::scanner::is_mpdignore_excluded(&patterns, &name) {
            return true;
        }
        if i + 1 < components.len() {
            // Not the leaf yet: `component` is a directory we're about to
            // descend into, so pick up its own `.mpdignore` for the next level.
            dir.push(component.as_os_str());
            patterns.extend(crate::scanner::load_mpdignore(&dir));
        }
    }

    false
}

async fn handle_fs_event(
    event: &Event,
    music_dir: &Path,
    db: &Arc<Mutex<Database>>,
    event_bus: &EventBus,
    max_depth: Option<u32>,
    embedded_cue_as_directory: bool,
) -> Result<()> {
    // Filter out non-audio files and hidden files
    let is_audio_file = |path: &Path| -> bool {
        if let Some(name) = path.file_name()
            && name.to_string_lossy().starts_with('.')
        {
            return false; // Skip hidden files
        }

        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(crate::metadata::MetadataExtractor::is_supported_extension)
    };

    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) => {
            for path in &event.paths {
                if exceeds_max_depth(music_dir, path, max_depth)
                    || is_path_mpdignore_excluded(music_dir, path)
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
                        rescan_appeared_directory(
                            path,
                            music_dir,
                            db,
                            event_bus,
                            embedded_cue_as_directory,
                        )
                        .await?;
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
                    Ok::<_, RmpdError>((song, container_tracks))
                })
                .await;

                let (song, container_tracks) = match extraction {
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
                    db_guard.add_song(&song_for_db)?;
                    db_guard.sync_container_tracks(&path_for_db, &container_tracks)?;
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
                if exceeds_max_depth(music_dir, path, max_depth)
                    || is_path_mpdignore_excluded(music_dir, path)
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
    remove_rows_under(db, event_bus, &rel_str).await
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
    embedded_cue_as_directory: bool,
) -> Result<()> {
    let Ok(rel) = path.strip_prefix(music_dir) else {
        return Ok(());
    };
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
        || !path.is_dir()
    {
        return Ok(());
    }

    debug!("directory appeared, scanning: {}", rel.display());
    let db_for_task = Arc::clone(db);
    let scan_bus = event_bus.clone();
    let music_dir = music_dir.to_path_buf();
    let path = path.to_path_buf();
    let parent_rel = rel
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let deleted = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let scanner = crate::scanner::Scanner::new(scan_bus, true)
            .with_embedded_cue_as_directory(embedded_cue_as_directory);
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
    rel: &str,
) -> Result<()> {
    let db_for_task = Arc::clone(db);
    let rel_for_db = rel.to_string();
    let deleted = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let db_guard = db_for_task.blocking_lock();
        let paths = db_guard.list_local_song_paths_under(&rel_for_db)?;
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
        handle_fs_event(&event, &music_dir, &db, &event_bus, None, true)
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
        handle_fs_event(&event, &music_dir, &db, &event_bus, None, true)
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
        handle_fs_event(&event, &music_dir, &db, &event_bus, None, true)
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
        handle_fs_event(&event, &music_dir, &db, &event_bus, None, true)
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
}
