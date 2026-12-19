// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `SoulseekSource`: the Soulseek network through an [orfd](https://github.com/M0Rf30/orf)
//! daemon.
//!
//! Compiled only with `feature = "soulseek"`. [`SyncPolicy::OnDemand`]: the network has no
//! catalogue, so `lsinfo` under the mount browses the shares of the peers named in `users`:
//!
//! ```text
//! <name>/<user>/<folder>/.../<track>   a peer's shared folders, as the peer lays them out
//! ```
//!
//! `search` is a live search of the network. Playing a track resolves to a `slsk://user/path`
//! URI, which the `slsk` input of `rmpd-stream` streams through the daemon (`[stream.soulseek]`
//! in the configuration names it; the `url` and `api_key` of the source block are for browsing
//! and searching).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use orf_api::client::{Auth, Client};
use orf_api::v1::{SearchRequest, SearchStatus};
use orf_api::{SharedFile, SharedListing};
use rmpd_core::config::SourceConfig;
use rmpd_core::song::Song;
use rmpd_plugin::source::{MusicSource, SourceEntry, SourceError, SourceResult, SyncPolicy};
use tokio::sync::Mutex;

use crate::common::{dir_segments, folder_seg, make_song, normalize_base_url};

/// Setting keys accepted in a `[[source]] type = "soulseek"` block.
pub const SETTINGS: &[&str] = &["url", "api_key", "users", "search_secs"];

/// Suffixes of files worth listing: what the player decodes.
const AUDIO: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "m4a", "aac", "wav", "aif", "aiff", "wv", "ape", "dsf",
    "dff",
];

const DEFAULT_SEARCH_SECS: u32 = 6;
/// How many peers' answers end a search early.
const SEARCH_RESPONSES: u32 = 60;
/// How long a peer's listing is reused by the browses that follow.
const LISTING_TTL: Duration = Duration::from_secs(300);
/// Most peers whose share listing is cached at once.
const LISTING_CACHE_MAX: usize = 32;

/// A Soulseek source.
pub struct SoulseekSource {
    name: String,
    client: Client,
    users: Vec<String>,
    search_secs: u32,
    listings: Mutex<HashMap<String, (Instant, Arc<SharedListing>)>>,
}

/// Sync, no-I/O factory registered in `SOURCE_PLUGINS` under `feature = "soulseek"`.
pub fn soulseek_source_factory(cfg: &SourceConfig) -> Result<Box<dyn MusicSource>, SourceError> {
    let raw = cfg.setting_str("url").ok_or_else(|| {
        SourceError::Config("soulseek source requires a `url` setting (the orfd daemon)".to_owned())
    })?;
    let base = normalize_base_url(&raw, "soulseek")?;
    let auth = cfg.setting_str("api_key").map_or(Auth::None, Auth::ApiKey);
    let users = cfg
        .setting_str("users")
        .map(|s| {
            s.split(',')
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let search_secs = cfg
        .setting_str("search_secs")
        .and_then(|s| s.parse().ok())
        .filter(|s| (1..=60).contains(s))
        .unwrap_or(DEFAULT_SEARCH_SECS);
    Ok(Box::new(SoulseekSource {
        name: cfg.name.clone(),
        client: Client::new(&base, auth),
        users,
        search_secs,
        listings: Mutex::default(),
    }))
}

fn map_error(e: &orf_api::client::Error, what: &str) -> SourceError {
    match e {
        orf_api::client::Error::Status {
            status: 401 | 403, ..
        } => SourceError::Auth(format!("soulseek {what}: the daemon refused the API key")),
        _ => SourceError::Unreachable(format!("soulseek {what}: {e}")),
    }
}

fn is_audio(path: &str) -> bool {
    suffix_of(path).is_some_and(|s| AUDIO.contains(&s.to_ascii_lowercase().as_str()))
}

fn suffix_of(path: &str) -> Option<&str> {
    let name = path.rsplit(['\\', '/']).next()?;
    let (_, ext) = name.rsplit_once('.')?;
    (!ext.is_empty()).then_some(ext)
}

/// The `slsk://` URI of a peer's file.
fn slsk_uri(user: &str, file: &SharedFile) -> String {
    format!("slsk://{user}/{}?size={}", file.path, file.size)
}

/// The leaf of a track's virtual path: the `slsk://` URI, encoded so that it survives being a
/// path segment, and the file's suffix so that clients see the format.
fn leaf_of(user: &str, file: &SharedFile) -> String {
    let id = URL_SAFE_NO_PAD.encode(slsk_uri(user, file));
    match suffix_of(&file.path) {
        Some(ext) => format!("{id}.{}", ext.to_ascii_lowercase()),
        None => id,
    }
}

/// The `slsk://` URI a leaf (or a bare id) stands for.
fn uri_of_id(id: &str) -> SourceResult<String> {
    let id = id.rsplit_once('.').map_or(id, |(stem, ext)| {
        if AUDIO.contains(&ext.to_ascii_lowercase().as_str()) {
            stem
        } else {
            id
        }
    });
    URL_SAFE_NO_PAD
        .decode(id)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|u| u.starts_with("slsk://"))
        .ok_or_else(|| SourceError::NotFound(format!("soulseek track id: {id}")))
}

/// `"07 - Title.flac"` → `(7, "Title")`.
fn title_of(file_name: &str) -> (u32, String) {
    let stem = file_name.rsplit_once('.').map_or(file_name, |(s, _)| s);
    let digits = stem.chars().take_while(char::is_ascii_digit).count();
    let number = stem.get(..digits).and_then(|d| d.parse().ok()).unwrap_or(0);
    let rest = stem
        .get(digits..)
        .unwrap_or(stem)
        .trim_start_matches([' ', '-', '.', '_'])
        .trim();
    let title = if rest.is_empty() { stem } else { rest };
    (number, title.to_owned())
}

/// A peer's file as a song under `dir` (the encoded folder path below the mount, ending in
/// the user).
fn song_of(source: &str, user: &str, dir: &str, file: &SharedFile) -> Song {
    let name = file.path.rsplit(['\\', '/']).next().unwrap_or(&file.path);
    let (number, title) = title_of(name);
    let folder = file
        .path
        .rsplit_once(['\\', '/'])
        .map_or("", |(folder, _)| folder);
    let album = folder.rsplit(['\\', '/']).next().unwrap_or("").to_owned();
    let path = format!("{source}/{dir}/{}", leaf_of(user, file));
    make_song(
        path,
        vec![
            ("title", title),
            ("album", album),
            (
                "track",
                if number > 0 {
                    number.to_string()
                } else {
                    String::new()
                },
            ),
            ("artist", user.to_owned()),
        ],
        file.duration.map(|s| Duration::from_secs(u64::from(s))),
        file.bitrate,
    )
}

/// The children of the folder `segments` of `listing`: folders and the audio files in it.
fn children(
    source: &str,
    user: &str,
    segments: &[String],
    listing: &SharedListing,
) -> Vec<SourceEntry> {
    let dir = std::iter::once(folder_seg(user))
        .chain(segments.iter().map(|s| folder_seg(s)))
        .collect::<Vec<_>>()
        .join("/");
    let mut folders = BTreeSet::new();
    let mut files: Vec<(&str, &SharedFile)> = Vec::new();
    for file in listing.files.iter().filter(|f| is_audio(&f.path)) {
        let parts: Vec<&str> = file
            .path
            .split(['\\', '/'])
            .filter(|p| !p.is_empty())
            .collect();
        let Some((name, folder)) = parts.split_last() else {
            continue;
        };
        if folder.len() < segments.len()
            || !folder.iter().zip(segments).all(|(a, b)| *a == b.as_str())
        {
            continue;
        }
        if folder.len() == segments.len() {
            files.push((name, file));
        } else {
            folders.insert(folder[segments.len()]);
        }
    }
    files.sort_by(|a, b| a.0.cmp(b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    folders
        .into_iter()
        .map(|f| SourceEntry::Dir(format!("{source}/{dir}/{}", folder_seg(f))))
        .chain(
            files
                .into_iter()
                .map(|(_, f)| SourceEntry::Song(song_of(source, user, &dir, f))),
        )
        .collect()
}

impl SoulseekSource {
    /// A peer's share listing, from the cache or a fresh browse.
    ///
    /// The cache lock is never held across the (slow) peer browse, so other
    /// users' listings stay reachable meanwhile. Expired entries are dropped
    /// on insert and the cache is capped at [`LISTING_CACHE_MAX`] users.
    async fn listing(&self, user: &str) -> SourceResult<Arc<SharedListing>> {
        {
            let cache = self.listings.lock().await;
            if let Some((at, listing)) = cache.get(user)
                && at.elapsed() < LISTING_TTL
            {
                return Ok(Arc::clone(listing));
            }
        }
        let listing = Arc::new(
            self.client
                .browse(user)
                .await
                .map_err(|e| map_error(&e, "browse"))?,
        );
        let mut cache = self.listings.lock().await;
        insert_listing(&mut cache, user, Arc::clone(&listing));
        Ok(listing)
    }
}

/// Insert into the listing cache, evicting expired entries and, past
/// [`LISTING_CACHE_MAX`], the oldest ones.
fn insert_listing(
    cache: &mut HashMap<String, (Instant, Arc<SharedListing>)>,
    user: &str,
    listing: Arc<SharedListing>,
) {
    cache.retain(|_, (at, _)| at.elapsed() < LISTING_TTL);
    while cache.len() >= LISTING_CACHE_MAX {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        cache.remove(&oldest);
    }
    cache.insert(user.to_owned(), (Instant::now(), listing));
}

#[async_trait]
impl MusicSource for SoulseekSource {
    fn scheme(&self) -> &str {
        "soulseek"
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn ping(&self) -> SourceResult<()> {
        self.client
            .session()
            .await
            .map(|_| ())
            .map_err(|e| map_error(&e, "ping"))
    }

    async fn browse(&self, dir: &str) -> SourceResult<Vec<SourceEntry>> {
        let segments = dir_segments(dir);
        let Some((user, folder)) = segments.split_first() else {
            return Ok(self
                .users
                .iter()
                .map(|u| SourceEntry::Dir(format!("{}/{}", self.name, folder_seg(u))))
                .collect());
        };
        let listing = self.listing(user).await?;
        Ok(children(&self.name, user, folder, &listing))
    }

    /// Never called (on-demand source): the shares of the configured peers.
    async fn list_all(&self) -> SourceResult<Vec<Song>> {
        let mut songs = Vec::new();
        for user in &self.users {
            let listing = self.listing(user).await?;
            for file in listing.files.iter().filter(|f| is_audio(&f.path)) {
                songs.push(song_of(&self.name, user, &folder_seg(user), file));
            }
        }
        Ok(songs)
    }

    /// A live search of the network: the daemon asks the peers, and what they answer within a
    /// few seconds is the result.
    async fn search(&self, query: &str) -> SourceResult<Vec<Song>> {
        let started = self
            .client
            .start_search(&SearchRequest {
                query: query.to_owned(),
                timeout_secs: Some(self.search_secs),
                response_limit: Some(SEARCH_RESPONSES),
                file_limit: None,
                min_upload_speed: None,
                max_queue_length: None,
                min_file_count: None,
            })
            .await
            .map_err(|e| map_error(&e, "search"))?;
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.search_secs) + 4);
        loop {
            let info = self
                .client
                .search(&started.id)
                .await
                .map_err(|e| map_error(&e, "search"))?;
            if info.status != SearchStatus::Running || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let mut responses = self
            .client
            .search_responses(&started.id)
            .await
            .map_err(|e| map_error(&e, "search"))?;
        let _ = self.client.delete_search(&started.id).await;
        // Best peers first: free slot, then speed.
        responses.sort_by_key(|r| (!r.free_slot, std::cmp::Reverse(r.upload_speed)));
        Ok(responses
            .iter()
            .flat_map(|r| {
                r.files
                    .iter()
                    .filter(|f| is_audio(&f.path))
                    .map(|f| song_of(&self.name, &r.user, &folder_seg(&r.user), f))
            })
            .collect())
    }

    /// The `slsk://` URI that the `slsk` input streams through the daemon.
    async fn resolve_stream_uri(&self, song_id: &str) -> SourceResult<String> {
        uri_of_id(song_id)
    }

    async fn lookup(&self, uri: &str) -> SourceResult<Option<Song>> {
        let leaf = uri.rsplit('/').next().unwrap_or(uri);
        let slsk = uri_of_id(leaf)?;
        let rest = slsk.strip_prefix("slsk://").unwrap_or(&slsk);
        let Some((user, rest)) = rest.split_once('/') else {
            return Ok(None);
        };
        let (path, size) = rest
            .rsplit_once("?size=")
            .map_or((rest, 0), |(p, s)| (p, s.parse().unwrap_or(0)));
        let file = SharedFile {
            path: path.to_owned(),
            size,
            bitrate: None,
            duration: None,
            sample_rate: None,
            bit_depth: None,
        };
        Ok(Some(song_of(&self.name, user, &folder_seg(user), &file)))
    }

    fn sync_policy(&self) -> SyncPolicy {
        SyncPolicy::OnDemand
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> SharedFile {
        SharedFile {
            path: path.to_owned(),
            size: 7,
            bitrate: None,
            duration: Some(30),
            sample_rate: None,
            bit_depth: None,
        }
    }

    fn listing() -> SharedListing {
        SharedListing {
            files: vec![
                file("Music\\Artist - Album (1999)\\02 - Second.flac"),
                file("Music\\Artist - Album (1999)\\01 - First.flac"),
                file("Music\\Artist - Album (1999)\\cover.jpg"),
                file("Music\\Other\\Live.mp3"),
                file("Loose.ogg"),
            ],
            locked_files: Vec::new(),
        }
    }

    #[test]
    fn listing_cache_is_bounded_and_evicts_expired() {
        let mut cache = HashMap::new();
        let stale = Instant::now()
            .checked_sub(LISTING_TTL + Duration::from_secs(1))
            .expect("monotonic clock far enough from its origin");
        cache.insert("old".to_owned(), (stale, Arc::new(listing())));
        for i in 0..(LISTING_CACHE_MAX * 2) {
            insert_listing(&mut cache, &format!("u{i}"), Arc::new(listing()));
        }
        assert!(!cache.contains_key("old"));
        assert_eq!(cache.len(), LISTING_CACHE_MAX);
        assert!(cache.contains_key(&format!("u{}", LISTING_CACHE_MAX * 2 - 1)));
    }

    fn dirs_and_songs(entries: &[SourceEntry]) -> (Vec<&str>, Vec<&str>) {
        let mut dirs = Vec::new();
        let mut songs = Vec::new();
        for e in entries {
            match e {
                SourceEntry::Dir(d) => dirs.push(d.as_str()),
                SourceEntry::Song(s) => songs.push(s.path.as_str()),
            }
        }
        (dirs, songs)
    }

    #[test]
    fn the_share_is_browsed_folder_by_folder() {
        let l = listing();
        let root = children("sl", "alice", &[], &l);
        let (dirs, songs) = dirs_and_songs(&root);
        assert_eq!(dirs, ["sl/alice/Music"]);
        assert_eq!(songs.len(), 1);
        assert!(songs[0].starts_with("sl/alice/") && songs[0].ends_with(".ogg"));

        let music = children("sl", "alice", &["Music".to_owned()], &l);
        let (dirs, songs) = dirs_and_songs(&music);
        assert_eq!(
            dirs,
            [
                "sl/alice/Music/Artist - Album (1999)",
                "sl/alice/Music/Other"
            ]
        );
        assert!(songs.is_empty());

        let album = children(
            "sl",
            "alice",
            &["Music".to_owned(), "Artist - Album (1999)".to_owned()],
            &l,
        );
        let (dirs, songs) = dirs_and_songs(&album);
        assert!(dirs.is_empty());
        // Only audio, in name order: the cover is not listed.
        assert_eq!(songs.len(), 2);
        let SourceEntry::Song(first) = &album[0] else {
            panic!("a song")
        };
        assert_eq!(first.tag("title"), Some("First"));
        assert_eq!(first.tag("track"), Some("1"));
    }

    #[test]
    fn a_track_path_leads_back_to_its_slsk_uri() {
        let f = file("Music\\Dir with space\\01 - Ünï.flac");
        let leaf = leaf_of("al/ice", &f);
        assert!(
            leaf.ends_with(".flac") && !leaf.contains(['/', '\\']),
            "{leaf}"
        );
        // What `SourceRegistry::resolve_stream_uri` hands over: the leaf without its suffix.
        let stem = leaf.strip_suffix(".flac").unwrap();
        assert_eq!(
            uri_of_id(stem).unwrap(),
            "slsk://al/ice/Music\\Dir with space\\01 - Ünï.flac?size=7"
        );
        assert_eq!(uri_of_id(&leaf).unwrap(), uri_of_id(stem).unwrap());
        assert!(matches!(
            uri_of_id("nonsense"),
            Err(SourceError::NotFound(_))
        ));
    }

    #[test]
    fn the_factory_needs_a_daemon_url() {
        let mut settings = toml::Table::new();
        let cfg = |settings: &toml::Table| SourceConfig {
            name: "sl".to_owned(),
            source_type: "soulseek".to_owned(),
            enabled: true,
            settings: settings.clone(),
        };
        assert!(matches!(
            soulseek_source_factory(&cfg(&settings)),
            Err(SourceError::Config(_))
        ));
        settings.insert(
            "url".to_owned(),
            toml::Value::String("http://127.0.0.1:5030".to_owned()),
        );
        assert!(soulseek_source_factory(&cfg(&settings)).is_ok());
    }
}
