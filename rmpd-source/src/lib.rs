// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! rmpd-source — music-source registry and backends.
//!
//! Provides a compile-time `SOURCE_PLUGINS` registry (see `registry.rs`),
//! the `SourceRegistry` runtime holder stored in `AppState`, and backend
//! implementations. Only `FilesystemSource` ships in PR1; `SubsonicSource`
//! is added in PR2 behind `feature = "subsonic"`.
//!
//! `sync_source` (PR5 catalog-sync integration) is intentionally absent here.

#[cfg(any(
    feature = "jellyfin",
    feature = "podcast",
    feature = "radio",
    feature = "soulseek",
    feature = "subsonic"
))]
mod common;
pub mod filesystem;
#[cfg(feature = "jellyfin")]
pub mod jellyfin;
#[cfg(feature = "podcast")]
pub mod podcast;
#[cfg(feature = "radio")]
pub mod radio;
pub mod registry;
#[cfg(feature = "radio")]
pub mod somafm;
#[cfg(feature = "soulseek")]
pub mod soulseek;
#[cfg(feature = "subsonic")]
pub mod subsonic;

// Re-export the SPI types so callers only need to depend on `rmpd-source`.
pub use registry::{SOURCE_PLUGINS, SourceFactory, SourcePlugin, create_source};
pub use rmpd_plugin::source::{
    MusicSource, SourceEntry, SourceError, SourceResult, SyncPolicy, TagEntry,
};

use rmpd_core::config::SourceConfig;
use rmpd_core::filter_match::CompiledFilter;
use rmpd_core::song::Song;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// Upper bound on songs collected by [`SourceRegistry::expand_on_demand`].
pub const ON_DEMAND_MAX_SONGS: usize = 1000;
/// Upper bound on directories browsed by [`SourceRegistry::expand_on_demand`].
pub const ON_DEMAND_MAX_DIRS: usize = 200;
/// How long a library query waits for one on-demand source.
pub const ON_DEMAND_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

// ─── SourceRegistry ──────────────────────────────────────────────────────────

/// Runtime container for all live `MusicSource` instances, built from the
/// `[[source]]` config blocks at startup.
///
/// Stored in `AppState` (see PR3 wiring). Shared across Tokio tasks via
/// `Arc<RwLock<…>>` — the registry itself is `Send + Sync` because every
/// element is `Box<dyn MusicSource: Send + Sync>`.
pub struct SourceRegistry {
    pub sources: Vec<Box<dyn MusicSource>>,
}

impl SourceRegistry {
    /// Build a registry from a slice of `[[source]]` config blocks.
    ///
    /// Only `enabled` entries are kept. Construction failures are logged via
    /// `tracing::warn!` and skipped so a single bad config block does not
    /// abort startup.
    pub fn from_config(cfgs: &[SourceConfig]) -> Self {
        let mut sources: Vec<Box<dyn MusicSource>> = Vec::new();
        for cfg in cfgs {
            if !cfg.enabled {
                continue;
            }
            match create_source(cfg) {
                Ok(source) => sources.push(source),
                Err(e) => warn!(
                    name = %cfg.name,
                    source_type = %cfg.source_type,
                    "failed to initialise source, skipping: {e}",
                ),
            }
        }
        Self { sources }
    }

    /// Iterate over all live sources.
    pub fn iter(&self) -> impl Iterator<Item = &dyn MusicSource> {
        self.sources.iter().map(|s| s.as_ref())
    }

    /// Find the source that owns `path` by matching the first `/`-segment (the
    /// mount point) against each source's [`name`](MusicSource::name).
    ///
    /// Mount-style virtual paths are `<name>/<artist>/<album>/<id>[.<suffix>]`
    /// with no `scheme://` prefix, mirroring how MPD surfaces mounted remote
    /// storage under a plain top-level directory. Returns `None` when no live
    /// source claims the path's mount point.
    pub fn owning_source(&self, path: &str) -> Option<&dyn MusicSource> {
        let mount = path.split('/').next().unwrap_or(path);
        if mount.is_empty() {
            return None;
        }
        self.sources
            .iter()
            .find(|s| s.name() == mount)
            .map(|s| s.as_ref())
    }

    /// `true` when a live source owns `path` (mount-point match). Convenience
    /// over [`owning_source`](Self::owning_source) for command routing.
    pub fn owns_path(&self, path: &str) -> bool {
        self.owning_source(path).is_some()
    }

    /// Resolve a mount-style virtual path to a directly-playable stream URL.
    ///
    /// Locates the owning source via the first segment, recovers the remote id
    /// from the last segment (stripping a trailing audio extension), and calls
    /// `source.resolve_stream_uri(id)`.
    pub async fn resolve_stream_uri(&self, path: &str) -> SourceResult<String> {
        let source = self
            .owning_source(path)
            .ok_or_else(|| SourceError::NotFound(format!("no source owns path: {path}")))?;
        source.resolve_stream_uri(extract_remote_id(path)).await
    }

    /// Fetch cover-art bytes for a mount-style virtual path, using the remote
    /// id recovered from the last segment. Returns `Ok(None)` when the path is
    /// unowned or the source has no art for it.
    pub async fn cover_art(&self, path: &str) -> SourceResult<Option<Vec<u8>>> {
        let Some(source) = self.owning_source(path) else {
            return Ok(None);
        };
        source.cover_art(extract_remote_id(path)).await
    }

    /// Browse a mount-style path under an [`SyncPolicy::OnDemand`] source by
    /// delegating to [`MusicSource::browse`] (the path after the mount
    /// segment is the source-relative directory; `""` is the source root).
    ///
    /// Returns `None` when no live source owns `path` or the owner is
    /// `Full`-synced (its entries live in the database instead).
    pub async fn browse_on_demand(&self, path: &str) -> Option<SourceResult<Vec<SourceEntry>>> {
        let source = self.owning_source(path)?;
        if source.sync_policy() != SyncPolicy::OnDemand {
            return None;
        }
        let dir = path.split_once('/').map_or("", |(_, rest)| rest);
        Some(source.browse(dir).await)
    }

    /// Resolve a single song under an [`SyncPolicy::OnDemand`] mount via
    /// [`MusicSource::lookup`], so it can be queued without a catalog row.
    ///
    /// The returned song's `path` is forced to `uri` (the mount-style path the
    /// client used) so [`resolve_stream_uri`](Self::resolve_stream_uri) finds
    /// the owning source again at playback time.
    ///
    /// Returns `None` when no live source owns `uri` or the owner is
    /// `Full`-synced; `Some(Ok(None))` when the source does not know the song.
    pub async fn lookup_on_demand(&self, uri: &str) -> Option<SourceResult<Option<Song>>> {
        let source = self.owning_source(uri)?;
        if source.sync_policy() != SyncPolicy::OnDemand {
            return None;
        }
        Some(source.lookup(uri).await.map(|opt| {
            opt.map(|mut song| {
                song.path = camino::Utf8PathBuf::from(uri);
                song
            })
        }))
    }

    /// Expand an [`SyncPolicy::OnDemand`] directory into its songs by walking
    /// [`MusicSource::browse`] depth-first (sub-directories are descended).
    ///
    /// The walk is bounded so a huge remote tree cannot hang or flood the
    /// queue: at most [`ON_DEMAND_MAX_SONGS`] songs are collected and at most
    /// [`ON_DEMAND_MAX_DIRS`] directories are browsed; anything beyond is
    /// silently dropped (a warning is logged). Browse errors on the starting
    /// directory are returned; errors on nested directories are skipped.
    ///
    /// Returns `None` when no live source owns `path` or the owner is
    /// `Full`-synced.
    pub async fn expand_on_demand(&self, path: &str) -> Option<SourceResult<Vec<Song>>> {
        let source = self.owning_source(path)?;
        if source.sync_policy() != SyncPolicy::OnDemand {
            return None;
        }
        Some(expand_dir(source, path).await)
    }

    /// The songs matching `filter` that the [`SyncPolicy::OnDemand`] sources
    /// return through [`MusicSource::find_songs`], asked concurrently, in
    /// source order, each path once. A failing source is logged and skipped.
    pub async fn find_on_demand(self: &Arc<Self>, filter: &CompiledFilter) -> Vec<Song> {
        let answers = self
            .ask_on_demand(|registry, index| {
                let expr = filter.expression().clone();
                async move { registry.sources[index].find_songs(&expr).await }
            })
            .await;
        let mut seen = HashSet::new();
        answers
            .into_iter()
            .flatten()
            .filter(|s| filter.matches(s, 0) && seen.insert(s.path.clone()))
            .collect()
    }

    /// The entries every [`SyncPolicy::OnDemand`] source offers for `tag`
    /// and `groups` through [`MusicSource::tag_entries`], asked concurrently,
    /// in source order. A failing source is logged and skipped.
    pub async fn tag_entries_on_demand(
        self: &Arc<Self>,
        tag: &str,
        groups: &[String],
    ) -> Vec<TagEntry> {
        let answers = self
            .ask_on_demand(|registry, index| {
                let tag = tag.to_owned();
                let groups = groups.to_vec();
                async move { registry.sources[index].tag_entries(&tag, &groups).await }
            })
            .await;
        answers.into_iter().flatten().collect()
    }

    /// Whether any source is [`SyncPolicy::OnDemand`].
    pub fn has_on_demand(&self) -> bool {
        self.sources
            .iter()
            .any(|s| s.sync_policy() == SyncPolicy::OnDemand)
    }

    /// The answers of the [`SyncPolicy::OnDemand`] sources to `ask`, which
    /// gets the registry and a source index. Asked concurrently, returned in
    /// source order. A source that fails or takes longer than
    /// [`ON_DEMAND_QUERY_TIMEOUT`] is logged and skipped. Dropping the
    /// returned future stops the sources' tasks.
    async fn ask_on_demand<T, Fut>(
        self: &Arc<Self>,
        ask: impl Fn(Arc<Self>, usize) -> Fut,
    ) -> Vec<T>
    where
        T: Send + 'static,
        Fut: Future<Output = SourceResult<T>> + Send + 'static,
    {
        let mut tasks = tokio::task::JoinSet::new();
        let mut indices = HashMap::new();
        for (index, source) in self.sources.iter().enumerate() {
            if source.sync_policy() == SyncPolicy::OnDemand {
                let answer =
                    tokio::time::timeout(ON_DEMAND_QUERY_TIMEOUT, ask(Arc::clone(self), index));
                let task = tasks.spawn(async move { (index, answer.await) });
                indices.insert(task.id(), index);
            }
        }
        let mut answers = Vec::with_capacity(tasks.len());
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((index, Ok(Ok(answer)))) => answers.push((index, answer)),
                Ok((index, Ok(Err(e)))) => {
                    let name = self.sources[index].name();
                    warn!(source = %name, "library query failed, skipping the source: {e}");
                }
                Ok((index, Err(_))) => {
                    let name = self.sources[index].name();
                    warn!(
                        source = %name,
                        "library query took longer than {}s, skipping the source",
                        ON_DEMAND_QUERY_TIMEOUT.as_secs()
                    );
                }
                Err(e) => {
                    let name = self.sources[indices[&e.id()]].name();
                    warn!(source = %name, "library query task failed, skipping the source: {e}");
                }
            }
        }
        answers.sort_by_key(|(index, _)| *index);
        answers.into_iter().map(|(_, answer)| answer).collect()
    }

    /// Number of live sources.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// True when no live sources are registered.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

/// Sync a music source's catalog into the local database.
///
/// Calls `source.list_all()`, then atomically replaces every cached row for
/// that source via `Database::with_transaction`: `clear_source` followed by
/// `add_source_song` for each song, then `prune_empty_source_directories` so
/// directory rows only the previous catalog referenced (renamed folders, a
/// changed Subsonic `layout`, …) do not linger as empty folders under the
/// mount — all inside one BEGIN/COMMIT. A failure partway through rolls back
/// the whole batch, so the catalog never ends up with the old rows gone and
/// only some new rows inserted. Returns the number of songs inserted.
///
/// This function is `async` because `list_all` does network I/O; the DB work
/// runs on a blocking thread so libsqlite does not stall the Tokio runtime.
pub async fn sync_source(source: &dyn MusicSource, db_path: &str) -> Result<usize, SourceError> {
    if source.sync_policy() == SyncPolicy::OnDemand {
        // Never mirrored: browsing is delegated to `MusicSource::browse`.
        return Ok(0);
    }
    let songs = source.list_all().await?;
    let count = songs.len();
    let token = format!("{}:{}", source.scheme(), source.name());
    let mount = source.name().to_owned();
    let db_path = db_path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<usize, SourceError> {
        let db = rmpd_library::Database::open(&db_path)
            .map_err(|e| SourceError::Protocol(format!("failed to open database: {e}")))?;
        db.with_transaction(|db| {
            let removed = db.clear_source(&token)?;
            if songs.is_empty() && removed > 0 {
                // An empty catalog over a populated one is a transient or
                // broken server answer far more often than a deleted library;
                // erroring rolls the transaction back and keeps the old rows.
                return Err(rmpd_core::error::RmpdError::Library(format!(
                    "source '{mount}' returned an empty catalog; keeping {removed} cached songs"
                )));
            }
            for song in &songs {
                db.add_source_song(song, &token)?;
            }
            let pruned = db.prune_empty_source_directories(&mount)?;
            if pruned > 0 {
                tracing::debug!("source '{mount}': pruned {pruned} stale directory rows");
            }
            Ok(count)
        })
        .map_err(|e| SourceError::Protocol(format!("sync_source transaction failed: {e}")))
    })
    .await
    .map_err(|e| SourceError::Protocol(format!("sync task panicked: {e}")))?
}

/// Depth-first walk of `start` (a mount-style path) through `source.browse`,
/// bounded by [`ON_DEMAND_MAX_SONGS`] / [`ON_DEMAND_MAX_DIRS`].
async fn expand_dir(source: &dyn MusicSource, start: &str) -> SourceResult<Vec<Song>> {
    let rel = |p: &str| {
        p.split_once('/')
            .map_or(String::new(), |(_, r)| r.to_owned())
    };
    let mut songs: Vec<Song> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Stack of mount-style directory paths still to browse (LIFO; children are
    // pushed reversed so they are visited in listing order).
    let mut stack = vec![start.to_owned()];
    let mut browsed = 0usize;
    seen.insert(start.to_owned());
    while let Some(dir) = stack.pop() {
        if browsed >= ON_DEMAND_MAX_DIRS || songs.len() >= ON_DEMAND_MAX_SONGS {
            warn!(
                "on-demand expansion of {start} truncated ({} songs, {browsed} dirs)",
                songs.len()
            );
            break;
        }
        browsed += 1;
        let entries = match source.browse(&rel(&dir)).await {
            Ok(e) => e,
            Err(e) if dir == start => return Err(e),
            Err(e) => {
                warn!("skipping unbrowsable on-demand directory {dir}: {e}");
                continue;
            }
        };
        let mut subdirs = Vec::new();
        for entry in entries {
            match entry {
                SourceEntry::Song(song) => {
                    if songs.len() < ON_DEMAND_MAX_SONGS {
                        songs.push(song);
                    }
                }
                SourceEntry::Dir(d) => {
                    if seen.insert(d.clone()) {
                        subdirs.push(d);
                    }
                }
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(songs)
}

// ─── Path helpers ──────────────────────────────────────────────────────────────

/// Known audio-file extensions appended to a virtual leaf by a source's song
/// mapper (e.g. Subsonic's `Child.suffix`). Compared case-insensitively when
/// recovering the bare remote id from a mount-style path.
const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "m4a", "aac", "mp4", "wav", "wv", "ape", "wma", "alac",
    "aif", "aiff", "dsf", "dff",
];

/// Recover the raw remote id from a mount-style path's last `/`-segment by
/// stripping a trailing known audio extension (case-insensitive).
///
/// `map_song` builds the leaf as `<id>[.<suffix>]`; the id itself is never
/// encoded and Subsonic ids are opaque tokens, so removing a recognized audio
/// extension yields the exact id the backend expects. A leaf without such an
/// extension (no suffix was appended) is returned unchanged.
fn extract_remote_id(path: &str) -> &str {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    if let Some((stem, ext)) = leaf.rsplit_once('.')
        && AUDIO_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
    {
        return stem;
    }
    leaf
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::FilesystemSource;
    use async_trait::async_trait;
    use camino::Utf8PathBuf;
    use rmpd_core::filter::FilterExpression;
    use rmpd_core::song::Song;

    /// Mock `MusicSource` for `sync_source` tests: `list_all` returns a fixed
    /// set of songs.
    struct MockSource {
        name: &'static str,
        songs: Vec<Song>,
    }

    #[async_trait]
    impl MusicSource for MockSource {
        fn scheme(&self) -> &str {
            "mock"
        }
        fn name(&self) -> &str {
            self.name
        }
        async fn ping(&self) -> SourceResult<()> {
            Ok(())
        }
        async fn browse(&self, _dir: &str) -> SourceResult<Vec<SourceEntry>> {
            Ok(Vec::new())
        }
        async fn list_all(&self) -> SourceResult<Vec<Song>> {
            Ok(self.songs.clone())
        }
        async fn search(&self, _query: &str) -> SourceResult<Vec<Song>> {
            Ok(Vec::new())
        }
        async fn resolve_stream_uri(&self, _song_id: &str) -> SourceResult<String> {
            Err(SourceError::NotFound("mock".to_owned()))
        }
    }

    fn make_song(path: &str) -> Song {
        Song {
            id: 0,
            path: Utf8PathBuf::from(path),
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
            tags: vec![("title".into(), "Test".to_owned())],
        }
    }

    /// A full resync replaces every previously-cached row for the source in
    /// one transaction: a second sync with a smaller song set must leave no
    /// stale rows behind (proves `clear_source` + inserts committed together).
    #[tokio::test]
    async fn sync_source_replaces_stale_rows_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let db_path = db_path.to_str().expect("utf8 path").to_owned();

        let first = MockSource {
            name: "mock",
            songs: vec![
                make_song("mock/a/one.mp3"),
                make_song("mock/a/two.mp3"),
                make_song("mock/a/three.mp3"),
            ],
        };
        let count = sync_source(&first, &db_path).await.expect("first sync");
        assert_eq!(count, 3);

        let second = MockSource {
            name: "mock",
            songs: vec![make_song("mock/a/one.mp3")],
        };
        let count = sync_source(&second, &db_path).await.expect("second sync");
        assert_eq!(count, 1);

        // Verify the stale rows from the first sync are gone, not just
        // shadowed: open the DB directly and count rows for this source.
        let db = rmpd_library::Database::open(&db_path).expect("reopen db");
        let remaining = db
            .list_all_songs()
            .expect("list songs")
            .into_iter()
            .filter(|s| s.path.as_str().starts_with("mock/a/"))
            .count();
        assert_eq!(
            remaining, 1,
            "resync must remove rows dropped from the source"
        );
    }

    /// An empty `list_all` over a populated catalog must not wipe it.
    #[tokio::test]
    async fn sync_source_refuses_empty_catalog_over_populated_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let db_path = db_path.to_str().expect("utf8 path").to_owned();

        let full = MockSource {
            name: "mock",
            songs: vec![make_song("mock/a/one.mp3"), make_song("mock/a/two.mp3")],
        };
        sync_source(&full, &db_path).await.expect("first sync");

        let empty = MockSource {
            name: "mock",
            songs: Vec::new(),
        };
        assert!(sync_source(&empty, &db_path).await.is_err());

        let db = rmpd_library::Database::open(&db_path).expect("reopen db");
        assert_eq!(db.list_all_songs().expect("list").len(), 2);

        // An empty catalog over an empty one is fine.
        let dir2 = tempfile::tempdir().expect("tempdir");
        let db2 = dir2.path().join("t2.db");
        let n = sync_source(&empty, db2.to_str().unwrap())
            .await
            .expect("empty sync");
        assert_eq!(n, 0);
    }

    /// A resync whose virtual paths moved (e.g. a Subsonic `layout` change
    /// from tags to folders, or a folder renamed on the server) must not leave
    /// the previous directory chain behind as empty folders: `lsinfo mock`
    /// afterwards lists only directories the new catalog uses.
    #[tokio::test]
    async fn sync_source_prunes_directories_of_previous_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let db_path = db_path.to_str().expect("utf8 path").to_owned();

        let tags = MockSource {
            name: "mock",
            songs: vec![
                make_song("mock/Artist/Album/s1.flac"),
                make_song("mock/Artist/Album/s2.flac"),
            ],
        };
        sync_source(&tags, &db_path).await.expect("tags sync");

        let folders = MockSource {
            name: "mock",
            songs: vec![
                make_song("mock/Rock/Live/s1.flac"),
                make_song("mock/Rock/Live/s2.flac"),
            ],
        };
        sync_source(&folders, &db_path).await.expect("folders sync");

        let db = rmpd_library::Database::open(&db_path).expect("reopen db");
        let top: Vec<String> = db
            .list_directory("mock")
            .expect("list mount")
            .directories
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(top, vec!["mock/Rock"], "old Artist chain must be pruned");
        assert!(
            db.list_directory("mock/Artist").is_err(),
            "stale directory row must be gone"
        );
        assert_eq!(db.list_directory("mock/Rock/Live").unwrap().songs.len(), 2);
    }

    fn make_registry_with_home() -> SourceRegistry {
        let source = Box::new(FilesystemSource {
            name: "home".to_owned(),
            music_dir: Utf8PathBuf::from("/music"),
            db_path: "/tmp/test.db".to_owned(),
        }) as Box<dyn MusicSource>;
        SourceRegistry {
            sources: vec![source],
        }
    }

    /// Registry with one `Full`-synced source named `home`.
    fn make_full_registry_with_home() -> SourceRegistry {
        SourceRegistry {
            sources: vec![Box::new(MockSource {
                name: "home",
                songs: Vec::new(),
            }) as Box<dyn MusicSource>],
        }
    }

    /// Syncing a `filesystem` source must leave the local rows it reports
    /// untouched: re-inserting them as remote rows would tag them
    /// `source = 'file:home'` (so scan pruning ignores them) and the next
    /// resync's `clear_source` would delete them.
    #[tokio::test]
    async fn sync_source_never_mirrors_filesystem_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let db_path = db_path.to_str().expect("utf8 path").to_owned();
        {
            let db = rmpd_library::Database::open(&db_path).expect("open db");
            db.add_song(&make_song("Album/a.flac")).expect("add local");
        }

        let source = FilesystemSource {
            name: "home".to_owned(),
            music_dir: Utf8PathBuf::from(dir.path().to_str().expect("utf8 path")),
            db_path: db_path.clone(),
        };
        assert_eq!(sync_source(&source, &db_path).await.expect("sync"), 0);

        let db = rmpd_library::Database::open(&db_path).expect("reopen db");
        let local = db.list_local_song_paths_under("").expect("list local");
        assert_eq!(local, vec!["Album/a.flac".to_owned()]);
    }

    #[test]
    fn owning_source_matches_first_segment() {
        let reg = make_registry_with_home();
        let source = reg.owning_source("home/Artist/Album/id.flac");
        assert!(source.is_some(), "should own a path under the 'home' mount");
        assert_eq!(source.unwrap().name(), "home");
    }

    #[test]
    fn owning_source_none_for_unowned_mount() {
        let reg = make_registry_with_home();
        assert!(reg.owning_source("other/Artist/Album/id").is_none());
        // A bare radio URI's first segment ("http:") never matches a mount name.
        assert!(reg.owning_source("http://radio.example/stream").is_none());
        assert!(reg.owning_source("").is_none());
    }

    #[test]
    fn owns_path_is_owning_source_predicate() {
        let reg = make_registry_with_home();
        assert!(reg.owns_path("home/a/b/c.mp3"));
        assert!(!reg.owns_path("Music/a/b/c.mp3"));
    }

    #[test]
    fn extract_remote_id_strips_known_audio_extension() {
        // Extension stripped, case-insensitively.
        assert_eq!(extract_remote_id("home/A/B/song-123.flac"), "song-123");
        assert_eq!(extract_remote_id("home/A/B/song-123.FLAC"), "song-123");
        assert_eq!(extract_remote_id("home/A/B/al-7.opus"), "al-7");
        // No extension: returned unchanged (no suffix was appended).
        assert_eq!(extract_remote_id("home/A/B/song-123"), "song-123");
        // Unknown extension is NOT stripped (ids may contain dots).
        assert_eq!(extract_remote_id("home/A/B/id.42"), "id.42");
        // Bare leaf with no separators.
        assert_eq!(extract_remote_id("song-123.mp3"), "song-123");
    }

    /// On-demand mock named `od`: root has a dir `od/a` and song `od/root`;
    /// `od/a` has song `od/a/one`. `lookup` knows only ids `root` / `one`
    /// and returns songs with a *different* path to prove the override.
    struct OnDemandMock;

    #[async_trait]
    impl MusicSource for OnDemandMock {
        fn scheme(&self) -> &str {
            "od"
        }
        fn name(&self) -> &str {
            "od"
        }
        fn sync_policy(&self) -> SyncPolicy {
            SyncPolicy::OnDemand
        }
        async fn ping(&self) -> SourceResult<()> {
            Ok(())
        }
        async fn browse(&self, dir: &str) -> SourceResult<Vec<SourceEntry>> {
            match dir {
                "" => Ok(vec![
                    SourceEntry::Dir("od/a".to_owned()),
                    SourceEntry::Song(make_song("od/root")),
                ]),
                "a" => Ok(vec![SourceEntry::Song(make_song("od/a/one"))]),
                _ => Err(SourceError::NotFound(dir.to_owned())),
            }
        }
        async fn list_all(&self) -> SourceResult<Vec<Song>> {
            Ok(Vec::new())
        }
        async fn search(&self, _query: &str) -> SourceResult<Vec<Song>> {
            Ok(Vec::new())
        }
        async fn resolve_stream_uri(&self, _song_id: &str) -> SourceResult<String> {
            Ok("http://x".to_owned())
        }
        async fn lookup(&self, uri: &str) -> SourceResult<Option<Song>> {
            match uri.rsplit('/').next() {
                Some("root" | "one") => Ok(Some(make_song("elsewhere"))),
                _ => Ok(None),
            }
        }
    }

    fn on_demand_registry() -> SourceRegistry {
        SourceRegistry {
            sources: vec![Box::new(OnDemandMock) as Box<dyn MusicSource>],
        }
    }

    #[tokio::test]
    async fn lookup_on_demand_forces_requested_path() {
        let reg = on_demand_registry();
        let song = reg
            .lookup_on_demand("od/a/one")
            .await
            .expect("owned on-demand")
            .expect("lookup ok")
            .expect("song found");
        assert_eq!(song.path.as_str(), "od/a/one");
        // Unknown id: source answers None; unowned / Full-synced: registry None.
        assert!(matches!(reg.lookup_on_demand("od/a").await, Some(Ok(None))));
        assert!(reg.lookup_on_demand("zzz/x").await.is_none());
        assert!(
            make_full_registry_with_home()
                .lookup_on_demand("home/x")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn expand_on_demand_walks_subdirectories() {
        let reg = on_demand_registry();
        let songs = reg
            .expand_on_demand("od")
            .await
            .expect("owned")
            .expect("browse ok");
        let paths: Vec<&str> = songs.iter().map(|s| s.path.as_str()).collect();
        // Like MPD's Directory::Walk: a directory's songs, then its children.
        assert_eq!(paths, ["od/root", "od/a/one"]);
        assert!(matches!(
            reg.expand_on_demand("od/missing").await,
            Some(Err(SourceError::NotFound(_)))
        ));
    }

    /// How a [`Finder`] answers.
    enum Answer {
        Now,
        After(std::time::Duration),
        /// Notifies `started`, never answers, and sets `dropped` when dropped.
        Never {
            started: Arc<tokio::sync::Notify>,
            dropped: Arc<std::sync::atomic::AtomicBool>,
        },
    }

    /// On-demand source whose `find_songs` answers with `songs`.
    struct Finder {
        songs: Vec<Song>,
        answer: Answer,
    }

    /// Sets its flag when dropped.
    struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl MusicSource for Finder {
        fn scheme(&self) -> &str {
            "od"
        }
        fn name(&self) -> &str {
            "od"
        }
        fn sync_policy(&self) -> SyncPolicy {
            SyncPolicy::OnDemand
        }
        async fn ping(&self) -> SourceResult<()> {
            Ok(())
        }
        async fn browse(&self, _dir: &str) -> SourceResult<Vec<SourceEntry>> {
            Ok(Vec::new())
        }
        async fn list_all(&self) -> SourceResult<Vec<Song>> {
            Ok(Vec::new())
        }
        async fn search(&self, _query: &str) -> SourceResult<Vec<Song>> {
            Ok(Vec::new())
        }
        async fn resolve_stream_uri(&self, _song_id: &str) -> SourceResult<String> {
            Err(SourceError::NotFound("od".to_owned()))
        }
        async fn find_songs(&self, _filter: &FilterExpression) -> SourceResult<Vec<Song>> {
            match &self.answer {
                Answer::Now => {}
                Answer::After(delay) => tokio::time::sleep(*delay).await,
                Answer::Never { started, dropped } => {
                    let _guard = SetOnDrop(dropped.clone());
                    started.notify_one();
                    std::future::pending::<()>().await;
                }
            }
            Ok(self.songs.clone())
        }
    }

    /// A song at `path` whose artist is `artist`.
    fn artist_song(path: &str, artist: &str) -> Song {
        let mut song = make_song(path);
        song.tags.push(("artist".into(), artist.to_owned()));
        song
    }

    #[tokio::test]
    async fn find_on_demand_keeps_only_matching_songs() {
        let reg = Arc::new(SourceRegistry {
            sources: vec![Box::new(Finder {
                songs: vec![
                    artist_song("od/hit", "Ada Example"),
                    artist_song("od/miss", "Someone Else"),
                ],
                answer: Answer::Now,
            })],
        });
        let filter = FilterExpression::parse(r#"(artist == "Ada Example")"#, false)
            .unwrap()
            .compile()
            .unwrap();
        let paths: Vec<String> = reg
            .find_on_demand(&filter)
            .await
            .into_iter()
            .map(|s| s.path.to_string())
            .collect();
        assert_eq!(paths, ["od/hit"]);
    }

    /// A filter that matches every song with an artist.
    fn any_artist() -> rmpd_core::filter_match::CompiledFilter {
        FilterExpression::parse(r#"(artist != "")"#, false)
            .unwrap()
            .compile()
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn slow_source_is_skipped_after_ten_seconds() {
        let reg = Arc::new(SourceRegistry {
            sources: vec![
                Box::new(Finder {
                    songs: vec![artist_song("od/slow", "Ada Example")],
                    answer: Answer::After(std::time::Duration::from_secs(3600)),
                }),
                Box::new(Finder {
                    songs: vec![artist_song("od/hit", "Ada Example")],
                    answer: Answer::Now,
                }),
            ],
        });
        let start = tokio::time::Instant::now();
        let paths: Vec<String> = reg
            .find_on_demand(&any_artist())
            .await
            .into_iter()
            .map(|s| s.path.to_string())
            .collect();
        assert_eq!(paths, ["od/hit"]);
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(10));
    }

    #[tokio::test]
    async fn dropped_query_stops_its_source_tasks() {
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reg = Arc::new(SourceRegistry {
            sources: vec![Box::new(Finder {
                songs: Vec::new(),
                answer: Answer::Never {
                    started: started.clone(),
                    dropped: dropped.clone(),
                },
            })],
        });
        let filter = any_artist();
        tokio::select! {
            _ = reg.find_on_demand(&filter) => panic!("the query answered"),
            () = started.notified() => {}
        }
        for _ in 0..10 {
            if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
