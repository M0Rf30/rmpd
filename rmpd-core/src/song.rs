// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::time::Duration;

/// Well-known MPD tag names. Using static references avoids per-song String allocation.
pub fn intern_tag_key(key: &str) -> Cow<'static, str> {
    match key.to_lowercase().as_str() {
        "artist" => Cow::Borrowed("artist"),
        "album" => Cow::Borrowed("album"),
        "title" => Cow::Borrowed("title"),
        "track" => Cow::Borrowed("track"),
        "name" => Cow::Borrowed("name"),
        "genre" => Cow::Borrowed("genre"),
        "date" => Cow::Borrowed("date"),
        "composer" => Cow::Borrowed("composer"),
        "performer" => Cow::Borrowed("performer"),
        "comment" => Cow::Borrowed("comment"),
        "disc" => Cow::Borrowed("disc"),
        "releasetype" => Cow::Borrowed("releasetype"),
        "label" => Cow::Borrowed("label"),
        "albumartist" => Cow::Borrowed("albumartist"),
        "musicbrainz_artistid" => Cow::Borrowed("musicbrainz_artistid"),
        "musicbrainz_albumid" => Cow::Borrowed("musicbrainz_albumid"),
        "musicbrainz_albumartistid" => Cow::Borrowed("musicbrainz_albumartistid"),
        "musicbrainz_trackid" => Cow::Borrowed("musicbrainz_trackid"),
        "musicbrainz_releasetrackid" => Cow::Borrowed("musicbrainz_releasetrackid"),
        "musicbrainz_workid" => Cow::Borrowed("musicbrainz_workid"),
        "originaldate" => Cow::Borrowed("originaldate"),
        "albumsort" => Cow::Borrowed("albumsort"),
        "artistsort" => Cow::Borrowed("artistsort"),
        "albumartistsort" => Cow::Borrowed("albumartistsort"),
        "titlesort" => Cow::Borrowed("titlesort"),
        "work" => Cow::Borrowed("work"),
        "grouping" => Cow::Borrowed("grouping"),
        "conductor" => Cow::Borrowed("conductor"),
        "ensemble" => Cow::Borrowed("ensemble"),
        "movement" => Cow::Borrowed("movement"),
        "movementnumber" => Cow::Borrowed("movementnumber"),
        "location" => Cow::Borrowed("location"),
        "mood" => Cow::Borrowed("mood"),
        "composersort" => Cow::Borrowed("composersort"),
        "musicbrainz_releasegroupid" => Cow::Borrowed("musicbrainz_releasegroupid"),
        _ => Cow::Owned(key.to_lowercase()),
    }
}

/// Map lowercase tag name to canonical MPD display name.
pub fn canonical_tag_name(tag: &str) -> &'static str {
    match tag {
        "artist" => "Artist",
        "artistsort" => "ArtistSort",
        "album" => "Album",
        "albumsort" => "AlbumSort",
        "albumartist" => "AlbumArtist",
        "albumartistsort" => "AlbumArtistSort",
        "title" => "Title",
        "titlesort" => "TitleSort",
        "track" => "Track",
        "name" => "Name",
        "genre" => "Genre",
        "mood" => "Mood",
        "date" => "Date",
        "originaldate" => "OriginalDate",
        "composer" => "Composer",
        "composersort" => "ComposerSort",
        "performer" => "Performer",
        "conductor" => "Conductor",
        "work" => "Work",
        "movement" => "Movement",
        "movementnumber" => "MovementNumber",
        "showmovement" => "ShowMovement",
        "ensemble" => "Ensemble",
        "location" => "Location",
        "grouping" => "Grouping",
        "comment" => "Comment",
        "disc" => "Disc",
        "discsubtitle" => "DiscSubtitle",
        "releasetype" => "ReleaseType",
        "label" => "Label",
        "musicbrainz_artistid" => "MUSICBRAINZ_ARTISTID",
        "musicbrainz_albumid" => "MUSICBRAINZ_ALBUMID",
        "musicbrainz_albumartistid" => "MUSICBRAINZ_ALBUMARTISTID",
        "musicbrainz_trackid" => "MUSICBRAINZ_TRACKID",
        "musicbrainz_releasetrackid" => "MUSICBRAINZ_RELEASETRACKID",
        "musicbrainz_releasegroupid" => "MUSICBRAINZ_RELEASEGROUPID",
        "musicbrainz_workid" => "MUSICBRAINZ_WORKID",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Song {
    pub id: u64,
    pub path: Utf8PathBuf,

    // Audio properties (NOT tags — these stay as struct fields)
    pub duration: Option<Duration>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub bits_per_sample: Option<u16>,
    pub bitrate: Option<u32>,

    // ReplayGain
    pub replay_gain_track_gain: Option<f32>,
    pub replay_gain_track_peak: Option<f32>,
    pub replay_gain_album_gain: Option<f32>,
    pub replay_gain_album_peak: Option<f32>,

    // Timestamps
    pub added_at: i64,
    pub last_modified: i64,

    /// Playback range `(start, end)` in seconds, persisted for embedded-cue
    /// virtual tracks (see `rmpd-library::embedded_cue`): the row is a
    /// range-restricted slice of another song's underlying file rather than
    /// an independent audio stream. `None` for every ordinary song.
    /// `#[serde(default)]` keeps old queue/state-file JSON (saved before
    /// this field existed) deserializable.
    #[serde(default)]
    pub range: Option<(f64, f64)>,

    /// All tags as (lowercase_tag_name, value) pairs.
    /// The same tag name may appear multiple times for multi-valued tags.
    /// Tags are stored in file insertion order; output preserves this order to match MPD.
    /// Tag keys are interned using Cow<'static, str> to reduce memory usage.
    pub tags: Vec<(Cow<'static, str>, String)>,
}

impl Song {
    /// The file this song really refers to when it is a CUE virtual track
    /// (MPD's `RealUri`). Embedded-cue tracks are stored as
    /// `<container>/trackNNNN` with a [`Song::range`]; the container is the real
    /// URI. Returns `None` for ordinary songs (real URI equals the path).
    pub fn real_uri(&self) -> Option<&str> {
        self.range?;
        let path = self.path.as_str();
        let (parent, name) = path.rsplit_once('/')?;
        let digits = name.strip_prefix("track")?;
        if parent.is_empty() || digits.len() < 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // A track of an external sheet, mirrored from an MPD server: the sheet
        // is not the audio file, so claim nothing.
        if parent.to_ascii_lowercase().ends_with(".cue") {
            return None;
        }
        Some(parent)
    }

    /// Get the first value for a tag, or None if the tag is not present.
    pub fn tag(&self, name: &str) -> Option<&str> {
        let name_lower = name.to_lowercase();
        self.tags
            .iter()
            .find(|(k, _)| k.as_ref() == name_lower.as_str())
            .map(|(_, v)| v.as_str())
    }

    /// Get all values for a tag.
    pub fn tag_values(&self, name: &str) -> impl Iterator<Item = &str> {
        let name_lower = name.to_lowercase();
        self.tags
            .iter()
            .filter(move |(k, _)| k.as_ref() == name_lower.as_str())
            .map(|(_, v)| v.as_str())
    }

    /// Get the first value for a tag with MPD-style fallback chains.
    /// E.g. albumartist falls back to artist, artistsort falls back to artist, etc.
    pub fn tag_with_fallback(&self, name: &str) -> Option<&str> {
        let name_lower = name.to_lowercase();
        match name_lower.as_str() {
            "albumartist" => self.tag("albumartist").or_else(|| self.tag("artist")),
            "artistsort" => self.tag("artistsort").or_else(|| self.tag("artist")),
            "albumartistsort" => self
                .tag("albumartistsort")
                .or_else(|| self.tag("albumartist"))
                .or_else(|| self.tag("artistsort"))
                .or_else(|| self.tag("artist")),
            "albumsort" => self.tag("albumsort").or_else(|| self.tag("album")),
            "titlesort" => self.tag("titlesort").or_else(|| self.tag("title")),
            "composersort" => self.tag("composersort").or_else(|| self.tag("composer")),
            _ => self.tag(&name_lower),
        }
    }

    /// Get all values for a tag with MPD-style fallback.
    /// If the primary tag has values, return those.
    /// Otherwise, return fallback tag values.
    pub fn tag_values_with_fallback(&self, name: &str) -> Vec<&str> {
        let name_lower = name.to_lowercase();
        let primary: Vec<&str> = self.tag_values(&name_lower).collect();
        if !primary.is_empty() {
            return primary;
        }
        match name_lower.as_str() {
            "albumartist" => self.tag_values("artist").collect(),
            "artistsort" => self.tag_values("artist").collect(),
            "albumartistsort" => {
                let v: Vec<&str> = self.tag_values("albumartist").collect();
                if !v.is_empty() {
                    return v;
                }
                let v: Vec<&str> = self.tag_values("artistsort").collect();
                if !v.is_empty() {
                    return v;
                }
                self.tag_values("artist").collect()
            }
            "albumsort" => self.tag_values("album").collect(),
            "titlesort" => self.tag_values("title").collect(),
            "composersort" => self.tag_values("composer").collect(),
            _ => Vec::new(),
        }
    }

    /// Check if a song's tag matches an exact value (checks all values for multi-valued tags).
    pub fn tag_eq(&self, tag: &str, value: &str) -> bool {
        self.tag_values(tag).any(|v| v == value)
    }

    /// Check if a song's tag contains a value (case-insensitive, checks all values for multi-valued tags).
    pub fn tag_contains(&self, tag: &str, value_lower: &str) -> bool {
        self.tag_values(tag)
            .any(|v| v.to_lowercase().contains(value_lower))
    }

    pub fn display_title(&self) -> &str {
        self.tag("title")
            .unwrap_or_else(|| self.path.file_name().unwrap_or("Unknown"))
    }

    pub fn display_artist(&self) -> &str {
        self.tag("artist")
            .or_else(|| self.tag("albumartist"))
            .unwrap_or("Unknown Artist")
    }

    pub fn display_album(&self) -> &str {
        self.tag("album").unwrap_or("Unknown Album")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
}

#[cfg(feature = "player-errors")]
impl From<playcore::AudioFormat> for AudioFormat {
    fn from(format: playcore::AudioFormat) -> Self {
        Self::new(format.sample_rate, format.channels, format.bits_per_sample)
    }
}

impl AudioFormat {
    pub fn new(sample_rate: u32, channels: u8, bits_per_sample: u8) -> Self {
        Self {
            sample_rate,
            channels,
            bits_per_sample,
        }
    }
}
