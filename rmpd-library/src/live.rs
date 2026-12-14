// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Live view of `music_directory`, for `[database] mode = "filesystem"`.
//!
//! Directories are read from disk on every request and tags are read from a
//! file only when a song is asked for: no scan, no watcher, no database rows.
//! An entry is visible under the same rules the scanner applies: hidden names
//! are skipped, as are `.mpdignore` matches (inherited from every ancestor),
//! symlinks the `follow_*_symlinks` policy rejects, and files of unsupported
//! formats.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use camino::Utf8PathBuf;
use rayon::prelude::*;
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::{Song, intern_tag_key};
use rmpd_core::time::system_time_to_unix_secs;
use tracing::warn;

use crate::metadata::MetadataExtractor;
use crate::scanner::{follow_symlink, is_mpdignore_excluded, load_mpdignore};

/// A visible file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveEntry {
    /// Path relative to `music_directory`.
    pub uri: String,
    /// Modification time in Unix seconds (0 when unknown).
    pub mtime: i64,
}

/// The visible children of one directory, each list sorted by name.
#[derive(Debug, Default)]
pub struct LiveListing {
    pub files: Vec<LiveEntry>,
    pub directories: Vec<LiveEntry>,
}

/// One step of [`LiveLibrary::walk`].
#[derive(Debug)]
pub enum LiveWalkEntry<'a> {
    File(&'a LiveEntry),
    Directory(&'a LiveEntry),
}

/// `music_directory` served straight from the filesystem.
#[derive(Debug, Clone)]
pub struct LiveLibrary {
    root: PathBuf,
    follow_inside_symlinks: bool,
    follow_outside_symlinks: bool,
}

/// A visible path below the root.
struct Resolved {
    path: PathBuf,
    /// Metadata of the target (symlinks followed).
    meta: fs::Metadata,
    /// `.mpdignore` patterns in effect for the children of `path` when it is
    /// a directory: its own plus every ancestor's.
    patterns: Vec<String>,
}

struct Child {
    entry: LiveEntry,
    path: PathBuf,
    meta: fs::Metadata,
}

fn no_such_directory() -> RmpdError {
    // The exact message `Database::list_directory` uses, so callers map both
    // to the same ACK.
    RmpdError::Library("No such directory".into())
}

fn join_uri(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn mtime_of(meta: &fs::Metadata) -> i64 {
    meta.modified().map_or(0, system_time_to_unix_secs)
}

fn is_audio_file(path: &Path, meta: &fs::Metadata) -> bool {
    meta.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(MetadataExtractor::is_supported_extension)
}

impl LiveLibrary {
    pub fn new(
        root: impl Into<PathBuf>,
        follow_inside_symlinks: bool,
        follow_outside_symlinks: bool,
    ) -> Self {
        Self {
            root: root.into(),
            follow_inside_symlinks,
            follow_outside_symlinks,
        }
    }

    fn follows(&self, path: &Path) -> bool {
        follow_symlink(
            Some(&self.root),
            path,
            self.follow_inside_symlinks,
            self.follow_outside_symlinks,
        )
    }

    /// Whether a directory entry called `name` is hidden from listings.
    fn name_visible(name: &str, patterns: &[String]) -> bool {
        !name.starts_with('.') && !name.contains('\n') && !is_mpdignore_excluded(patterns, name)
    }

    /// Resolve `uri` (`""` is the root), checking every component against the
    /// listing rules, so a path is reachable exactly when browsing shows it.
    fn resolve(&self, uri: &str) -> Option<Resolved> {
        if !uri.is_empty() && !rmpd_core::path::uri_safe_local(uri) {
            return None;
        }
        let mut path = self.root.clone();
        let mut meta = fs::metadata(&path).ok()?;
        let mut patterns = load_mpdignore(&path);
        if uri.is_empty() {
            return meta.is_dir().then_some(Resolved {
                path,
                meta,
                patterns,
            });
        }
        let mut segments = uri.split('/').peekable();
        while let Some(name) = segments.next() {
            if !meta.is_dir() || !Self::name_visible(name, &patterns) {
                return None;
            }
            path.push(name);
            let link = fs::symlink_metadata(&path).ok()?;
            if link.file_type().is_symlink() && !self.follows(&path) {
                return None;
            }
            meta = fs::metadata(&path).ok()?;
            if meta.is_dir() {
                patterns.extend(load_mpdignore(&path));
            } else if segments.peek().is_some() {
                return None;
            }
        }
        Some(Resolved {
            path,
            meta,
            patterns,
        })
    }

    /// The visible files and subdirectories of `dir` (whose URI is `uri`),
    /// each sorted by name.
    fn children(&self, dir: &Resolved, uri: &str) -> Result<(Vec<Child>, Vec<Child>)> {
        let entries = fs::read_dir(&dir.path)
            .map_err(|e| RmpdError::Library(format!("Failed to read directory: {e}")))?;
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !Self::name_visible(&name, &dir.patterns) {
                continue;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let meta = if file_type.is_symlink() {
                if !self.follows(&path) {
                    continue;
                }
                fs::metadata(&path)
            } else {
                entry.metadata()
            };
            let Ok(meta) = meta else {
                continue;
            };
            let entry = LiveEntry {
                uri: join_uri(uri, &name),
                mtime: mtime_of(&meta),
            };
            if meta.is_dir() {
                dirs.push(Child { entry, path, meta });
            } else if is_audio_file(&path, &meta) {
                files.push(Child { entry, path, meta });
            }
        }
        files.sort_unstable_by(|a, b| a.entry.uri.cmp(&b.entry.uri));
        dirs.sort_unstable_by(|a, b| a.entry.uri.cmp(&b.entry.uri));
        Ok((files, dirs))
    }

    fn resolve_dir(&self, uri: &str) -> Result<Resolved> {
        self.resolve(uri)
            .filter(|r| r.meta.is_dir())
            .ok_or_else(no_such_directory)
    }

    /// The visible children of directory `uri` (`""` is the root).
    pub fn list_directory(&self, uri: &str) -> Result<LiveListing> {
        let dir = self.resolve_dir(uri)?;
        let (files, dirs) = self.children(&dir, uri)?;
        Ok(LiveListing {
            files: files.into_iter().map(|c| c.entry).collect(),
            directories: dirs.into_iter().map(|c| c.entry).collect(),
        })
    }

    /// Walk directory `uri` recursively in MPD's tree order: in each
    /// directory its files first, then each subdirectory followed by its
    /// contents, both sorted by name. A subdirectory that cannot be read is
    /// logged and skipped; a symlink back to an ancestor directory (a loop)
    /// is not entered.
    pub fn walk(
        &self,
        uri: &str,
        f: &mut dyn FnMut(LiveWalkEntry<'_>) -> Result<()>,
    ) -> Result<()> {
        let dir = self.resolve_dir(uri)?;
        let mut visited = HashSet::from([(dir.meta.dev(), dir.meta.ino())]);
        let (files, dirs) = self.children(&dir, uri)?;
        self.walk_children(files, dirs, &dir.patterns, &mut visited, f)
    }

    fn walk_children(
        &self,
        files: Vec<Child>,
        dirs: Vec<Child>,
        patterns: &[String],
        visited: &mut HashSet<(u64, u64)>,
        f: &mut dyn FnMut(LiveWalkEntry<'_>) -> Result<()>,
    ) -> Result<()> {
        for file in &files {
            f(LiveWalkEntry::File(&file.entry))?;
        }
        for child in dirs {
            let key = (child.meta.dev(), child.meta.ino());
            if !visited.insert(key) {
                continue;
            }
            f(LiveWalkEntry::Directory(&child.entry))?;
            let mut child_patterns = patterns.to_vec();
            child_patterns.extend(load_mpdignore(&child.path));
            let resolved = Resolved {
                path: child.path,
                meta: child.meta,
                patterns: child_patterns,
            };
            match self.children(&resolved, &child.entry.uri) {
                Ok((files, dirs)) => {
                    self.walk_children(files, dirs, &resolved.patterns, visited, f)?;
                }
                Err(e) => warn!("skipping {}: {}", resolved.path.display(), e),
            }
            // `visited` is the ancestor chain only: a directory reachable by
            // two paths is listed under each, a loop back to an ancestor once.
            visited.remove(&key);
        }
        Ok(())
    }

    /// Every visible audio file under directory `uri`, in [`walk`](Self::walk) order.
    pub fn files_under(&self, uri: &str) -> Result<Vec<String>> {
        let mut files = Vec::new();
        self.walk(uri, &mut |entry| {
            if let LiveWalkEntry::File(file) = entry {
                files.push(file.uri.clone());
            }
            Ok(())
        })?;
        Ok(files)
    }

    /// The visible audio file `uri`, with its modification time.
    pub fn file(&self, uri: &str) -> Option<LiveEntry> {
        let resolved = self.resolve(uri).filter(|_| !uri.is_empty())?;
        is_audio_file(&resolved.path, &resolved.meta).then(|| LiveEntry {
            uri: uri.to_owned(),
            mtime: mtime_of(&resolved.meta),
        })
    }

    /// Whether `uri` is a visible directory (`""`, the root, included).
    pub fn is_directory(&self, uri: &str) -> bool {
        self.resolve(uri).is_some_and(|r| r.meta.is_dir())
    }

    /// The song at `uri`, with its tags read from the file now. `Ok(None)`
    /// when `uri` is not a visible audio file; an error when reading it
    /// failed. A file without a title tag gets its file name as title.
    pub fn song(&self, uri: &str) -> Result<Option<Song>> {
        let Some(resolved) = self.resolve(uri).filter(|_| !uri.is_empty()) else {
            return Ok(None);
        };
        if !is_audio_file(&resolved.path, &resolved.meta) {
            return Ok(None);
        }
        let path = Utf8PathBuf::try_from(resolved.path)
            .map_err(|_| RmpdError::Library("Path is not valid UTF-8".into()))?;
        let mut song = MetadataExtractor::extract_from_file(&path)?;
        song.path = Utf8PathBuf::from(uri);
        if song.tag("title").is_none() {
            let name = uri.rsplit('/').next().unwrap_or(uri);
            song.tags.push((intern_tag_key("title"), name.to_owned()));
        }
        Ok(Some(song))
    }

    /// [`song`](Self::song) for each of `uris` (read in parallel), in input
    /// order. A file that is missing or cannot be read yields `None`.
    pub fn songs<S: AsRef<str> + Sync>(&self, uris: &[S]) -> Vec<Option<Song>> {
        uris.par_iter()
            .map(|uri| uri.as_ref())
            .map(|uri| match self.song(uri) {
                Ok(song) => song,
                Err(e) => {
                    warn!("failed to read {uri}: {e}");
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fixture_flac() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/samples/basic.flac")
    }

    /// A tag-less 16-bit stereo PCM WAV holding a few silent frames.
    fn untagged_wav() -> Vec<u8> {
        let data_len: u32 = 4 * 441;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // channels
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes()); // byte rate
        wav.extend_from_slice(&4u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(wav.len() + data_len as usize, 0);
        wav
    }

    /// `root/`: `b.flac`, `a.flac`, `notes.pdf`, `.hidden.flac`, `.mpdignore`
    /// (ignores `skip*`), `skipped.flac`, `.cache/x.flac`, `Album/` (with
    /// `02.flac`, `01.flac`, `skip.flac`, `Disc/03.flac`), `Empty/`.
    fn tree() -> (TempDir, LiveLibrary) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let flac = fixture_flac();
        for file in [
            "b.flac",
            "a.flac",
            ".hidden.flac",
            "skipped.flac",
            ".cache/x.flac",
            "Album/02.flac",
            "Album/01.flac",
            "Album/skip.flac",
            "Album/Disc/03.flac",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(&flac, path).unwrap();
        }
        fs::write(root.join("notes.pdf"), b"%PDF").unwrap();
        fs::write(root.join(".mpdignore"), "skip*\n").unwrap();
        fs::create_dir(root.join("Empty")).unwrap();
        let live = LiveLibrary::new(root, true, true);
        (tmp, live)
    }

    fn uris(entries: &[LiveEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.uri.as_str()).collect()
    }

    #[test]
    fn listing_skips_hidden_ignored_and_non_audio_entries() {
        let (_tmp, live) = tree();
        let root = live.list_directory("").unwrap();
        assert_eq!(uris(&root.files), ["a.flac", "b.flac"]);
        assert_eq!(uris(&root.directories), ["Album", "Empty"]);
        assert!(root.files.iter().all(|e| e.mtime > 0));

        // The root's `.mpdignore` also applies below it.
        let album = live.list_directory("Album").unwrap();
        assert_eq!(uris(&album.files), ["Album/01.flac", "Album/02.flac"]);
        assert_eq!(uris(&album.directories), ["Album/Disc"]);
    }

    #[test]
    fn listing_a_missing_or_hidden_directory_is_no_such_directory() {
        let (_tmp, live) = tree();
        for uri in ["Nope", ".cache", "a.flac", "Album/../Album", "/etc"] {
            let err = live.list_directory(uri).unwrap_err();
            assert_eq!(err.to_string(), "Library error: No such directory", "{uri}");
        }
    }

    #[test]
    fn only_visible_audio_files_resolve_as_songs() {
        let (_tmp, live) = tree();
        assert!(live.file("Album/Disc/03.flac").is_some());
        for uri in [
            "",
            "Album",
            "notes.pdf",
            ".hidden.flac",
            ".cache/x.flac",
            "skipped.flac",
            "Album/skip.flac",
            "missing.flac",
            "Album/../a.flac",
        ] {
            assert!(live.file(uri).is_none(), "{uri}");
            assert!(live.song(uri).unwrap().is_none(), "{uri}");
        }
    }

    #[test]
    fn files_under_lists_files_before_subdirectories_sorted_by_name() {
        let (_tmp, live) = tree();
        assert_eq!(
            live.files_under("").unwrap(),
            [
                "a.flac",
                "b.flac",
                "Album/01.flac",
                "Album/02.flac",
                "Album/Disc/03.flac"
            ]
        );
        assert!(live.files_under("Empty").unwrap().is_empty());
        assert!(live.files_under("a.flac").is_err());
    }

    #[test]
    fn walk_survives_a_symlink_loop() {
        let (tmp, live) = tree();
        std::os::unix::fs::symlink(tmp.path().join("Album"), tmp.path().join("Album/Disc/loop"))
            .unwrap();
        let mut dirs = Vec::new();
        live.walk("", &mut |entry| {
            if let LiveWalkEntry::Directory(d) = entry {
                dirs.push(d.uri.clone());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(dirs, ["Album", "Album/Disc", "Empty"]);
    }

    #[test]
    fn symlinks_follow_the_configured_policy() {
        let (tmp, _) = tree();
        let outside = TempDir::new().unwrap();
        fs::copy(fixture_flac(), outside.path().join("out.flac")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("Linked")).unwrap();

        let follows = LiveLibrary::new(tmp.path(), true, true);
        assert!(follows.file("Linked/out.flac").is_some());
        let refuses = LiveLibrary::new(tmp.path(), true, false);
        assert!(refuses.file("Linked/out.flac").is_none());
        assert!(!uris(&refuses.list_directory("").unwrap().directories).contains(&"Linked"));
    }

    #[test]
    fn song_reads_tags_and_keeps_the_relative_path() {
        let (_tmp, live) = tree();
        let song = live.song("Album/01.flac").unwrap().unwrap();
        assert_eq!(song.path.as_str(), "Album/01.flac");
        assert_eq!(song.tag("title"), Some("Test Song"));
        assert_eq!(song.tag("artist"), Some("Test Artist"));
        assert!(song.duration.is_some());
    }

    #[test]
    fn song_without_title_is_titled_by_its_file_name() {
        let (tmp, live) = tree();
        fs::write(tmp.path().join("Album/untitled take.wav"), untagged_wav()).unwrap();
        let song = live.song("Album/untitled take.wav").unwrap().unwrap();
        assert_eq!(song.tag("title"), Some("untitled take.wav"));
    }

    #[test]
    fn songs_keeps_input_order_and_skips_unreadable_files() {
        let (tmp, live) = tree();
        fs::write(tmp.path().join("broken.flac"), b"not audio").unwrap();
        let songs = live.songs(&["b.flac", "broken.flac", "missing.flac", "a.flac"]);
        let paths: Vec<Option<&str>> = songs
            .iter()
            .map(|s| s.as_ref().map(|s| s.path.as_str()))
            .collect();
        assert_eq!(paths, [Some("b.flac"), None, None, Some("a.flac")]);
    }
}
