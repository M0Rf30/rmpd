// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::discovery::DiscoveryService;
use rmpd_core::event::EventBus;
use rmpd_core::history::HistoryLog;
use rmpd_core::messaging::MessageBroker;
use rmpd_core::partition::PartitionManager;
use rmpd_core::queue::Queue;
use rmpd_core::state::PlayerStatus;
use rmpd_core::storage::MountRegistry;
use rmpd_player::PlaybackEngine;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{RwLock, broadcast};

/// Output device information
#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub id: u32,
    pub name: String,
    pub plugin: String,
    pub enabled: bool,
    pub partition: Option<String>,
    pub config: Option<rmpd_core::config::OutputConfig>,
    pub attributes: std::collections::HashMap<String, String>,
}

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    pub queue: Arc<RwLock<Queue>>,
    pub status: Arc<RwLock<PlayerStatus>>,
    pub engine: Arc<RwLock<PlaybackEngine>>,
    pub atomic_state: Arc<std::sync::atomic::AtomicU8>, // Lock-free state access
    pub event_bus: EventBus,
    pub db_path: Option<String>,
    pub db_pool: Option<Arc<rmpd_library::DbPool>>,
    pub music_dir: Option<String>,
    pub playlist_dir: Option<String>,
    pub outputs: Arc<RwLock<Vec<OutputInfo>>>,
    pub start_time: Instant,
    pub message_broker: MessageBroker,
    pub discovery: Option<Arc<DiscoveryService>>,
    pub mount_registry: Arc<MountRegistry>,
    /// Serialises `mount` so its busy/already-mounted checks and the
    /// registration form one atomic step.
    pub mount_lock: Arc<tokio::sync::Mutex<()>>,
    pub partition_manager: Option<Arc<PartitionManager>>,
    pub shutdown_tx: Option<broadcast::Sender<()>>,
    pub disable_actual_mount: bool,
    pub password: Option<String>,
    /// Multiple named passwords, each granting its own permission set
    /// (MPD's `password` config directive can repeat; see
    /// `rmpd_core::config::NetworkConfig::passwords`). The legacy `password`
    /// field above still means "one password granting every permission".
    pub passwords: Vec<rmpd_core::config::PasswordEntry>,
    /// Permissions granted to a connection before it authenticates, when no
    /// more specific rule (`local_permissions`/`host_permissions`) applies.
    /// `None` means "all, unless a password is configured" — see
    /// `crate::connection::resolve_initial_permissions`.
    pub default_permissions: Option<Vec<String>>,
    /// Permissions granted to unauthenticated connections over the local
    /// Unix domain socket. Takes precedence over `host_permissions` and
    /// `default_permissions`.
    pub local_permissions: Option<Vec<String>>,
    /// Per-peer-address permissions for unauthenticated remote (TCP)
    /// connections. IP literal or CIDR match (see `HostPermission`).
    pub host_permissions: Vec<rmpd_core::config::HostPermission>,
    /// Cap on an in-flight command-list batch's total byte size (MPD's
    /// `max_command_list_size`). Defaults to
    /// `crate::server::MAX_COMMAND_LIST_BYTES`.
    pub max_command_list_size: usize,
    /// Cap on a single response's byte size before the connection is
    /// closed (MPD's `max_output_buffer_size`). Defaults to
    /// `crate::server::DEFAULT_MAX_OUTPUT_BUFFER_BYTES`.
    pub max_output_buffer_size: usize,
    /// Cap on queue length (MPD's `max_playlist_length`), enforced with
    /// ACK 51. Defaults to `crate::commands::utils::DEFAULT_MAX_QUEUE_LEN`.
    pub max_playlist_length: u32,
    /// mDNS/Zeroconf instance-name template (`%h` expands to the
    /// hostname), matching MPD's `zeroconf_name`. Default `"rmpd@%h"`.
    pub zeroconf_name: String,
    /// Music-source registry built from `[[source]]` config blocks.
    pub sources: std::sync::Arc<rmpd_source::SourceRegistry>,
    /// Cover-art provider chain built from `[[artwork]]` config blocks
    /// (empty = no remote artwork fallback).
    pub artwork: std::sync::Arc<rmpd_plugin::ArtworkResolver>,
    /// Latest ICY "now playing" title for a remote stream (None when not
    /// streaming or no metadata has arrived). Injected into `currentsong`.
    pub stream_title: Arc<RwLock<Option<String>>>,
    /// Songs that recently started playing (newest last internally), fed by
    /// [`crate::history::spawn_recorder`] and served through the HTTP API's
    /// `core.history.*`. Capacity is `general.history_length`.
    pub history: HistoryLog,
    /// Follow a symlink resolving inside `music_directory` when scanning.
    /// Mirrors `general.follow_inside_symlinks` from the config file.
    pub follow_inside_symlinks: bool,
    /// Follow a symlink resolving outside `music_directory` when scanning.
    /// Mirrors `general.follow_outside_symlinks` from the config file.
    pub follow_outside_symlinks: bool,
    /// Show a FLAC's embedded CUESHEET as a browsable virtual directory of
    /// per-track songs during library scans. Mirrors
    /// `playlist.embedded_cue_as_directory` from the config file (see
    /// `rmpd_core::config::PlaylistConfig`); `load`/`listplaylist(info)`
    /// expansion of an embedded cue is unaffected by this flag.
    pub embedded_cue_as_directory: bool,
    /// Hide a song from directory listings/`find`/`search` when it is the
    /// physical file underlying embedded-cue virtual tracks. Mirrors
    /// `database.hide_playlist_targets` from the config file.
    pub hide_playlist_targets: bool,
    /// `music_directory` read live from disk (`[database] mode =
    /// "filesystem"`); `None` when local files are scanned into the database.
    pub live_library: Option<Arc<rmpd_library::LiveLibrary>>,
    /// Server whose database is mirrored (`[database] mode = "proxy"`), see
    /// [`crate::proxy`]. Local files are not scanned then.
    pub database_proxy: Option<Arc<rmpd_core::config::DatabaseProxyConfig>>,
    /// Consecutive songs that failed to play since the user last started
    /// playback (MPD `playlist::error_count`). Once it reaches the queue
    /// length, skipping to the next song after a decoder error gives up and
    /// playback stops, instead of looping over a queue of unplayable files.
    pub playback_error_count: Arc<std::sync::atomic::AtomicU32>,
    /// Stop (rather than skip to the next song) when the current song fails
    /// to play (MPD `playlist::stop_on_error`): set when playback was started
    /// by a `seek`/`seekid`, cleared by `play`/`playid`.
    pub stop_on_error: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic counter for library-scan job ids (MPD-style `updating_db`
    /// job numbers).
    job_counter: Arc<std::sync::atomic::AtomicU32>,
    /// Guards against concurrent music-source catalog syncs; a second
    /// `update` while one is running is a no-op (MPD serializes updates).
    source_sync_running: Arc<std::sync::atomic::AtomicBool>,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("event_bus", &self.event_bus)
            .field("db_path", &self.db_path)
            .field("music_dir", &self.music_dir)
            .field("start_time", &self.start_time)
            .finish_non_exhaustive()
    }
}

impl AppState {
    fn build(
        db_path: Option<String>,
        music_dir: Option<String>,
        playlist_dir: Option<String>,
    ) -> Self {
        let event_bus = EventBus::new();
        let status = Arc::new(RwLock::new(PlayerStatus::default()));
        let atomic_state = Arc::new(std::sync::atomic::AtomicU8::new(
            rmpd_core::state::PlayerState::Stop as u8,
        ));
        let engine = PlaybackEngine::new(event_bus.clone(), status.clone(), atomic_state.clone());

        let default_output = OutputInfo {
            id: 0,
            name: "Default Output".to_string(),
            plugin: "cpal".to_string(),
            enabled: true,
            partition: Some("default".to_string()),
            config: Some(rmpd_core::config::OutputConfig::cpal_default()),
            attributes: std::collections::HashMap::new(),
        };

        // Initialize mount registry
        let mount_registry = MountRegistry::new();

        // Initialize partition manager with default partition
        let partition_manager = PartitionManager::new();
        // Note: Creating the default partition is async, so we'll handle it during actual usage
        // For now, partition_manager exists but has no partitions until first command
        // Create a pooled database connection up front (schema is initialised
        // once here). Reused across commands so a chatty client doesn't pay the
        // cost of opening a fresh SQLite connection per request.
        let db_pool = db_path
            .as_ref()
            .and_then(|path| match rmpd_library::DbPool::new(path) {
                Ok(pool) => Some(pool),
                Err(e) => {
                    tracing::warn!("failed to create database connection pool: {e}");
                    None
                }
            });

        Self {
            queue: Arc::new(RwLock::new(Queue::new())),
            status,
            engine: Arc::new(RwLock::new(engine)),
            atomic_state,
            event_bus,
            db_path,
            db_pool,
            music_dir,
            playlist_dir,
            outputs: Arc::new(RwLock::new(vec![default_output])),
            start_time: Instant::now(),
            message_broker: MessageBroker::new(),
            discovery: None,
            mount_registry,
            mount_lock: Arc::new(tokio::sync::Mutex::new(())),
            partition_manager: Some(partition_manager),
            shutdown_tx: None,
            disable_actual_mount: std::env::var("RMPD_DISABLE_ACTUAL_MOUNT")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(false),
            password: None,
            passwords: Vec::new(),
            default_permissions: None,
            local_permissions: None,
            host_permissions: Vec::new(),
            max_command_list_size: crate::server::MAX_COMMAND_LIST_BYTES,
            max_output_buffer_size: crate::server::DEFAULT_MAX_OUTPUT_BUFFER_BYTES,
            max_playlist_length: crate::commands::utils::DEFAULT_MAX_QUEUE_LEN,
            zeroconf_name: "rmpd@%h".to_string(),
            stream_title: Arc::new(RwLock::new(None)),
            history: HistoryLog::default(),
            sources: std::sync::Arc::new(rmpd_source::SourceRegistry::from_config(&[])),
            artwork: std::sync::Arc::new(rmpd_plugin::ArtworkResolver::default()),
            follow_inside_symlinks: true,
            follow_outside_symlinks: true,
            embedded_cue_as_directory: true,
            hide_playlist_targets: true,
            live_library: None,
            database_proxy: None,
            playback_error_count: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            stop_on_error: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            job_counter: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            source_sync_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn new() -> Self {
        Self::build(None, None, None)
    }

    /// Begin a user-initiated playback attempt (`play`, `playid`, `seek`, ...):
    /// forget the previous playback error and the failure streak, and record
    /// whether a failure of this attempt should stop rather than skip to the
    /// next song. Mirrors MPD's `PlayerControl::LockClearError()` followed by
    /// `stop_on_error = ...; error_count = 0` in `playlist::PlayPosition` /
    /// `SeekSongOrder`.
    pub async fn begin_playback_attempt(&self, stop_on_error: bool) {
        self.status.write().await.error = None;
        self.playback_error_count
            .store(0, std::sync::atomic::Ordering::Release);
        self.stop_on_error
            .store(stop_on_error, std::sync::atomic::Ordering::Release);
    }

    pub fn with_paths(db_path: String, music_dir: String) -> Self {
        Self::build(Some(db_path), Some(music_dir), None)
    }

    pub fn with_all_paths(db_path: String, music_dir: String, playlist_dir: String) -> Self {
        Self::build(Some(db_path), Some(music_dir), Some(playlist_dir))
    }

    /// Set the shutdown sender for graceful shutdown support
    pub fn set_shutdown_sender(&mut self, tx: broadcast::Sender<()>) {
        self.shutdown_tx = Some(tx);
    }

    pub fn set_password(&mut self, password: Option<String>) {
        self.password = password;
    }

    /// Configure multiple named passwords (`[[network.passwords]]`), each
    /// granting its own permission set. Complements `set_password`, which
    /// stays for the legacy single "grants everything" password.
    pub fn set_passwords(&mut self, passwords: Vec<rmpd_core::config::PasswordEntry>) {
        self.passwords = passwords;
    }

    /// Configure the pre-auth permission rules (see
    /// `crate::connection::resolve_initial_permissions` for precedence).
    pub fn set_permission_rules(
        &mut self,
        default_permissions: Option<Vec<String>>,
        local_permissions: Option<Vec<String>>,
        host_permissions: Vec<rmpd_core::config::HostPermission>,
    ) {
        self.default_permissions = default_permissions;
        self.local_permissions = local_permissions;
        self.host_permissions = host_permissions;
    }

    /// Set the `network.max_command_list_size` cap (bytes).
    pub fn set_max_command_list_size(&mut self, n: usize) {
        self.max_command_list_size = n;
    }

    /// Set the `network.max_output_buffer_size` cap (bytes).
    pub fn set_max_output_buffer_size(&mut self, n: usize) {
        self.max_output_buffer_size = n;
    }

    /// Set the `general.max_playlist_length` queue cap (songs).
    pub fn set_max_playlist_length(&mut self, n: u32) {
        self.max_playlist_length = n;
    }

    /// Set the play-history capacity (`general.history_length`); `0`
    /// disables recording and drops what was recorded.
    pub fn set_history_length(&mut self, n: usize) {
        self.history.set_capacity(n);
    }

    /// Apply `network.zeroconf_enabled`: start the mDNS neighbor-discovery
    /// browser (`listneighbors`) when enabled; otherwise leave it off so no
    /// mDNS socket is opened. Call once at startup.
    pub fn set_zeroconf_enabled(&mut self, enabled: bool) {
        self.discovery = if enabled {
            let discovery = DiscoveryService::new().ok();
            if discovery.is_none() {
                tracing::warn!("failed to initialize network discovery service");
            }
            discovery
        } else {
            None
        };
    }

    /// Set the mDNS/Zeroconf instance-name template (`network.zeroconf_name`).
    pub fn set_zeroconf_name(&mut self, name: String) {
        self.zeroconf_name = name;
    }

    /// Set the music-source registry. Call at startup after building the
    /// registry from `[[source]]` config blocks.
    pub fn set_sources(&mut self, sources: std::sync::Arc<rmpd_source::SourceRegistry>) {
        self.sources = sources;
    }

    /// Install the cover-art provider chain used by `albumart` / `readpicture`
    /// when a song has no local or embedded art.
    pub fn set_artwork(&mut self, artwork: std::sync::Arc<rmpd_plugin::ArtworkResolver>) {
        self.artwork = artwork;
    }

    /// Configure the two independent MPD-style symlink-follow flags
    /// (`general.follow_inside_symlinks`/`general.follow_outside_symlinks`).
    pub fn set_symlink_policy(
        &mut self,
        follow_inside_symlinks: bool,
        follow_outside_symlinks: bool,
    ) {
        self.follow_inside_symlinks = follow_inside_symlinks;
        self.follow_outside_symlinks = follow_outside_symlinks;
    }

    /// Configure `[playlist].embedded_cue_as_directory` and
    /// `[database].hide_playlist_targets`.
    pub fn set_playlist_options(
        &mut self,
        embedded_cue_as_directory: bool,
        hide_playlist_targets: bool,
    ) {
        self.embedded_cue_as_directory = embedded_cue_as_directory;
        self.hide_playlist_targets = hide_playlist_targets;
    }

    /// Apply `[database].mode`. With `Filesystem`, local files are read live
    /// from `music_directory` under the current symlink policy, so call this
    /// after [`set_symlink_policy`](Self::set_symlink_policy).
    pub fn set_database_mode(&mut self, mode: rmpd_core::config::DatabaseMode) {
        self.live_library = match (mode, &self.music_dir) {
            (rmpd_core::config::DatabaseMode::Filesystem, Some(dir)) => {
                Some(Arc::new(rmpd_library::LiveLibrary::new(
                    dir,
                    self.follow_inside_symlinks,
                    self.follow_outside_symlinks,
                )))
            }
            _ => None,
        };
    }

    /// Resolve `song` for the player (see
    /// [`prepare_song_for_playback`](crate::commands::utils::prepare_song_for_playback)).
    ///
    /// Songs mirrored from another server lack two things the MPD protocol
    /// does not carry or rmpd does not store, both read from the files here:
    /// ReplayGain, and the audio file behind a track of an external `.cue`.
    pub async fn prepare_song(
        &self,
        song: &rmpd_core::song::Song,
        range: Option<(f64, f64)>,
    ) -> Result<rmpd_core::playback::PlaybackSong, rmpd_source::SourceError> {
        let mut prepared = crate::commands::utils::prepare_song_for_playback(
            song,
            self.music_dir.as_deref(),
            range,
            &self.sources,
        )
        .await?;
        if self.database_proxy.is_none() || rmpd_core::path::is_uri(prepared.resolved_path.as_str())
        {
            return Ok(prepared);
        }
        let mut path = prepared.resolved_path.clone();
        if let Some(audio) = self.mirrored_cue_audio(song.path.as_str()).await {
            path = rmpd_core::path::resolve_path(&audio, self.music_dir.as_deref()).into();
        }
        let read = tokio::task::spawn_blocking(move || {
            let tags = rmpd_library::MetadataExtractor::extract_from_file(&path);
            (path, tags)
        })
        .await;
        // An unreadable file is reported by the player, which opens it next.
        if let Ok((path, tags)) = read {
            prepared.resolved_path = path;
            if let Ok(file) = tags {
                let song = Arc::make_mut(&mut prepared.song);
                song.replay_gain_track_gain = file.replay_gain_track_gain;
                song.replay_gain_track_peak = file.replay_gain_track_peak;
                song.replay_gain_album_gain = file.replay_gain_album_gain;
                song.replay_gain_album_peak = file.replay_gain_album_peak;
            }
        }
        Ok(prepared)
    }

    /// The audio file (relative to `music_directory`) behind a track of an
    /// external cue sheet mirrored from an MPD server.
    pub(crate) async fn mirrored_cue_audio(&self, uri: &str) -> Option<String> {
        self.database_proxy.as_ref()?;
        let (uri, music_dir) = (camino::Utf8PathBuf::from(uri), self.music_dir.clone()?);
        tokio::task::spawn_blocking(move || crate::proxy::cue_audio(&uri, &music_dir))
            .await
            .ok()?
            .map(camino::Utf8PathBuf::into_string)
    }

    /// The live library, when it serves `uri`: filesystem mode, and `uri` is
    /// a local path (not a URL, not under a music-source mount).
    pub fn live_for(&self, uri: &str) -> Option<&rmpd_library::LiveLibrary> {
        let live = self.live_library.as_deref()?;
        (!rmpd_core::path::is_uri(uri) && !self.sources.owns_path(uri)).then_some(live)
    }

    /// Look up songs by path, in input order. Paths the live library serves
    /// are read from disk (in parallel); every other path comes from `db`.
    /// `None` for a path that neither knows.
    pub fn lookup_songs<S: AsRef<str> + Sync>(
        &self,
        db: Option<&rmpd_library::Database>,
        paths: &[S],
    ) -> Vec<Option<rmpd_core::song::Song>> {
        let mut songs: Vec<Option<rmpd_core::song::Song>> = paths
            .iter()
            .map(|p| {
                let p = p.as_ref();
                if self.live_for(p).is_some() {
                    return None;
                }
                db.and_then(|db| db.get_song_by_path(p).ok().flatten())
            })
            .collect();
        if let Some(live) = self.live_library.as_deref() {
            let (indices, local): (Vec<usize>, Vec<&str>) = paths
                .iter()
                .enumerate()
                .map(|(i, p)| (i, p.as_ref()))
                .filter(|(_, p)| self.live_for(p).is_some())
                .unzip();
            for (i, song) in indices.into_iter().zip(live.songs(&local)) {
                songs[i] = song;
            }
        }
        songs
    }

    /// Spawn a background library scan of the configured music directory.
    ///
    /// Shared by the `update`/`rescan` commands and by auto-update on
    /// startup. `discard` forces re-reading every file's tags even if its
    /// mtime hasn't advanced (MPD's `rescan`; `update` passes `false`).
    ///
    /// Persists an incrementing job id to `status.updating_db` for the scan's
    /// duration (matching MPD's `status` response while a job is running)
    /// and returns it, or `None` if the database/music directory isn't
    /// configured. `Scanner::scan_directory` itself emits the
    /// `update`/`database` idle events.
    ///
    /// MPD semantics: if a scan is already running, `update` does not spawn
    /// a second one — it returns the in-progress job's id.
    pub async fn spawn_library_update(&self, discard: bool) -> Option<u32> {
        self.spawn_library_update_at(discard, None).await
    }

    /// Like [`spawn_library_update`](Self::spawn_library_update), but with
    /// `subtree` (a music-directory-relative path, already validated by the
    /// caller) only that subtree is scanned and pruned, as for MPD's
    /// `update <path>`.
    pub async fn spawn_library_update_at(
        &self,
        discard: bool,
        subtree: Option<&str>,
    ) -> Option<u32> {
        let subtree = subtree.filter(|s| !s.is_empty()).map(str::to_owned);
        let (Some(db_path), Some(music_dir)) = (self.db_path.clone(), self.music_dir.clone())
        else {
            tracing::warn!("library update requested but database/music_dir not configured");
            return None;
        };
        if self.live_library.is_some() {
            // Filesystem mode: there is nothing to scan, every request already
            // reads the disk. The job still completes, and its idle events
            // tell clients to refresh what they show.
            self.event_bus
                .emit(rmpd_core::event::Event::DatabaseUpdateStarted);
            self.event_bus
                .emit(rmpd_core::event::Event::DatabaseUpdateFinished);
            return Some(
                self.job_counter
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1,
            );
        }
        let follow_inside_symlinks = self.follow_inside_symlinks;
        let follow_outside_symlinks = self.follow_outside_symlinks;
        let embedded_cue_as_directory = self.embedded_cue_as_directory;
        let event_bus = self.event_bus.clone();
        let status = self.status.clone();

        let job_id = {
            let mut status_guard = self.status.write().await;
            if let Some(existing) = status_guard.updating_db {
                // A scan is already running; report its job id rather than
                // spawning a concurrent one (MPD's `update` behavior).
                return Some(existing);
            }
            let next = self
                .job_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            status_guard.updating_db = Some(next);
            next
        };

        tokio::spawn(async move {
            tracing::info!("starting library update (job {job_id})");
            let result = tokio::task::spawn_blocking(move || {
                let db = rmpd_library::Database::open(&db_path)?;
                let scanner = rmpd_library::Scanner::new(event_bus, false)
                    .with_symlink_policy(follow_inside_symlinks, follow_outside_symlinks)
                    .with_force_rescan(discard)
                    .with_embedded_cue_as_directory(embedded_cue_as_directory);
                match subtree {
                    Some(sub) => scanner.scan_subtree(
                        &db,
                        std::path::Path::new(&music_dir),
                        &std::path::Path::new(&music_dir).join(sub),
                    ),
                    None => scanner.scan_directory(&db, std::path::Path::new(&music_dir)),
                }
            })
            .await;

            match result {
                Ok(Ok(stats)) => tracing::info!(
                    "library scan complete: {} scanned, {} added, {} updated, {} removed, {} errors",
                    stats.scanned,
                    stats.added,
                    stats.updated,
                    stats.removed,
                    stats.errors
                ),
                Ok(Err(e)) => tracing::error!("library update failed: {}", e),
                Err(e) => tracing::error!("library update task panicked: {}", e),
            }

            status.write().await.updating_db = None;
        });

        Some(job_id)
    }

    /// Spawn a background source sync for every enabled music source.
    ///
    /// Each source is pinged first; on success the catalog is synced into the
    /// database via `rmpd_source::sync_source`. Sources that fail ping are
    /// skipped (cached rows are kept intact). Emits `DatabaseUpdateStarted` /
    /// `DatabaseUpdateFinished` idle events so waiting clients wake up.
    /// Does nothing when no sources are configured or the database is absent,
    /// and when a sync is already running (MPD serializes updates rather
    /// than racing concurrent `clear_source`+insert transactions).
    pub fn spawn_source_sync(&self) {
        let db_path = match self.db_path.clone() {
            Some(p) => p,
            None => return,
        };
        let sources = self.sources.clone();
        if sources.is_empty() {
            return;
        }
        if self
            .source_sync_running
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            tracing::debug!("source sync already in progress, skipping");
            return;
        }
        let event_bus = self.event_bus.clone();
        let running = self.source_sync_running.clone();

        tokio::spawn(async move {
            event_bus.emit(rmpd_core::event::Event::DatabaseUpdateStarted);
            for source in sources.iter() {
                let scheme = source.scheme().to_owned();
                let name = source.name().to_owned();
                if source.sync_policy() == rmpd_source::SyncPolicy::OnDemand {
                    tracing::debug!(
                        "music source '{}://{}' is on-demand, not syncing",
                        scheme,
                        name
                    );
                    continue;
                }
                match source.ping().await {
                    Ok(()) => {
                        tracing::info!("syncing music source '{}://{}'", scheme, name);
                        match rmpd_source::sync_source(source, &db_path).await {
                            Ok(count) => {
                                tracing::info!(
                                    "music source '{}://{}' synced {} songs",
                                    scheme,
                                    name,
                                    count
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "music source '{}://{}' sync error: {}",
                                    scheme,
                                    name,
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "music source '{}://{}' ping failed, skipping sync: {}",
                            scheme,
                            name,
                            e
                        );
                    }
                }
            }
            event_bus.emit(rmpd_core::event::Event::DatabaseUpdateFinished);
            running.store(false, std::sync::atomic::Ordering::Release);
        });
    }

    /// Poll the hardware mixers (about once per second, only while one is
    /// active) and, when another application moved the volume, sync
    /// `status.volume` and emit `Event::VolumeChanged` so `idle mixer` fires.
    /// Stops on shutdown.
    pub fn spawn_mixer_watch(&self) {
        let state = self.clone();
        let mut shutdown_rx = self.shutdown_tx.as_ref().map(|tx| tx.subscribe());
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(MIXER_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                match shutdown_rx.as_mut() {
                    Some(rx) => {
                        tokio::select! {
                            _ = interval.tick() => {}
                            _ = rx.recv() => break,
                        }
                    }
                    None => {
                        interval.tick().await;
                    }
                }
                let mixers = state.engine.read().await.hardware_mixers();
                let Some(mixers) = mixers else { continue };
                // ALSA access blocks; keep it off the async workers.
                let Ok(hardware) =
                    tokio::task::spawn_blocking(move || mixers.hardware_volume()).await
                else {
                    continue;
                };
                let current = state.status.read().await.volume;
                if let Some(v) = external_volume_change(current, hardware) {
                    state.status.write().await.volume = v;
                    state
                        .event_bus
                        .emit(rmpd_core::event::Event::VolumeChanged(v));
                }
            }
        });
    }

    pub async fn set_outputs_from_config(
        &self,
        outputs: &[rmpd_core::config::OutputConfig],
        default_name: &str,
    ) {
        let built: Vec<OutputInfo> = if outputs.is_empty() {
            vec![OutputInfo {
                id: 0,
                name: if default_name.is_empty() || default_name == "default" {
                    "Default Output".to_string()
                } else {
                    default_name.to_string()
                },
                plugin: "cpal".to_string(),
                enabled: true,
                partition: Some("default".to_string()),
                config: Some(rmpd_core::config::OutputConfig::cpal_default()),
                attributes: std::collections::HashMap::new(),
            }]
        } else {
            outputs
                .iter()
                .enumerate()
                .map(|(i, c)| OutputInfo {
                    id: i as u32,
                    name: c.name.clone(),
                    plugin: c.output_type.clone(),
                    enabled: c.enabled,
                    partition: Some("default".to_string()),
                    config: Some(c.clone()),
                    attributes: std::collections::HashMap::new(),
                })
                .collect()
        };
        *self.outputs.write().await = built;
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// How often hardware mixers are polled for external volume changes.
const MIXER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The new volume when the hardware mixer reports a level different from the
/// tracked one, `None` when unchanged or when no hardware mixer reports.
fn external_volume_change(tracked: u8, hardware: Option<u8>) -> Option<u8> {
    hardware.filter(|v| *v != tracked)
}

#[cfg(test)]
mod mixer_watch_tests {
    use super::external_volume_change;

    #[test]
    fn detects_only_real_changes() {
        assert_eq!(external_volume_change(40, Some(55)), Some(55));
        assert_eq!(external_volume_change(40, Some(40)), None);
        assert_eq!(external_volume_change(40, None), None);
    }
}
