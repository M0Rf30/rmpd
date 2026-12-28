// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `[database] mode = "filesystem"`: local files are browsed and queued
//! straight from `music_directory`, with no scan and no database rows.

use std::path::{Path, PathBuf};

use rmpd_core::config::DatabaseMode;
use rmpd_protocol::AppState;
use rmpd_protocol::commands::database::{
    handle_listall_command, handle_lsinfo_command, handle_update_command,
};
use rmpd_protocol::commands::playlists::{
    handle_load_command, handle_playlistadd_command, handle_playlistlength_command,
};
use rmpd_protocol::commands::queue::{handle_add_command, handle_addid_command};
use tempfile::TempDir;

fn fixture_flac() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../rmpd-library/tests/fixtures/samples/basic.flac")
}

fn put_flac(music: &Path, uri: &str) {
    let path = music.join(uri);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::copy(fixture_flac(), path).unwrap();
}

/// Music directory: `top.flac`, `notes.pdf`, `Share/b.flac`, `Share/a.flac`,
/// `Share/Sub/c.flac`; a playlist directory with `pl.m3u`.
fn filesystem_state(tmp: &TempDir) -> AppState {
    let music = tmp.path().join("music");
    for uri in [
        "top.flac",
        "Share/b.flac",
        "Share/a.flac",
        "Share/Sub/c.flac",
    ] {
        put_flac(&music, uri);
    }
    std::fs::write(music.join("notes.pdf"), b"%PDF").unwrap();
    let playlists = tmp.path().join("playlists");
    std::fs::create_dir_all(&playlists).unwrap();
    std::fs::write(
        playlists.join("pl.m3u"),
        "Share/Sub/c.flac\nnotes.pdf\ngone.flac\n",
    )
    .unwrap();
    let mut state = AppState::with_all_paths(
        tmp.path().join("db").to_string_lossy().into_owned(),
        music.to_string_lossy().into_owned(),
        playlists.to_string_lossy().into_owned(),
    );
    state.set_database_mode(DatabaseMode::Filesystem);
    state
}

async fn queued(state: &AppState) -> Vec<(String, Option<String>)> {
    let q = state.queue.read().await;
    q.items()
        .iter()
        .map(|i| {
            (
                i.song.path.to_string(),
                i.song.tag("title").map(str::to_owned),
            )
        })
        .collect()
}

fn lines<'a>(resp: &'a str, key: &str) -> Vec<&'a str> {
    let prefix = format!("{key}: ");
    resp.lines()
        .filter_map(|l| l.strip_prefix(prefix.as_str()))
        .collect()
}

#[tokio::test]
async fn lsinfo_reads_directories_from_disk() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);

    let root = handle_lsinfo_command(&state, None).await;
    assert!(root.ends_with("OK\n"), "{root}");
    assert_eq!(lines(&root, "file"), ["top.flac"]);
    assert_eq!(lines(&root, "directory"), ["Share"]);
    assert!(lines(&root, "playlist").contains(&"pl"), "{root}");

    let share = handle_lsinfo_command(&state, Some("Share")).await;
    assert_eq!(lines(&share, "file"), ["Share/a.flac", "Share/b.flac"]);
    assert_eq!(lines(&share, "directory"), ["Share/Sub"]);

    let file = handle_lsinfo_command(&state, Some("Share/a.flac")).await;
    assert_eq!(lines(&file, "file"), ["Share/a.flac"]);
    assert_eq!(lines(&file, "Title"), ["Test Song"]);

    let missing = handle_lsinfo_command(&state, Some("Nope")).await;
    assert!(missing.starts_with("ACK [50@0]"), "{missing}");
}

#[tokio::test]
async fn listall_walks_the_music_directory() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    let resp = handle_listall_command(&state, None).await;
    assert_eq!(
        lines(&resp, "file"),
        [
            "top.flac",
            "Share/a.flac",
            "Share/b.flac",
            "Share/Sub/c.flac"
        ]
    );
    assert_eq!(lines(&resp, "directory"), ["Share", "Share/Sub"]);
}

#[tokio::test]
async fn add_directory_queues_its_files_with_tags_in_tree_order() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    let resp = handle_add_command(&state, "Share", None).await;
    assert_eq!(resp, "OK\n");
    let title = Some("Test Song".to_owned());
    assert_eq!(
        queued(&state).await,
        [
            ("Share/a.flac".to_owned(), title.clone()),
            ("Share/b.flac".to_owned(), title.clone()),
            ("Share/Sub/c.flac".to_owned(), title),
        ]
    );
}

#[tokio::test]
async fn a_new_file_is_queueable_without_an_update() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    put_flac(&tmp.path().join("music"), "Later/new.flac");

    let resp = handle_addid_command(&state, "Later/new.flac", None).await;
    assert!(resp.starts_with("Id: "), "{resp}");
    assert_eq!(
        queued(&state).await,
        [("Later/new.flac".to_owned(), Some("Test Song".to_owned()))]
    );
}

#[tokio::test]
async fn non_audio_or_missing_files_are_rejected() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    for uri in ["notes.pdf", "gone.flac", "../music/top.flac"] {
        let resp = handle_addid_command(&state, uri, None).await;
        assert!(resp.starts_with("ACK [50@0]"), "{uri}: {resp}");
        let resp = handle_add_command(&state, uri, None).await;
        assert!(resp.starts_with("ACK"), "{uri}: {resp}");
    }
    assert!(queued(&state).await.is_empty());
}

#[tokio::test]
async fn load_reads_local_playlist_entries_from_disk() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    let resp = handle_load_command(&state, "pl", None, None).await;
    assert_eq!(resp, "OK\n");
    assert_eq!(
        queued(&state).await,
        [("Share/Sub/c.flac".to_owned(), Some("Test Song".to_owned()))]
    );
}

#[tokio::test]
async fn playlistadd_writes_extinf() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    let broken = tmp.path().join("music/Share/broken.flac");
    std::fs::write(broken, b"not a flac").unwrap();
    let resp = handle_playlistadd_command(&state, "new", "Share", None).await;
    assert_eq!(resp, "OK\n");

    let written = std::fs::read_to_string(tmp.path().join("playlists/new.m3u")).unwrap();
    let extinf = "#EXTINF:1,Test Artist - Test Song";
    assert_eq!(
        written.lines().collect::<Vec<_>>(),
        [
            "#EXTM3U",
            extinf,
            "Share/a.flac",
            extinf,
            "Share/b.flac",
            "Share/broken.flac",
            extinf,
            "Share/Sub/c.flac",
        ]
    );
}

/// Only entries without `#EXTINF` are opened: a missing file still counts with
/// the length in the playlist.
#[tokio::test]
async fn playlistlength_opens_no_song_with_a_known_length() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    std::fs::write(
        tmp.path().join("playlists/known.m3u"),
        "#EXTM3U\n#EXTINF:100,Title\ngone.flac\ntop.flac\n",
    )
    .unwrap();
    assert_eq!(
        handle_playlistlength_command(&state, "known").await,
        "songs: 2\nplaytime: 101\nOK\n"
    );
}

#[tokio::test]
async fn update_scans_nothing() {
    let tmp = TempDir::new().unwrap();
    let state = filesystem_state(&tmp);
    let resp = handle_update_command(&state, None, false).await;
    assert!(resp.starts_with("updating_db: "), "{resp}");
    // No scan job was started: the job is already over.
    assert_eq!(state.status.read().await.updating_db, None);
}
