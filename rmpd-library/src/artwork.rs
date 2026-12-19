// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use camino::Utf8PathBuf;
use rmpd_core::error::{Result, RmpdError};
use sha2::{Digest, Sha256};
use std::path::Path;
use symphonia::core::meta::StandardVisualKey;

use crate::database::{Database, RemoteArtEntry};
use crate::metadata::{Artwork, MetadataExtractor};

const MAX_ARTWORK_SIZE: usize = 5 * 1024 * 1024; // 5MB

/// `artwork.picture_type` of an empty marker row recording that the file's
/// embedded picture exceeds [`MAX_ARTWORK_SIZE`], so later requests do not
/// re-probe the file. It lives in the same table as the picture, so a file
/// change drops it together with any cached picture.
const OVERSIZED_MARKER: &str = "oversized";

fn too_large(size: usize) -> RmpdError {
    RmpdError::Library(format!(
        "Artwork too large: {size} bytes (max {MAX_ARTWORK_SIZE})"
    ))
}

/// Standalone cover-art filenames searched in a song's directory, in MPD's
/// priority order (`FileCommands.cxx::find_stream_art`). Used by `albumart`
/// only — never by `readpicture`, which reads embedded tag pictures instead.
const COVER_FILE_NAMES: [&str; 4] = ["cover.png", "cover.jpg", "cover.jxl", "cover.webp"];

/// Result of a chunked art lookup, mirroring the three outcomes MPD
/// distinguishes: found (with a chunk at the requested offset), no art
/// exists at all, or the requested offset is past the end of the art data.
#[derive(Debug)]
pub enum ArtLookup<T> {
    Found(T),
    NotFound,
    OffsetTooLarge,
}

/// A chunk of a standalone cover-art file (`cover.png`/`.jpg`/`.jxl`/`.webp`).
#[derive(Debug)]
pub struct ExternalArtwork {
    pub filename: &'static str,
    pub total_size: usize,
    pub data: Vec<u8>,
}

/// Locate a standalone cover-art file in `dir` and return the chunk at
/// `offset`. This is MPD's `albumart` lookup: it only considers separate
/// image files, never embedded tag pictures (see `AlbumArtExtractor::get_artwork`
/// for that). `chunk_size` is the client's `binarylimit` (min 64, MPD default
/// 8192); the returned chunk is `min(chunk_size, remaining)` bytes.
///
/// A candidate is only read when it is a regular file whose fully resolved
/// path stays inside `music_root`: a `cover.*` symlink pointing outside the
/// music directory (e.g. at `/etc/shadow`) is skipped, so a library entry can
/// never turn `albumart` into an arbitrary file read.
#[must_use]
pub fn find_external_cover(
    music_root: &Path,
    dir: &Path,
    offset: usize,
    chunk_size: usize,
) -> ArtLookup<ExternalArtwork> {
    let Ok(root) = music_root.canonicalize() else {
        return ArtLookup::NotFound;
    };
    for filename in COVER_FILE_NAMES {
        let Ok(file_path) = dir.join(filename).canonicalize() else {
            continue;
        };
        if !file_path.starts_with(&root) {
            continue;
        }
        match std::fs::metadata(&file_path) {
            Ok(meta) if meta.is_file() && meta.len() as usize <= MAX_ARTWORK_SIZE => {}
            _ => continue,
        }
        let Ok(data) = std::fs::read(&file_path) else {
            continue;
        };
        let total_size = data.len();
        if offset > total_size {
            return ArtLookup::OffsetTooLarge;
        }
        let end = offset.saturating_add(chunk_size).min(total_size);
        return ArtLookup::Found(ExternalArtwork {
            filename,
            total_size,
            data: data[offset..end].to_vec(),
        });
    }
    ArtLookup::NotFound
}

pub(crate) fn infer_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"GIF8") {
        "image/gif"
    } else if data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug)]
pub struct AlbumArtExtractor {
    db: Database,
}

impl AlbumArtExtractor {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Extract album art from a file and cache it
    /// `cache_key`: relative path for cache lookup (e.g., "01.m4a")
    /// `file_path`: absolute path for file reading (e.g., "/home/user/Music/01.m4a")
    pub fn extract_and_cache(
        &self,
        cache_key: &str,
        file_path: &str,
    ) -> Result<Option<(Vec<u8>, String)>> {
        // Check cache first using relative path as key
        if let Some((data, mime)) = self.db.get_artwork(cache_key, "front")? {
            return Ok(Some((data, mime)));
        }

        if self.db.has_artwork(cache_key, OVERSIZED_MARKER)? {
            return Err(RmpdError::Library(format!(
                "Artwork too large (max {MAX_ARTWORK_SIZE})"
            )));
        }

        // Not in cache, extract from file using absolute path
        let path = Utf8PathBuf::from(file_path);
        let artworks = MetadataExtractor::extract_artwork_from_file(&path)?;

        // Try to find a front cover, falling back to any embedded picture.
        let picture: Option<&Artwork> = artworks
            .iter()
            .find(|a| a.picture_type == "front" || a.picture_type == "other")
            .or_else(|| artworks.first());

        if let Some(art) = picture {
            let data = art.data.as_slice();

            // Check size limit
            if data.len() > MAX_ARTWORK_SIZE {
                if let Err(e) = self
                    .db
                    .store_artwork(cache_key, OVERSIZED_MARKER, "", &[], "")
                {
                    tracing::warn!("could not cache oversized-artwork marker for {cache_key}: {e}");
                }
                return Err(too_large(data.len()));
            }

            let hash = sha256_hex(data);

            let mime_type = art.mime_type.clone();

            // Store in cache using relative path as key. A cache failure must not
            // hide artwork we already extracted.
            if let Err(e) = self
                .db
                .store_artwork(cache_key, "front", &mime_type, data, &hash)
            {
                tracing::warn!("could not cache artwork for {cache_key}: {e}");
            }

            Ok(Some((data.to_vec(), mime_type)))
        } else {
            Ok(None)
        }
    }

    /// Store externally-fetched artwork (e.g. from a remote music source such as
    /// Subsonic) in the cache under `cache_key`, so subsequent chunked
    /// [`get_artwork`](Self::get_artwork) calls serve it from cache without
    /// re-fetching. The MIME type is inferred from the image magic bytes.
    pub fn cache_external(&self, cache_key: &str, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_ARTWORK_SIZE {
            return Err(RmpdError::Library(format!(
                "Artwork too large: {} bytes (max {})",
                data.len(),
                MAX_ARTWORK_SIZE
            )));
        }
        let mime_type = infer_mime(data);
        let hash = sha256_hex(data);
        self.db
            .store_artwork(cache_key, "front", mime_type, data, &hash)
    }

    /// Whether artwork is already cached for `cache_key`.
    #[must_use]
    pub fn is_cached(&self, cache_key: &str) -> bool {
        self.db.has_artwork(cache_key, "front").unwrap_or(false)
    }

    /// Get album art from cache or extract if not cached
    /// `cache_key`: relative path for cache lookup (e.g., "01.m4a")
    /// `file_path`: absolute path for file reading (e.g., "/home/user/Music/01.m4a")
    /// `chunk_size`: the client's `binarylimit` (min 64, MPD default 8192).
    pub fn get_artwork(
        &self,
        cache_key: &str,
        file_path: &str,
        offset: usize,
        chunk_size: usize,
    ) -> Result<ArtLookup<ArtworkData>> {
        let (data, stored_mime) = match self.extract_and_cache(cache_key, file_path)? {
            Some(result) => result,
            None => return Ok(ArtLookup::NotFound),
        };

        let mime_type = stored_mime;

        if offset > data.len() {
            return Ok(ArtLookup::OffsetTooLarge);
        }
        let end = (offset + chunk_size).min(data.len());
        let chunk = data[offset..end].to_vec();

        Ok(ArtLookup::Found(ArtworkData {
            mime_type,
            total_size: data.len(),
            data: chunk,
        }))
    }
}

/// How long a definitive "no art found" answer from the providers is
/// remembered (7 days).
pub const NEGATIVE_TTL_SECS: i64 = 7 * 24 * 3600;

/// How long a transient provider failure (network down, rate limited, ...) is
/// remembered (10 minutes), so a dead network is not hammered per request.
pub const TRANSIENT_TTL_SECS: i64 = 10 * 60;

/// What the remote-artwork cache knows about an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteArtState {
    /// Cached image bytes and MIME type.
    Hit(Vec<u8>, String),
    /// A still-valid negative entry: do not ask the providers again yet.
    KnownMiss,
    /// Nothing cached, or the negative entry has expired: ask the providers.
    Unknown,
}

/// Interpret a cache row at time `now` (unix seconds). Positive entries never
/// expire; negative entries are valid for `ttl_secs` after `fetched_at`. A
/// clock that moved backwards (`now < fetched_at`) expires the entry.
#[must_use]
pub fn classify_remote_entry(entry: Option<RemoteArtEntry>, now: i64) -> RemoteArtState {
    match entry {
        None => RemoteArtState::Unknown,
        Some(RemoteArtEntry {
            image: Some((data, mime)),
            ..
        }) => RemoteArtState::Hit(data, mime),
        Some(RemoteArtEntry {
            image: None,
            fetched_at,
            ttl_secs,
        }) => {
            if now >= fetched_at && now - fetched_at < ttl_secs {
                RemoteArtState::KnownMiss
            } else {
                RemoteArtState::Unknown
            }
        }
    }
}

/// Current unix time in seconds.
#[must_use]
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Slice a whole image into the chunk at `offset` (MPD's `binarylimit`
/// chunking), as [`AlbumArtExtractor::get_artwork`] does for embedded art.
#[must_use]
pub fn slice_artwork(
    data: &[u8],
    mime_type: &str,
    offset: usize,
    chunk_size: usize,
) -> ArtLookup<ArtworkData> {
    if offset > data.len() {
        return ArtLookup::OffsetTooLarge;
    }
    let end = offset.saturating_add(chunk_size).min(data.len());
    ArtLookup::Found(ArtworkData {
        mime_type: mime_type.to_owned(),
        total_size: data.len(),
        data: data[offset..end].to_vec(),
    })
}

impl AlbumArtExtractor {
    /// Consult the remote-artwork cache for `cache_key` (an album key from
    /// `rmpd_plugin::artwork_cache_key`).
    pub fn remote_cached(&self, cache_key: &str, now: i64) -> Result<RemoteArtState> {
        Ok(classify_remote_entry(
            self.db.get_remote_artwork(cache_key)?,
            now,
        ))
    }

    /// Cache provider-fetched art. An empty `mime_type` is inferred from the
    /// image magic bytes. Oversized or empty data is rejected.
    pub fn store_remote_hit(&self, cache_key: &str, data: &[u8], mime_type: &str) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_ARTWORK_SIZE {
            return Err(RmpdError::Library(format!(
                "Artwork too large: {} bytes (max {})",
                data.len(),
                MAX_ARTWORK_SIZE
            )));
        }
        let mime = if mime_type.trim().is_empty() {
            infer_mime(data)
        } else {
            mime_type.trim()
        };
        self.db
            .store_remote_artwork(cache_key, mime, data, &sha256_hex(data), unix_now())
    }

    /// Cache a negative result: a definitive miss lasts [`NEGATIVE_TTL_SECS`],
    /// a transient failure ([`TRANSIENT_TTL_SECS`]).
    pub fn store_remote_miss(&self, cache_key: &str, transient: bool) -> Result<()> {
        let ttl = if transient {
            TRANSIENT_TTL_SECS
        } else {
            NEGATIVE_TTL_SECS
        };
        self.db
            .store_remote_artwork_miss(cache_key, unix_now(), ttl)
    }
}

#[derive(Debug)]
pub struct ArtworkData {
    pub mime_type: String,
    pub total_size: usize,
    pub data: Vec<u8>,
}

pub(crate) fn picture_type_to_string(usage: Option<StandardVisualKey>) -> String {
    match usage {
        Some(StandardVisualKey::FrontCover) => "front",
        Some(StandardVisualKey::BackCover) => "back",
        Some(StandardVisualKey::FileIcon) => "icon",
        Some(StandardVisualKey::OtherIcon) => "other_icon",
        Some(StandardVisualKey::Leaflet) => "leaflet",
        Some(StandardVisualKey::Media) => "media",
        Some(
            StandardVisualKey::LeadArtistPerformerSoloist | StandardVisualKey::ArtistPerformer,
        ) => "artist",
        Some(StandardVisualKey::Conductor) => "conductor",
        Some(StandardVisualKey::BandOrchestra) => "band",
        Some(StandardVisualKey::Composer) => "composer",
        Some(StandardVisualKey::Lyricist) => "lyricist",
        Some(StandardVisualKey::RecordingLocation) => "recording_location",
        Some(StandardVisualKey::RecordingSession) => "during_recording",
        Some(StandardVisualKey::Performance) => "during_performance",
        Some(StandardVisualKey::ScreenCapture) => "screen_capture",
        Some(StandardVisualKey::Illustration) => "illustration",
        Some(StandardVisualKey::BandArtistLogo) => "band_logo",
        Some(StandardVisualKey::PublisherStudioLogo) => "publisher_logo",
        _ => "other",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn miss(fetched_at: i64, ttl_secs: i64) -> Option<RemoteArtEntry> {
        Some(RemoteArtEntry {
            image: None,
            fetched_at,
            ttl_secs,
        })
    }

    #[test]
    fn classify_empty_cache_is_unknown() {
        assert_eq!(classify_remote_entry(None, 100), RemoteArtState::Unknown);
    }

    #[test]
    fn classify_positive_entry_never_expires() {
        let entry = Some(RemoteArtEntry {
            image: Some((vec![1, 2, 3], "image/png".to_owned())),
            fetched_at: 0,
            ttl_secs: 0,
        });
        assert_eq!(
            classify_remote_entry(entry, i64::MAX / 2),
            RemoteArtState::Hit(vec![1, 2, 3], "image/png".to_owned())
        );
    }

    #[test]
    fn classify_negative_entry_expires() {
        assert_eq!(
            classify_remote_entry(miss(1000, NEGATIVE_TTL_SECS), 1000 + 5),
            RemoteArtState::KnownMiss
        );
        assert_eq!(
            classify_remote_entry(miss(1000, NEGATIVE_TTL_SECS), 1000 + NEGATIVE_TTL_SECS - 1),
            RemoteArtState::KnownMiss
        );
        assert_eq!(
            classify_remote_entry(miss(1000, NEGATIVE_TTL_SECS), 1000 + NEGATIVE_TTL_SECS),
            RemoteArtState::Unknown
        );
        // Transient failures expire much sooner than definitive misses.
        assert_eq!(
            classify_remote_entry(miss(1000, TRANSIENT_TTL_SECS), 1000 + TRANSIENT_TTL_SECS),
            RemoteArtState::Unknown
        );
        const { assert!(TRANSIENT_TTL_SECS < NEGATIVE_TTL_SECS) };
    }

    #[test]
    fn classify_negative_entry_with_backwards_clock_is_unknown() {
        assert_eq!(
            classify_remote_entry(miss(5000, NEGATIVE_TTL_SECS), 100),
            RemoteArtState::Unknown
        );
    }

    #[test]
    fn slice_artwork_chunks() {
        let data = [0u8; 10];
        match slice_artwork(&data, "image/png", 0, 4) {
            ArtLookup::Found(a) => {
                assert_eq!(a.total_size, 10);
                assert_eq!(a.data.len(), 4);
                assert_eq!(a.mime_type, "image/png");
            }
            other => panic!("unexpected {other:?}"),
        }
        match slice_artwork(&data, "image/png", 8, 4) {
            ArtLookup::Found(a) => assert_eq!(a.data.len(), 2),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            slice_artwork(&data, "image/png", 10, 4),
            ArtLookup::Found(_)
        ));
        assert!(matches!(
            slice_artwork(&data, "image/png", 11, 4),
            ArtLookup::OffsetTooLarge
        ));
    }

    #[test]
    fn remote_cache_roundtrip_through_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let db = Database::open(path.to_str().unwrap()).unwrap();
        let ex = AlbumArtExtractor::new(db);
        // Slightly ahead of the wall clock so rows written during the test
        // never appear to come from the future.
        let now = unix_now() + 2;

        assert_eq!(
            ex.remote_cached("mbid:x", now).unwrap(),
            RemoteArtState::Unknown
        );

        // Negative entry (no matching `songs` row needed).
        ex.store_remote_miss("mbid:x", false).unwrap();
        assert_eq!(
            ex.remote_cached("mbid:x", now).unwrap(),
            RemoteArtState::KnownMiss
        );
        assert_eq!(
            ex.remote_cached("mbid:x", now + NEGATIVE_TTL_SECS + 1)
                .unwrap(),
            RemoteArtState::Unknown
        );

        // A later positive result replaces the negative entry.
        let png = b"\x89PNG\r\n\x1a\n0000";
        ex.store_remote_hit("mbid:x", png, "").unwrap();
        assert_eq!(
            ex.remote_cached("mbid:x", now + NEGATIVE_TTL_SECS * 10)
                .unwrap(),
            RemoteArtState::Hit(png.to_vec(), "image/png".to_owned())
        );
    }

    /// `cover.*` symlinks leading out of the music root are never read.
    #[test]
    fn external_cover_ignores_symlinks_leaving_the_music_root() {
        let temp = tempfile::TempDir::new().unwrap();
        let music = temp.path().join("music");
        std::fs::create_dir_all(music.join("album")).unwrap();
        let secret = temp.path().join("secret.txt");
        std::fs::write(&secret, b"top secret").unwrap();
        std::os::unix::fs::symlink(&secret, music.join("album/cover.png")).unwrap();

        assert!(matches!(
            find_external_cover(&music, &music.join("album"), 0, 1024),
            ArtLookup::NotFound
        ));

        // A regular cover, and a link that stays inside the root, still work.
        std::fs::write(music.join("album/cover.jpg"), b"jpegdata").unwrap();
        match find_external_cover(&music, &music.join("album"), 0, 1024) {
            ArtLookup::Found(art) => assert_eq!(art.data, b"jpegdata"),
            other => panic!("expected the in-root cover, got {other:?}"),
        }
    }
}
