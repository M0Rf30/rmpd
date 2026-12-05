// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

/// Regression tests for `Scanner::collect_audio_files`'s directory-tree walk.
use camino::Utf8PathBuf;
use rmpd_core::event::{Event, EventBus};
use rmpd_core::song::Song;
use rmpd_library::database::Database;
use rmpd_library::scanner::Scanner;
use rmpd_library::watcher::FilesystemWatcher;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Mutex;

/// Build a minimal remote/virtual song for `Database::add_source_song`, whose
/// mount-style path convention is `<mount>/<segments>.../<leaf>` (see that
/// method's doc comment).
fn remote_song(virtual_path: &str) -> Song {
    Song {
        id: 0,
        path: virtual_path.into(),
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

/// Build a minimal local song with a relative path (no `source`), for
/// seeding rows directly via `Database::add_song` without a real file on disk.
fn local_song(path: &str) -> Song {
    remote_song(path)
}

/// A symlink that points back at an ancestor directory (or otherwise forms a
/// cycle) must not send the scanner into deep/unbounded recursion when
/// `follow_symlinks` is enabled.
///
/// Without the (dev, ino) cycle guard, the walk keeps re-entering the same
/// directory through the symlink, growing the traversed path on every
/// recursive call (`music/sub/loop/sub/loop/...`) until the kernel's own
/// symlink-resolution limit (`ELOOP`) finally rejects the path and the scan
/// records that as an error. With the guard, the second time the walk would
/// re-enter the already-visited directory it is skipped immediately instead,
/// so the scan finishes with no errors at all. Asserting `errors == 0` (not
/// just `is_ok()`, since `collect_audio_files` already swallows per-directory
/// errors) is what actually distinguishes "cycle detected up front" from
/// "recursed dozens of levels deep before the OS bailed us out" and would
/// fail if the cycle guard regressed.
#[test]
fn scan_with_symlink_cycle_terminates() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");

    // music/sub is a real subdirectory...
    let sub_dir = music_dir.join("sub");
    std::fs::create_dir(&sub_dir).expect("create sub dir");

    // ...that contains a symlink pointing back at its own ancestor (the music
    // root), forming a cycle: music/sub/loop -> music -> sub -> loop -> ...
    let loop_link = sub_dir.join("loop");
    std::os::unix::fs::symlink(&music_dir, &loop_link).expect("create symlink cycle");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");

    // follow_symlinks: true is required to reproduce the cycle at all.
    let scanner = Scanner::new(EventBus::new(), true);

    let result = scanner.scan_directory(&database, &music_dir);

    let stats = result.expect("scan should complete despite the symlink cycle");
    assert_eq!(
        stats.errors, 0,
        "cycle guard should skip the already-visited directory on first re-entry \
         instead of recursing until the OS's own symlink-loop limit errors out"
    );
}

/// `handle_fs_event` (the watcher's create/modify handler) must store songs
/// under the same music-dir-relative path the scanner uses. It used to insert
/// the absolute path returned by `MetadataExtractor::extract_from_file`
/// directly, so `get_song_by_path(relative)` — used by lsinfo/add/
/// playlistinfo/stickers — could never find a watcher-added file.
#[tokio::test]
async fn watcher_stores_relative_path_for_new_file() {
    let temp_dir = TempDir::new().expect("create temp dir");
    std::fs::create_dir(temp_dir.path().join("music")).expect("create music dir");
    // Resolve symlinks (macOS puts temp dirs behind /var -> /private/var), so the
    // watcher's music-dir prefix matches the paths the OS reports for events.
    let music_dir = std::fs::canonicalize(temp_dir.path().join("music")).expect("canonicalize");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let db = Arc::new(Mutex::new(database));

    let mut watcher = FilesystemWatcher::new(music_dir.clone(), db.clone(), EventBus::new())
        .expect("create watcher");
    watcher.start().await.expect("start watcher");

    // Let the watcher's spawned event-handler task hook up before the
    // debounced filesystem event arrives.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, music_dir.join("song.flac")).expect("copy fixture into music dir");

    // Debounce is 300ms, but filesystem-event latency varies by backend
    // (inotify vs FSEvents), so poll instead of sleeping a fixed amount.
    let mut song = None;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        song = db
            .lock()
            .await
            .get_song_by_path("song.flac")
            .expect("query by relative path");
        if song.is_some() {
            break;
        }
    }

    let song = song.expect(
        "watcher should store the new file under its music-dir-relative \
         path, not the absolute path returned by extract_from_file",
    );
    assert_eq!(song.path.as_str(), "song.flac");
}

/// A song row whose file has been deleted from disk between two `update`s
/// must be pruned from the database (issue #12): songs that vanish from disk
/// were never removed, so `findadd` + `play` would "succeed" and then fail to
/// open the file. `scan_directory` must delete the row and report it via
/// `ScanStats::removed`, leaving files that are still present untouched.
#[test]
fn update_prunes_songs_whose_files_are_gone() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, music_dir.join("a.flac")).expect("copy fixture as a.flac");
    std::fs::copy(&fixture, music_dir.join("b.flac")).expect("copy fixture as b.flac");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    let stats = scanner
        .scan_directory(&database, &music_dir)
        .expect("first scan");
    assert_eq!(
        stats.added, 2,
        "both files should be added on the first scan"
    );
    assert!(
        database.get_song_by_path("a.flac").unwrap().is_some(),
        "a.flac should be in the database after the first scan"
    );
    assert!(
        database.get_song_by_path("b.flac").unwrap().is_some(),
        "b.flac should be in the database after the first scan"
    );

    std::fs::remove_file(music_dir.join("b.flac")).expect("remove b.flac");

    let stats = scanner
        .scan_directory(&database, &music_dir)
        .expect("second scan");

    assert_eq!(stats.removed, 1, "b.flac's row should be pruned");
    assert_eq!(stats.added, 0, "no new files were added on the second scan");
    assert!(
        database.get_song_by_path("b.flac").unwrap().is_none(),
        "b.flac's row should be gone after the prune"
    );
    assert!(
        database.get_song_by_path("a.flac").unwrap().is_some(),
        "a.flac should be untouched since its file is still present"
    );
}

/// Remote catalog rows (`Database::add_source_song`) must never be evicted by
/// the local-filesystem prune, since `list_local_song_paths_under`/
/// `delete_songs_by_paths` are guarded with `source IS NULL`.
#[test]
fn update_keeps_remote_source_rows() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");

    let song = remote_song("mymount/Artist/Album/song.flac");
    database
        .add_source_song(&song, "subsonic")
        .expect("add remote song");

    let scanner = Scanner::new(EventBus::new(), false);
    let stats = scanner
        .scan_directory(&database, &music_dir)
        .expect("scan of an empty music dir");

    assert_eq!(
        stats.removed, 0,
        "remote rows must not be counted as pruned"
    );
    assert!(
        database
            .get_song_by_path("mymount/Artist/Album/song.flac")
            .unwrap()
            .is_some(),
        "the remote source row should survive a local scan with no matching file on disk"
    );
}

/// Pruning a missing song must emit `Event::SongDeleted` so `idle` clients
/// pick up the removal the same way they do for the watcher's own deletes.
#[test]
fn update_emits_song_deleted_for_pruned_rows() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, music_dir.join("b.flac")).expect("copy fixture as b.flac");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let event_bus = EventBus::new();
    let scanner = Scanner::new(event_bus.clone(), false);

    scanner
        .scan_directory(&database, &music_dir)
        .expect("first scan");

    // Subscribe only before the second scan: a new subscriber does not see
    // events emitted before it subscribed.
    let mut rx = event_bus.subscribe();

    std::fs::remove_file(music_dir.join("b.flac")).expect("remove b.flac");
    scanner
        .scan_directory(&database, &music_dir)
        .expect("second scan");

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let deleted = events
        .iter()
        .position(|e| matches!(e, Event::SongDeleted { path } if path == "b.flac"))
        .expect("pruning b.flac's row should emit Event::SongDeleted");
    let finished = events
        .iter()
        .position(|e| matches!(e, Event::DatabaseUpdateFinished))
        .expect("the scan should emit Event::DatabaseUpdateFinished");
    assert!(
        deleted < finished,
        "SongDeleted must be emitted before DatabaseUpdateFinished, so a client \
         refreshing on the update event already sees the pruned database"
    );
}

/// `notify` reports a file moved out of the watched tree as a modify/rename,
/// not a remove — `handle_fs_event`'s `Create | Modify` branch used to try
/// (and fail) to extract metadata from the now-vanished path and just log a
/// warning, leaving a ghost row behind. It must instead treat a vanished path
/// as a removal, the same way the `Remove` branch does.
#[tokio::test]
async fn watcher_prunes_row_for_file_moved_away() {
    let temp_dir = TempDir::new().expect("create temp dir");
    std::fs::create_dir(temp_dir.path().join("music")).expect("create music dir");
    std::fs::create_dir(temp_dir.path().join("elsewhere")).expect("create elsewhere dir");
    // Resolve symlinks (macOS puts temp dirs behind /var -> /private/var), so the
    // watcher's music-dir prefix matches the paths the OS reports for events.
    let music_dir = std::fs::canonicalize(temp_dir.path().join("music")).expect("canonicalize");
    let elsewhere_dir =
        std::fs::canonicalize(temp_dir.path().join("elsewhere")).expect("canonicalize");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let db = Arc::new(Mutex::new(database));

    let mut watcher = FilesystemWatcher::new(music_dir.clone(), db.clone(), EventBus::new())
        .expect("create watcher");
    watcher.start().await.expect("start watcher");

    // Let the watcher's spawned event-handler task hook up before the
    // debounced filesystem event arrives.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, music_dir.join("song.flac")).expect("copy fixture into music dir");

    // Debounce is 300ms, but filesystem-event latency varies by backend
    // (inotify vs FSEvents), so poll instead of sleeping a fixed amount.
    let mut song = None;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        song = db
            .lock()
            .await
            .get_song_by_path("song.flac")
            .expect("query by relative path");
        if song.is_some() {
            break;
        }
    }
    assert!(
        song.is_some(),
        "song.flac should be in the database before it is moved away"
    );

    // Move the file outside the watched music directory, into another
    // subdirectory of the same TempDir. `notify` reports this as a
    // modify/rename on the music-dir side, not a remove.
    std::fs::rename(music_dir.join("song.flac"), elsewhere_dir.join("song.flac"))
        .expect("move file out of the music dir");

    let mut still_present = true;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        still_present = db
            .lock()
            .await
            .get_song_by_path("song.flac")
            .expect("query by relative path")
            .is_some();
        if !still_present {
            break;
        }
    }

    assert!(
        !still_present,
        "the watcher should have pruned song.flac's row once its file moved \
         out of the music directory, but it is still in the database"
    );
}

/// Moving (or deleting) a whole directory reports the filesystem event on the
/// directory's own path, not one event per file inside it — none of the
/// contained files' own events ever fire, so the old `is_audio_file` gate
/// silently dropped the directory path and left every row under it behind
/// (issue #12 follow-up). The watcher must prune the whole subtree.
#[tokio::test]
async fn watcher_prunes_rows_for_directory_moved_away() {
    let temp_dir = TempDir::new().expect("create temp dir");
    std::fs::create_dir(temp_dir.path().join("music")).expect("create music dir");
    std::fs::create_dir(temp_dir.path().join("elsewhere")).expect("create elsewhere dir");
    // Resolve symlinks (macOS puts temp dirs behind /var -> /private/var), so the
    // watcher's music-dir prefix matches the paths the OS reports for events.
    let music_dir = std::fs::canonicalize(temp_dir.path().join("music")).expect("canonicalize");
    let elsewhere_dir =
        std::fs::canonicalize(temp_dir.path().join("elsewhere")).expect("canonicalize");
    std::fs::create_dir(music_dir.join("dir")).expect("create music/dir");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let db = Arc::new(Mutex::new(database));

    let mut watcher = FilesystemWatcher::new(music_dir.clone(), db.clone(), EventBus::new())
        .expect("create watcher");
    watcher.start().await.expect("start watcher");

    // Let the watcher's spawned event-handler task hook up before the
    // debounced filesystem event arrives.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, music_dir.join("dir").join("song.flac"))
        .expect("copy fixture into music/dir");

    // Debounce is 300ms, but filesystem-event latency varies by backend
    // (inotify vs FSEvents), so poll instead of sleeping a fixed amount.
    let mut song = None;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        song = db
            .lock()
            .await
            .get_song_by_path("dir/song.flac")
            .expect("query by relative path");
        if song.is_some() {
            break;
        }
    }
    assert!(
        song.is_some(),
        "dir/song.flac should be in the database before its directory is moved away"
    );

    // Move the whole directory outside the watched music directory, into
    // another subdirectory of the same TempDir. `notify` reports this event
    // on the directory's own path, not on the file inside it.
    std::fs::rename(music_dir.join("dir"), elsewhere_dir.join("dir"))
        .expect("move the directory out of the music dir");

    let mut still_present = true;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        still_present = db
            .lock()
            .await
            .get_song_by_path("dir/song.flac")
            .expect("query by relative path")
            .is_some();
        if !still_present {
            break;
        }
    }

    assert!(
        !still_present,
        "the watcher should have pruned dir/song.flac's row once its \
         directory moved out of the music directory, but it is still \
         in the database"
    );
}

/// A scan rooted at a subdirectory must only prune local song rows under that
/// subdirectory. `prune_missing` used to list every local row regardless of
/// `root_path`, so a scoped `update <uri>` scanning just `inside/` would have
/// deleted `outside/y.flac`'s row too, even though that file's presence was
/// never checked.
#[test]
fn scoped_scan_does_not_prune_rows_outside_its_subtree() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");
    std::fs::create_dir(music_dir.join("inside")).expect("create inside dir");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    database
        .add_song(&local_song("inside/x.flac"))
        .expect("seed inside/x.flac");
    database
        .add_song(&local_song("outside/y.flac"))
        .expect("seed outside/y.flac");

    let scanner = Scanner::new(EventBus::new(), false)
        .with_music_dir(Utf8PathBuf::try_from(music_dir.clone()).expect("music dir is utf8"));
    let stats = scanner
        .scan_directory(&database, &music_dir.join("inside"))
        .expect("scoped scan of inside/");

    assert_eq!(
        stats.removed, 1,
        "only inside/x.flac, the row under the scanned subtree, should be pruned"
    );
    assert!(
        database
            .get_song_by_path("inside/x.flac")
            .unwrap()
            .is_none(),
        "inside/x.flac should be pruned: it is under the scanned subtree and its file is gone"
    );
    assert!(
        database
            .get_song_by_path("outside/y.flac")
            .unwrap()
            .is_some(),
        "outside/y.flac must survive a scan scoped to inside/, even though its file is also gone"
    );
}

/// Once a directory and every file under it are removed from disk, a
/// subsequent scan must also drop its now-empty `directories` row — `lsinfo`
/// used to keep listing a directory whose contents (and the directory
/// itself) no longer exist.
#[test]
fn scan_prunes_directory_row_once_its_files_and_dir_are_gone() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");
    let gone_dir = music_dir.join("gone");
    std::fs::create_dir(&gone_dir).expect("create gone dir");

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    std::fs::copy(&fixture, gone_dir.join("x.flac")).expect("copy fixture as gone/x.flac");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    scanner
        .scan_directory(&database, &music_dir)
        .expect("first scan");
    assert!(
        database
            .list_directory("")
            .unwrap()
            .directories
            .iter()
            .any(|(path, _)| path == "gone"),
        "gone/ should have a directory row after the first scan"
    );

    std::fs::remove_dir_all(&gone_dir).expect("remove gone dir and its file");

    scanner
        .scan_directory(&database, &music_dir)
        .expect("second scan");

    assert!(
        !database
            .list_directory("")
            .unwrap()
            .directories
            .iter()
            .any(|(path, _)| path == "gone"),
        "gone/'s directory row should be pruned once both its file and the directory itself \
         are gone from disk"
    );
}

/// An empty directory that is still present on disk must keep its
/// `directories` row: emptiness alone is not grounds for pruning it.
#[test]
fn scan_keeps_directory_row_for_directory_still_on_disk() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");
    std::fs::create_dir(music_dir.join("empty")).expect("create empty dir");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    scanner
        .scan_directory(&database, &music_dir)
        .expect("scan with an empty subdirectory");

    assert!(
        database
            .list_directory("")
            .unwrap()
            .directories
            .iter()
            .any(|(path, _)| path == "empty"),
        "empty/'s directory row must survive since the directory itself is still on disk"
    );
}

/// LIB-04: a file replaced with different content but the *same* mtime (e.g.
/// `cp -p`, a backup restore, a tagger that preserves mtime) must still be
/// rescanned — mtime-only change detection would silently skip it forever.
#[test]
fn scan_rescans_file_with_same_mtime_but_different_size() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir(&music_dir).expect("create music dir");

    let basic = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/basic.flac");
    let extended = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/samples/extended.flac");
    assert_ne!(
        std::fs::metadata(&basic).unwrap().len(),
        std::fs::metadata(&extended).unwrap().len(),
        "fixtures must differ in size for this test to be meaningful"
    );

    let song_path = music_dir.join("song.flac");
    std::fs::copy(&basic, &song_path).expect("copy basic fixture");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    let stats = scanner
        .scan_directory(&database, &music_dir)
        .expect("first scan");
    assert_eq!(stats.added, 1, "first scan should add song.flac");
    let original_size = database.get_song_size_by_path("song.flac").unwrap();
    assert!(original_size.is_some(), "scan should record the file size");

    // Swap in different content, then force the mtime back to its original
    // value so change detection can't rely on an advanced mtime.
    let original_mtime = std::fs::metadata(&song_path).unwrap().modified().unwrap();
    std::fs::copy(&extended, &song_path).expect("overwrite with extended fixture");
    std::fs::File::open(&song_path)
        .unwrap()
        .set_modified(original_mtime)
        .expect("restore original mtime");
    assert_eq!(
        std::fs::metadata(&song_path).unwrap().modified().unwrap(),
        original_mtime,
        "mtime must be unchanged for this test to be meaningful"
    );

    let stats = scanner
        .scan_directory(&database, &music_dir)
        .expect("second scan");
    assert_eq!(
        stats.updated, 1,
        "same-mtime content swap must still be detected via file size and rescanned"
    );
    let new_size = database.get_song_size_by_path("song.flac").unwrap();
    assert_ne!(
        original_size, new_size,
        "stored file size must reflect the new content"
    );
}

fn fixture_flac() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/samples/basic.flac")
}

/// `scan_subtree` adds new files under the subtree only, leaving files that
/// changed elsewhere unscanned.
#[test]
fn scan_subtree_scans_only_the_given_subtree() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir_all(music_dir.join("a_b")).expect("create a_b");
    std::fs::create_dir_all(music_dir.join("other")).expect("create other");
    std::fs::copy(fixture_flac(), music_dir.join("a_b/x.flac")).expect("copy x");
    std::fs::copy(fixture_flac(), music_dir.join("other/y.flac")).expect("copy y");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    let stats = scanner
        .scan_subtree(&database, &music_dir, &music_dir.join("a_b"))
        .expect("scan subtree");
    assert_eq!(stats.added, 1);
    assert!(database.get_song_by_path("a_b/x.flac").unwrap().is_some());
    assert!(
        database.get_song_by_path("other/y.flac").unwrap().is_none(),
        "files outside the subtree must not be scanned"
    );
}

/// A single file is a valid subtree (`update path/to/song.flac`).
#[test]
fn scan_subtree_accepts_a_single_file() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir_all(&music_dir).expect("create music dir");
    std::fs::copy(fixture_flac(), music_dir.join("one.flac")).expect("copy one");
    std::fs::copy(fixture_flac(), music_dir.join("two.flac")).expect("copy two");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    let stats = scanner
        .scan_subtree(&database, &music_dir, &music_dir.join("one.flac"))
        .expect("scan single file");
    assert_eq!(stats.added, 1);
    assert!(database.get_song_by_path("one.flac").unwrap().is_some());
    assert!(database.get_song_by_path("two.flac").unwrap().is_none());
}

/// A subtree that no longer exists is pruned (including directory names with
/// `_`, which a LIKE without ESCAPE never matches), and rows elsewhere stay.
#[test]
fn scan_subtree_prunes_a_vanished_subtree_with_underscores() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir_all(&music_dir).expect("create music dir");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    database
        .add_song(&local_song("Artist_Name/Album/x.flac"))
        .expect("seed vanished row");
    database
        .add_song(&local_song("ArtistXName/Album/y.flac"))
        .expect("seed sibling row");
    let scanner = Scanner::new(EventBus::new(), false);

    let stats = scanner
        .scan_subtree(&database, &music_dir, &music_dir.join("Artist_Name"))
        .expect("scan vanished subtree");
    assert_eq!(stats.removed, 1);
    assert!(
        database
            .get_song_by_path("Artist_Name/Album/x.flac")
            .unwrap()
            .is_none()
    );
    assert!(
        database
            .get_song_by_path("ArtistXName/Album/y.flac")
            .unwrap()
            .is_some(),
        "a sibling matching the unescaped `_` wildcard must survive"
    );
}

#[test]
fn scan_subtree_rejects_paths_outside_the_music_directory() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let music_dir = temp_dir.path().join("music");
    std::fs::create_dir_all(&music_dir).expect("create music dir");
    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    let scanner = Scanner::new(EventBus::new(), false);

    assert!(
        scanner
            .scan_subtree(&database, &music_dir, temp_dir.path())
            .is_err()
    );
}

/// A directory renamed inside the music directory has no per-file events at its
/// destination: the watcher must scan the new location, not just drop the old.
#[tokio::test]
async fn watcher_rescans_directory_renamed_within_music_dir() {
    let temp_dir = TempDir::new().expect("create temp dir");
    std::fs::create_dir(temp_dir.path().join("music")).expect("create music dir");
    let music_dir = std::fs::canonicalize(temp_dir.path().join("music")).expect("canonicalize");
    std::fs::create_dir(music_dir.join("old")).expect("create music/old");
    std::fs::copy(fixture_flac(), music_dir.join("old/song.flac")).expect("copy fixture");

    let db_path = temp_dir.path().join("test.db");
    let database = Database::open(db_path.to_str().unwrap()).expect("open database");
    Scanner::new(EventBus::new(), false)
        .scan_directory(&database, &music_dir)
        .expect("initial scan");
    let db = Arc::new(Mutex::new(database));

    let mut watcher = FilesystemWatcher::new(music_dir.clone(), db.clone(), EventBus::new())
        .expect("create watcher");
    watcher.start().await.expect("start watcher");
    tokio::time::sleep(Duration::from_millis(100)).await;

    std::fs::rename(music_dir.join("old"), music_dir.join("new")).expect("rename directory");

    let mut moved = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let guard = db.lock().await;
        moved = guard.get_song_by_path("new/song.flac").unwrap().is_some()
            && guard.get_song_by_path("old/song.flac").unwrap().is_none();
        drop(guard);
        if moved {
            break;
        }
    }
    assert!(
        moved,
        "the song must be under the renamed directory and gone from the old one"
    );
}
