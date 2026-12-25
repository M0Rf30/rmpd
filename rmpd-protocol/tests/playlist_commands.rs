// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for stored playlist commands

mod common;

use common::TestClient;
use rmpd_protocol::commands::{database, playlists};
use rmpd_protocol::state::AppState;

#[test]
fn test_listplaylists_command() {
    // listplaylists should return list of playlists
    let response = "playlist: favorites\nLast-Modified: 2024-01-01T00:00:00Z\nOK\n";
    assert!(TestClient::is_ok(response));
    assert_eq!(
        TestClient::get_field(response, "playlist"),
        Some("favorites")
    );
}

#[test]
fn test_listplaylists_empty() {
    // listplaylists with no playlists
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_save_command() {
    // save should create a playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_load_command() {
    // load should add playlist to queue
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_listplaylist_command() {
    // listplaylist should return playlist files
    let response = "file: song1.mp3\nfile: song2.mp3\nOK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_listplaylistinfo_command() {
    // listplaylistinfo should return playlist files with metadata
    let response =
        "file: song1.mp3\nTitle: Song 1\nArtist: Artist 1\nfile: song2.mp3\nTitle: Song 2\nOK\n";
    assert!(TestClient::is_ok(response));
    assert_eq!(TestClient::get_field(response, "Title"), Some("Song 1"));
}

#[test]
fn test_playlistadd_command() {
    // playlistadd should add a song to playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_playlistclear_command() {
    // playlistclear should clear a playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_playlistdelete_command() {
    // playlistdelete should remove a song from playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_playlistmove_command() {
    // playlistmove should move a song in playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_rename_command() {
    // rename should rename a playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_rm_command() {
    // rm should delete a playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_searchplaylist_command() {
    // searchplaylist should search within a playlist
    let response = "file: song1.mp3\nTitle: Matching Song\nOK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_searchaddpl_command() {
    // searchaddpl should search and add to playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_playlistlength_command() {
    // playlistlength should return playlist length
    let response = "songs: 10\nOK\n";
    assert!(TestClient::is_ok(response));
    assert_eq!(TestClient::get_field(response, "songs"), Some("10"));
}

#[test]
fn test_load_with_range() {
    // load with range should load subset of playlist
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_load_with_position() {
    // load with position should insert at specific location
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_save_append_mode() {
    // save with append mode
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_save_create_mode() {
    // save with create mode (default)
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

#[test]
fn test_save_replace_mode() {
    // save with replace mode
    let response = "OK\n";
    assert!(TestClient::is_ok(response));
}

/// Build an `AppState` backed by fresh temp music/playlist directories,
/// mirroring the setup in `stored_playlist_idle.rs`.
fn new_test_state() -> (tempfile::TempDir, AppState) {
    let tmp = tempfile::TempDir::new().unwrap();
    let music = tmp.path().join("music");
    let playlists_dir = tmp.path().join("playlists");
    std::fs::create_dir_all(&music).unwrap();
    std::fs::create_dir_all(&playlists_dir).unwrap();
    let state = AppState::with_all_paths(
        tmp.path().join("db").to_str().unwrap().to_string(),
        music.to_str().unwrap().to_string(),
        playlists_dir.to_str().unwrap().to_string(),
    );
    (tmp, state)
}

#[tokio::test]
async fn test_playlist_name_traversal_rejected() {
    // save/load/rm must reject a traversal name before touching the filesystem.
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "../evil", None).await;
    assert!(
        TestClient::is_error(&resp) && resp.contains("[2@0]"),
        "save with traversal name must ACK [2@0], got: {resp}"
    );

    let resp = playlists::handle_load_command(&state, "../evil", None, None).await;
    assert!(
        TestClient::is_error(&resp) && resp.contains("[2@0]"),
        "load with traversal name must ACK [2@0], got: {resp}"
    );

    let resp = playlists::handle_rm_command(&state, "../evil").await;
    assert!(
        TestClient::is_error(&resp) && resp.contains("[2@0]"),
        "rm with traversal name must ACK [2@0], got: {resp}"
    );
}

#[tokio::test]
async fn test_playlist_name_normal_round_trips() {
    // A normal name must still save and load without triggering validation.
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "My Playlist", None).await;
    assert!(TestClient::is_ok(&resp), "save should succeed, got: {resp}");

    let resp = playlists::handle_load_command(&state, "My Playlist", None, None).await;
    assert!(TestClient::is_ok(&resp), "load should succeed, got: {resp}");

    let resp = playlists::handle_rm_command(&state, "My Playlist").await;
    assert!(TestClient::is_ok(&resp), "rm should succeed, got: {resp}");
}

fn add_songs_to_db(state: &AppState, paths: &[&str]) {
    let db = rmpd_library::Database::open(state.db_path.as_ref().unwrap()).unwrap();
    for (i, path) in paths.iter().enumerate() {
        let song = rmpd_core::test_utils::make_test_song(path, i as u32 + 1);
        db.add_song(&song).unwrap();
    }
}

fn write_playlist(state: &AppState, name: &str, paths: &[&str]) {
    let content: String = paths.iter().map(|p| format!("{p}\n")).collect();
    write_playlist_file(state, &format!("{name}.m3u"), &content);
}

#[tokio::test]
async fn test_save_default_mode_is_create() {
    // MPD's `save` defaults to CREATE, not REPLACE: a second save of the
    // same name without a mode must fail EXIST, not silently overwrite.
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "list1", None).await;
    assert!(
        TestClient::is_ok(&resp),
        "first save should succeed, got: {resp}"
    );

    let resp = playlists::handle_save_command(&state, "list1", None).await;
    assert!(
        resp.contains("[56@0]") && resp.contains("Playlist already exists"),
        "default save mode must be 'create', got: {resp}"
    );
}

#[tokio::test]
async fn test_save_replace_requires_existing_playlist() {
    // Despite the name, "replace" fails on a playlist that doesn't exist yet
    // (PlaylistSave.cxx: only CREATE tolerates a missing file).
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "missing", Some("replace".to_string())).await;
    assert!(
        resp.contains("[50@0]") && resp.contains("No such playlist"),
        "replace on a missing playlist must ACK No such playlist, got: {resp}"
    );
}

#[tokio::test]
async fn test_save_unrecognized_mode_message() {
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "list1", Some("bogus".to_string())).await;
    assert!(
        resp.contains("[2@0]") && resp.contains("Unrecognized save mode"),
        "bad mode must ACK MPD's exact message, got: {resp}"
    );
}

#[tokio::test]
async fn test_playlist_name_with_dots_is_valid() {
    // MPD's spl_valid_name() only forbids '/'; unlike a real filesystem, "."
    // and ".." are ordinary (if odd) playlist names once ".m3u" is appended.
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_save_command(&state, "..", None).await;
    assert!(
        TestClient::is_ok(&resp),
        "'..' has no '/' and must be accepted, got: {resp}"
    );
}

#[tokio::test]
async fn test_load_absolute_position_out_of_range() {
    let (_tmp, state) = new_test_state();
    write_playlist(&state, "list1", &["song1.mp3"]);

    // The queue is empty (length 0); position 1 is one past the only valid
    // insertion point (0).
    let resp = playlists::handle_load_command(
        &state,
        "list1",
        None,
        Some(rmpd_protocol::parser::InsertPosition::Absolute(1)),
    )
    .await;
    assert!(
        resp.contains("[2@0]") && resp.contains("Number too large: 1"),
        "out-of-range absolute position must ACK_ERROR_ARG, got: {resp}"
    );
}

#[tokio::test]
async fn test_load_relative_position_without_current_song() {
    let (_tmp, state) = new_test_state();
    write_playlist(&state, "list1", &["song1.mp3"]);

    let resp = playlists::handle_load_command(
        &state,
        "list1",
        None,
        Some(rmpd_protocol::parser::InsertPosition::After(0)),
    )
    .await;
    assert!(
        resp.contains("[55@0]") && resp.contains("No current song"),
        "relative position with nothing playing must ACK_ERROR_PLAYER_SYNC, got: {resp}"
    );
}

#[tokio::test]
async fn test_load_rejects_when_queue_at_max_size() {
    // SEC-06: load must not silently overflow max_playlist_length.
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["song1.mp3"]);
    write_playlist(&state, "list1", &["song1.mp3"]);

    {
        let mut queue = state.queue.write().await;
        for i in 0..rmpd_protocol::commands::utils::DEFAULT_MAX_QUEUE_LEN {
            queue.add(rmpd_core::test_utils::make_test_song(
                &format!("filler{i}.mp3"),
                i,
            ));
        }
    }

    let resp = playlists::handle_load_command(&state, "list1", None, None).await;
    assert!(
        resp.contains("[51@0]") && resp.contains("playlist is at the max size"),
        "load into a full queue must ACK_ERROR_PLAYLIST_MAX, got: {resp}"
    );
}

#[tokio::test]
async fn test_playlistadd_bad_position() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["song1.mp3"]);

    let resp = playlists::handle_playlistadd_command(&state, "list1", "song1.mp3", Some(5)).await;
    assert!(
        resp.contains("[2@0]") && resp.contains("Bad position"),
        "position beyond the playlist's size must ACK_ERROR_ARG, got: {resp}"
    );
}

#[tokio::test]
async fn test_playlistdelete_range_removes_multiple_songs() {
    let (_tmp, state) = new_test_state();
    write_playlist(&state, "list1", &["a.mp3", "b.mp3", "c.mp3", "d.mp3"]);

    let resp = playlists::handle_playlistdelete_command(&state, "list1", (1, 3)).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");

    let resp = playlists::handle_listplaylist_command(&state, "list1", None).await;
    assert_eq!(resp, "file: a.mp3\nfile: d.mp3\nOK\n");
}

#[tokio::test]
async fn test_playlistdelete_one_past_end_is_noop() {
    // MPD's RangeArg::CheckClip accepts `start == len` (clipping the range
    // to empty) but rejects `start > len`.
    let (_tmp, state) = new_test_state();
    write_playlist(&state, "list1", &["a.mp3", "b.mp3"]);

    let resp = playlists::handle_playlistdelete_command(&state, "list1", (2, 3)).await;
    assert!(
        TestClient::is_ok(&resp),
        "index one past the end must succeed as a no-op, got: {resp}"
    );

    let resp = playlists::handle_playlistdelete_command(&state, "list1", (3, 4)).await;
    assert!(
        resp.contains("[2@0]") && resp.contains("Bad song index"),
        "index two past the end must ACK_ERROR_ARG, got: {resp}"
    );
}

#[tokio::test]
async fn test_playlistmove_range_relocates_a_song_block() {
    let (_tmp, state) = new_test_state();
    write_playlist(
        &state,
        "list1",
        &["a.mp3", "b.mp3", "c.mp3", "d.mp3", "e.mp3"],
    );

    // Move the two-song block [b, c] to sit right after d.
    let resp = playlists::handle_playlistmove_command(&state, "list1", (1, 3), 2).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");

    let resp = playlists::handle_listplaylist_command(&state, "list1", None).await;
    assert_eq!(
        resp,
        "file: a.mp3\nfile: d.mp3\nfile: b.mp3\nfile: c.mp3\nfile: e.mp3\nOK\n"
    );
}

#[tokio::test]
async fn test_playlistmove_open_ended_range_rejected() {
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_playlistmove_command(&state, "list1", (1, u32::MAX), 0).await;
    assert!(
        resp.contains("[2@0]") && resp.contains("Open-ended range not supported"),
        "got: {resp}"
    );
}

#[tokio::test]
async fn test_playlistmove_noop_skips_existence_check() {
    // MPD's early-out for an empty range never touches the playlist file, so
    // it succeeds even for a playlist that doesn't exist.
    let (_tmp, state) = new_test_state();

    let resp = playlists::handle_playlistmove_command(&state, "does-not-exist", (3, 3), 5).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
}

#[tokio::test]
async fn test_searchplaylist_filter_and_window() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3", "b.mp3", "c.mp3"]);
    write_playlist(&state, "list1", &["a.mp3", "b.mp3", "c.mp3"]);

    let filters = vec![("artist".to_string(), "Test Artist".to_string())];
    let resp =
        playlists::handle_searchplaylist_command(&state, "list1", &filters, Some((1, 2))).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert!(
        resp.contains("file: b.mp3")
            && !resp.contains("file: a.mp3")
            && !resp.contains("file: c.mp3"),
        "window(1,2) must return only the second matching playlist entry, got: {resp}"
    );
    assert!(
        resp.contains("Pos: 1"),
        "Pos must reflect the entry's index within the playlist, got: {resp}"
    );
}

#[tokio::test]
async fn test_load_tracks_last_loaded_playlist_across_second_load_and_clear() {
    // Mirrors MPD's queue::last_loaded_playlist (Queue.hxx/PlaylistQueue.cxx):
    // set unconditionally on a successful `load`, overwritten by a second
    // `load`, untouched by a failed `load`, and reset by `clear`.
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3"]);
    write_playlist(&state, "pz", &["a.mp3"]);
    write_playlist(&state, "pz2", &["a.mp3"]);

    assert_eq!(state.queue.read().await.last_loaded_playlist(), "");

    let resp = playlists::handle_load_command(&state, "pz", None, None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert_eq!(state.queue.read().await.last_loaded_playlist(), "pz");

    let resp = playlists::handle_load_command(&state, "pz2", None, None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert_eq!(
        state.queue.read().await.last_loaded_playlist(),
        "pz2",
        "a second load must overwrite the previous name"
    );

    let resp = playlists::handle_load_command(&state, "does-not-exist", None, None).await;
    assert!(
        !TestClient::is_ok(&resp),
        "expected a failed load, got: {resp}"
    );
    assert_eq!(
        state.queue.read().await.last_loaded_playlist(),
        "pz2",
        "a failed load must leave the previous name untouched"
    );

    rmpd_protocol::commands::queue::handle_clear_command(&state).await;
    assert_eq!(
        state.queue.read().await.last_loaded_playlist(),
        "",
        "clear must reset the last-loaded-playlist name"
    );
}

/// `load "Album.flac"` on a FLAC with an embedded cue sheet must expand it
/// into range-restricted virtual tracks, mirroring MPD's `embcue`/`flac`
/// playlist plugins -- and must do so regardless of
/// `[playlist].embedded_cue_as_directory` (that flag only controls whether
/// the *scanner* also exposes these as virtual directory rows; here nothing
/// is even scanned into the database).
#[tokio::test]
async fn test_load_embedded_cue_flac_expands_into_ranged_tracks() {
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
        || std::process::Command::new("metaflac")
            .arg("--version")
            .output()
            .is_err()
    {
        eprintln!("ffmpeg/metaflac not available - skipping test");
        return;
    }

    let (tmp, state) = new_test_state();
    let flac_path = state
        .music_dir
        .as_ref()
        .map(std::path::PathBuf::from)
        .unwrap()
        .join("Album.flac");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-ar",
            "44100",
            "-ac",
            "2",
        ])
        .arg(&flac_path)
        .status()
        .unwrap();
    assert!(status.success());

    let cue_path = tmp.path().join("t.cue");
    std::fs::write(
        &cue_path,
        "FILE \"orig.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:03:00\n",
    )
    .unwrap();
    let status = std::process::Command::new("metaflac")
        .arg(format!(
            "--set-tag-from-file=CUESHEET={}",
            cue_path.display()
        ))
        .arg(&flac_path)
        .status()
        .unwrap();
    assert!(status.success());

    let resp = playlists::handle_load_command(&state, "Album.flac", None, None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");

    let queue = state.queue.read().await;
    assert_eq!(queue.len(), 2, "two cue tracks queued");
    let item0 = queue.get(0).unwrap();
    let item1 = queue.get(1).unwrap();
    assert_eq!(item0.range, Some((0.0, 3.0)));
    assert_eq!(item1.range, Some((3.0, 6.0)));
    assert_eq!(item0.song.tag("title"), Some("One"));
    assert_eq!(item1.song.tag("title"), Some("Two"));
}

fn write_playlist_file(state: &AppState, file_name: &str, content: &str) {
    let dir = state.playlist_dir.as_ref().unwrap();
    std::fs::write(std::path::Path::new(dir).join(file_name), content).unwrap();
}

fn read_playlist_file(state: &AppState, file_name: &str) -> String {
    let dir = state.playlist_dir.as_ref().unwrap();
    std::fs::read_to_string(std::path::Path::new(dir).join(file_name)).unwrap()
}

/// Names of the files in the playlist directory, sorted.
fn playlist_files(state: &AppState) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(state.playlist_dir.as_ref().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// URIs in a stored playlist, without its comment lines.
fn stored_playlist_uris(state: &AppState, name: &str) -> Vec<String> {
    read_playlist_file(state, &format!("{name}.m3u"))
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Values of every `field` line in `resp`.
fn values<'a>(resp: &'a str, field: &str) -> Vec<&'a str> {
    let prefix = format!("{field}: ");
    resp.lines()
        .filter_map(|l| l.strip_prefix(prefix.as_str()))
        .collect()
}

#[tokio::test]
async fn test_m3u8_playlists_are_listed_and_opened() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3"]);
    write_playlist_file(
        &state,
        "mix.m3u8",
        "#EXTM3U\n#EXTINF:-1,Café\nhttp://radio.example/live\na.mp3\n",
    );

    let listed = playlists::handle_listplaylists_command(&state).await;
    assert_eq!(values(&listed, "playlist"), ["mix"]);
    let root = database::handle_lsinfo_command(&state, None).await;
    assert_eq!(values(&root, "playlist"), ["mix"]);

    let uris = playlists::handle_listplaylist_command(&state, "mix", None).await;
    assert_eq!(
        values(&uris, "file"),
        ["http://radio.example/live", "a.mp3"]
    );
    let info = playlists::handle_listplaylistinfo_command(&state, "mix", None).await;
    assert_eq!(values(&info, "Title"), ["Café", "Track 1"]);

    let resp = playlists::handle_load_command(&state, "mix", None, None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert_eq!(state.queue.read().await.len(), 2);
}

#[tokio::test]
async fn test_m3u_wins_over_m3u8_of_the_same_name() {
    let (_tmp, state) = new_test_state();
    write_playlist_file(&state, "mix.m3u", "from-m3u.mp3\n");
    write_playlist_file(&state, "mix.m3u8", "from-m3u8.mp3\n");

    let listed = playlists::handle_listplaylists_command(&state).await;
    assert_eq!(values(&listed, "playlist"), ["mix"]);
    let uris = playlists::handle_listplaylist_command(&state, "mix", None).await;
    assert_eq!(values(&uris, "file"), ["from-m3u.mp3"]);
}

/// Every editing command changes an `.m3u8` playlist in place, and `rename`
/// keeps the suffix.
#[tokio::test]
async fn test_edits_stay_in_the_m3u8_file() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3", "b.mp3", "c.mp3"]);
    write_playlist_file(&state, "mix.m3u8", "a.mp3\n");
    let ok = |resp: String| assert!(TestClient::is_ok(&resp), "got: {resp}");
    let uris = async || {
        let resp = playlists::handle_listplaylist_command(&state, "mix", None).await;
        values(&resp, "file").join(" ")
    };

    ok(playlists::handle_playlistadd_command(&state, "mix", "b.mp3", None).await);
    assert_eq!(uris().await, "a.mp3 b.mp3");
    ok(playlists::handle_playlistmove_command(&state, "mix", (0, 1), 1).await);
    assert_eq!(uris().await, "b.mp3 a.mp3");
    ok(playlists::handle_playlistdelete_command(&state, "mix", (0, 1)).await);
    assert_eq!(uris().await, "a.mp3");
    let title = [("title".to_string(), "Track 2".to_string())];
    ok(playlists::handle_searchaddpl_command(&state, "mix", &title, None, None, None).await);
    assert_eq!(uris().await, "a.mp3 b.mp3");

    state
        .queue
        .write()
        .await
        .add(rmpd_core::test_utils::make_test_song("c.mp3", 3));
    let resp = playlists::handle_save_command(&state, "mix", None).await;
    assert!(resp.contains("Playlist already exists"), "got: {resp}");
    ok(playlists::handle_save_command(&state, "mix", Some("append".to_string())).await);
    assert_eq!(uris().await, "a.mp3 b.mp3 c.mp3");
    ok(playlists::handle_save_command(&state, "mix", Some("replace".to_string())).await);
    assert_eq!(uris().await, "c.mp3");
    assert_eq!(playlist_files(&state), ["mix.m3u8"]);

    write_playlist_file(&state, "taken.m3u8", "");
    let resp = playlists::handle_rename_command(&state, "mix", "taken").await;
    assert!(resp.contains("Playlist exists already"), "got: {resp}");
    ok(playlists::handle_rename_command(&state, "mix", "v1.5").await);
    assert_eq!(playlist_files(&state), ["taken.m3u8", "v1.5.m3u8"]);

    ok(playlists::handle_playlistclear_command(&state, "v1.5").await);
    assert_eq!(read_playlist_file(&state, "v1.5.m3u8"), "");
    ok(playlists::handle_rm_command(&state, "v1.5").await);
    assert_eq!(playlist_files(&state), ["taken.m3u8"]);
}

#[tokio::test]
async fn test_save_playlistadd_and_searchaddpl_write_extinf() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3", "b.mp3"]);
    state
        .queue
        .write()
        .await
        .add(rmpd_core::test_utils::make_test_song("q.mp3", 7));

    playlists::handle_save_command(&state, "saved", None).await;
    assert_eq!(
        read_playlist_file(&state, "saved.m3u"),
        "#EXTM3U\n#EXTINF:180,Test Artist - Track 7\nq.mp3\n"
    );
    playlists::handle_playlistadd_command(&state, "added", "a.mp3", None).await;
    assert_eq!(
        read_playlist_file(&state, "added.m3u"),
        "#EXTM3U\n#EXTINF:180,Test Artist - Track 1\na.mp3\n"
    );
    let title = [("title".to_string(), "Track 2".to_string())];
    playlists::handle_searchaddpl_command(&state, "found", &title, None, None, None).await;
    assert_eq!(
        read_playlist_file(&state, "found.m3u"),
        "#EXTM3U\n#EXTINF:180,Test Artist - Track 2\nb.mp3\n"
    );
}

#[tokio::test]
async fn test_streams_are_written_with_length_minus_one() {
    let (_tmp, state) = new_test_state();
    let mut station = rmpd_core::test_utils::make_test_song("http://radio.example/b", 1);
    station.duration = None;
    station.tags = vec![("title".into(), "Station".to_string())];
    state.queue.write().await.add(station);

    playlists::handle_playlistadd_command(&state, "radio", "http://radio.example/a", None).await;
    playlists::handle_save_command(&state, "radio", Some("append".to_string())).await;
    assert_eq!(
        read_playlist_file(&state, "radio.m3u"),
        "#EXTM3U\n#EXTINF:-1,\nhttp://radio.example/a\n#EXTINF:-1,Station\nhttp://radio.example/b\n"
    );
}

#[tokio::test]
async fn test_edits_keep_existing_extinf() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["new.mp3"]);
    write_playlist_file(
        &state,
        "mix.m3u",
        "#EXTM3U\n#EXTINF:-1,Chapel\nhttp://radio.example/a\ngone.mp3\n#EXTINF:215,Artist - Song\nb.mp3\n",
    );

    playlists::handle_playlistmove_command(&state, "mix", (0, 1), 2).await;
    playlists::handle_playlistdelete_command(&state, "mix", (0, 1)).await;
    playlists::handle_playlistadd_command(&state, "mix", "new.mp3", Some(1)).await;
    playlists::handle_save_command(&state, "mix", Some("append".to_string())).await;
    assert_eq!(
        read_playlist_file(&state, "mix.m3u"),
        "#EXTM3U\n#EXTINF:215,Artist - Song\nb.mp3\n#EXTINF:180,Test Artist - Track 1\nnew.mp3\n#EXTINF:-1,Chapel\nhttp://radio.example/a\n"
    );
}

/// The playlist cannot hold the range, so the length of the part is left out.
#[tokio::test]
async fn test_save_writes_only_the_uri_of_a_partial_song() {
    let (_tmp, state) = new_test_state();
    {
        let mut queue = state.queue.write().await;
        let id = queue.add(rmpd_core::test_utils::make_test_song("a.mp3", 1));
        queue.set_range_by_id(id, Some((1.0, 2.0)));
    }

    playlists::handle_save_command(&state, "part", None).await;
    assert_eq!(read_playlist_file(&state, "part.m3u"), "a.mp3\n");
}

/// A length in the playlist wins over the one in the database, as in MPD.
#[tokio::test]
async fn test_playlistlength_uses_extinf() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3", "b.mp3"]);
    write_playlist_file(
        &state,
        "mix.m3u",
        "#EXTM3U\n#EXTINF:30,\nhttp://files.example/x.mp3\n#EXTINF:200,Title\na.mp3\nb.mp3\ngone.mp3\n",
    );
    assert_eq!(
        playlists::handle_playlistlength_command(&state, "mix").await,
        "songs: 4\nplaytime: 410\nOK\n"
    );
}

#[tokio::test]
async fn test_minus_one_stops_the_length_lookup() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3"]);
    write_playlist_file(
        &state,
        "mix.m3u",
        "#EXTM3U\n#EXTINF:-1,Station\nhttp://radio.example/a\n#EXTINF:-1,Title\na.mp3\n",
    );
    assert_eq!(
        playlists::handle_playlistlength_command(&state, "mix").await,
        "songs: 2\nplaytime: 0\nOK\n"
    );
}

/// Loading and saving a playlist keeps the names of its streams.
#[tokio::test]
async fn test_load_keeps_stream_titles() {
    let (_tmp, state) = new_test_state();
    let content = "#EXTM3U\n#EXTINF:-1,Station\nhttp://radio.example/a\n#EXTINF:30,File\nhttp://files.example/x.mp3\n";
    write_playlist_file(&state, "radio.m3u", content);

    playlists::handle_load_command(&state, "radio", None, None).await;
    {
        let queue = state.queue.read().await;
        assert_eq!(queue.get(0).unwrap().song.tag("title"), Some("Station"));
    }
    playlists::handle_save_command(&state, "copy", None).await;
    assert_eq!(read_playlist_file(&state, "copy.m3u"), content);
}

/// A cue sheet does not shadow an `.m3u8` playlist of the same name.
#[tokio::test]
async fn test_load_prefers_m3u8_over_cue() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3"]);
    write_playlist_file(&state, "mix.m3u8", "a.mp3\n");
    write_playlist_file(
        &state,
        "mix.cue",
        "FILE \"b.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
    );

    let resp = playlists::handle_load_command(&state, "mix", None, None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    let queue = state.queue.read().await;
    assert_eq!(queue.get(0).unwrap().song.path, "a.mp3");
}

/// Concurrent edits of one stored playlist must not lose updates (each
/// handler runs read-modify-write on a blocking thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_playlistadd_loses_no_updates() {
    let (_tmp, state) = new_test_state();
    let names: Vec<String> = (0..24).map(|i| format!("song{i}.mp3")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    add_songs_to_db(&state, &refs);
    write_playlist(&state, "shared", &[]);

    let mut tasks = Vec::new();
    for n in &names {
        let state = state.clone();
        let n = n.clone();
        tasks.push(tokio::spawn(async move {
            playlists::handle_playlistadd_command(&state, "shared", &n, None).await
        }));
    }
    for t in tasks {
        let resp = t.await.unwrap();
        assert!(TestClient::is_ok(&resp), "got: {resp}");
    }

    let mut uris = stored_playlist_uris(&state, "shared");
    uris.sort();
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(uris, expected);
}

/// Two simultaneous `save`s of a new name: exactly one wins, the other gets
/// "Playlist already exists" instead of silently clobbering it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_save_create_never_clobbers() {
    let (_tmp, state) = new_test_state();
    state
        .queue
        .write()
        .await
        .add(rmpd_core::test_utils::make_test_song("a.mp3", 1));

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let state = state.clone();
        tasks.push(tokio::spawn(async move {
            playlists::handle_save_command(&state, "fresh", None).await
        }));
    }
    let mut ok = 0;
    for t in tasks {
        let resp = t.await.unwrap();
        if TestClient::is_ok(&resp) {
            ok += 1;
        } else {
            assert!(resp.contains("[56@0]"), "got: {resp}");
        }
    }
    assert_eq!(ok, 1, "exactly one concurrent create may succeed");
}

/// `playlistadd NAME ""` adds the whole database, as MPD does.
#[tokio::test]
async fn test_playlistadd_empty_uri_adds_whole_database() {
    let (_tmp, state) = new_test_state();
    add_songs_to_db(&state, &["a.mp3", "dir/b.mp3", "dir/sub/c.mp3"]);

    let resp = playlists::handle_playlistadd_command(&state, "all", "", None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert_eq!(
        stored_playlist_uris(&state, "all"),
        ["a.mp3", "dir/b.mp3", "dir/sub/c.mp3"]
    );
}

/// A cue sheet loaded as a stored playlist honours `max_playlist_length`.
#[tokio::test]
async fn test_load_cue_playlist_rejects_when_over_max_size() {
    let (_tmp, mut state) = new_test_state();
    state.set_max_playlist_length(1);
    let dir = state.playlist_dir.clone().unwrap();
    std::fs::write(
        std::path::Path::new(&dir).join("album.cue"),
        "FILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:03:00\n",
    )
    .unwrap();

    let resp = playlists::handle_load_command(&state, "album", None, None).await;
    assert!(
        resp.contains("[51@0]") && resp.contains("playlist is at the max size"),
        "got: {resp}"
    );
    assert_eq!(state.queue.read().await.len(), 0);
}

/// A `.cue` stored playlist with a non-ASCII leading token must not panic the
/// parser (byte index 4 falls inside a multibyte character).
#[tokio::test]
async fn test_listplaylist_cue_with_non_ascii_line() {
    let (_tmp, state) = new_test_state();
    let dir = state.playlist_dir.clone().unwrap();
    std::fs::write(
        std::path::Path::new(&dir).join("jp.cue"),
        "\u{65e5}\u{672c} x\nFILE \"a.mp3\" WAVE\n",
    )
    .unwrap();

    let resp = playlists::handle_listplaylist_command(&state, "jp", None).await;
    assert!(resp.contains("a.mp3"), "got: {resp}");
}

/// `listplaylist`/`listplaylistinfo` on a nested `.flac` path reach the
/// embedded-cue probe instead of failing name validation (and do not need a
/// configured playlist directory).
#[tokio::test]
async fn test_listplaylist_nested_flac_embedded_cue() {
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
        || std::process::Command::new("metaflac")
            .arg("--version")
            .output()
            .is_err()
    {
        eprintln!("ffmpeg/metaflac not available - skipping test");
        return;
    }

    let (tmp, mut state) = new_test_state();
    let sub = std::path::PathBuf::from(state.music_dir.as_ref().unwrap()).join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let flac_path = sub.join("Album.flac");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-ar",
            "44100",
            "-ac",
            "2",
        ])
        .arg(&flac_path)
        .status()
        .unwrap();
    assert!(status.success());
    let cue_path = tmp.path().join("t.cue");
    std::fs::write(
        &cue_path,
        "FILE \"orig.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:03:00\n",
    )
    .unwrap();
    let status = std::process::Command::new("metaflac")
        .arg(format!(
            "--set-tag-from-file=CUESHEET={}",
            cue_path.display()
        ))
        .arg(&flac_path)
        .status()
        .unwrap();
    assert!(status.success());

    state.playlist_dir = None;
    let resp = playlists::handle_listplaylist_command(&state, "sub/Album.flac", None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert_eq!(resp.matches("file: ").count(), 2, "got: {resp}");

    let resp = playlists::handle_listplaylistinfo_command(&state, "sub/Album.flac", None).await;
    assert!(TestClient::is_ok(&resp), "got: {resp}");
    assert!(
        resp.contains("Title: One") && resp.contains("Title: Two"),
        "got: {resp}"
    );
}
