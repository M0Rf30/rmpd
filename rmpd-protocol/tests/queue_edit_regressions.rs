// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Regression tests for queue-edit handlers: block inserts at a position,
//! relative positions against a stale current song, `move` destination
//! bounds, range deletes and the queue length cap.

mod common;
#[path = "common/state_helpers.rs"]
mod state_helpers;
#[path = "common/tcp_harness.rs"]
mod tcp_harness;

use rmpd_core::state::QueuePosition;
use rmpd_protocol::state::AppState;
use state_helpers::{StatusBuilder, create_test_queue};
use std::sync::Arc;
use tcp_harness::*;
use tokio::sync::RwLock;

fn files(info: &str) -> Vec<&str> {
    info.lines()
        .filter_map(|l| l.strip_prefix("file: "))
        .collect()
}

async fn setup_with_songs(
    paths: &[&str],
    state_edit: impl FnOnce(&mut AppState),
) -> (MpdTestServer, MpdTestClient, tempfile::TempDir) {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let db_path_str = db_path.to_str().unwrap().to_string();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let playlist_dir = tmp.path().join("playlists");
    std::fs::create_dir_all(&playlist_dir).unwrap();
    {
        let db = rmpd_library::Database::open(&db_path_str).unwrap();
        for (i, path) in paths.iter().enumerate() {
            db.add_song(&state_helpers::make_test_song(path, i as u32 + 1))
                .unwrap();
        }
    }
    let mut state = AppState::with_all_paths(
        db_path_str,
        music_dir.to_str().unwrap().to_string(),
        playlist_dir.to_str().unwrap().to_string(),
    );
    state.disable_actual_mount = true;
    state_edit(&mut state);
    let server = MpdTestServer::start_with_state(state).await;
    let client = MpdTestClient::connect(server.port()).await;
    (server, client, tmp)
}

/// A directory block added at a position keeps its own order and lands
/// contiguously (the old per-item `move_item(start, pos + i)` loop moved the
/// previously-last queue items instead of the new ones).
#[tokio::test]
async fn directory_add_at_position_inserts_the_whole_block_in_order() {
    let (_server, mut client, _tmp) = setup_with_songs(
        &[
            "music/album/x.flac",
            "music/album/y.flac",
            "music/other/a.flac",
            "music/other/b.flac",
            "music/other/c.flac",
        ],
        |_| {},
    )
    .await;
    for song in ["a", "b", "c"] {
        assert_ok(
            &client
                .command(&format!("add \"music/other/{song}.flac\""))
                .await,
        );
    }

    assert_ok(&client.command("add \"music/album\" 1").await);

    let info = client.command("playlistinfo").await;
    assert_eq!(
        files(&info),
        vec![
            "music/other/a.flac",
            "music/album/x.flac",
            "music/album/y.flac",
            "music/other/b.flac",
            "music/other/c.flac",
        ],
        "{info}"
    );
}

/// The queue cap applies to a block add as a whole.
#[tokio::test]
async fn directory_add_respects_the_queue_cap() {
    let (_server, mut client, _tmp) = setup_with_songs(
        &["music/album/x.flac", "music/album/y.flac", "music/z.flac"],
        |state| state.max_playlist_length = 2,
    )
    .await;
    assert_ok(&client.command("add \"music/z.flac\"").await);

    let resp = client.command("add \"music/album\"").await;
    assert!(
        resp.starts_with("ACK [51@0]") && resp.contains("max size"),
        "{resp}"
    );
    let info = client.command("playlistinfo").await;
    assert_eq!(files(&info), vec!["music/z.flac"], "{info}");
}

/// A current song whose recorded position fell off the queue (a stale
/// status between a delete and the re-anchoring) must not underflow
/// `queue_len - current - 1`.
#[tokio::test]
async fn relative_position_with_a_stale_current_song_is_an_ack_not_a_panic() {
    let mut state = AppState::new();
    state.queue = Arc::new(RwLock::new(create_test_queue(2)));
    let mut status = StatusBuilder::new().build(2);
    status.current_song = Some(QueuePosition {
        position: 7,
        id: 99,
    });
    state.status = Arc::new(RwLock::new(status));
    let (_server, mut client) = setup_with_state(state).await;

    for cmd in [
        "addid \"http://example.com/a.mp3\" +0",
        "addid \"http://example.com/a.mp3\" -0",
        "move 0 +0",
    ] {
        let resp = client.command(cmd).await;
        assert!(
            resp.starts_with("ACK [55@0]") && resp.contains("No current song"),
            "{cmd}: {resp}"
        );
    }
    // The connection (and the server) is still alive.
    assert_ok(&client.command("ping").await);
}

/// `move FROM +N`: N is bounded like MPD's `ParseMoveDestination`
/// (`queue_len - count - current - 1`, with `current` shifted past the moved
/// range), reported as "Number too large".
#[tokio::test]
async fn move_relative_destination_is_bounded_like_mpd() {
    let mut state = AppState::new();
    state.queue = Arc::new(RwLock::new(create_test_queue(4)));
    // Song id 4 (position 3) is current.
    state.status = Arc::new(RwLock::new(
        StatusBuilder::new().current_position(3, 4).build(4),
    ));
    let (_server, mut client) = setup_with_state(state).await;

    let resp = client.command("move 0 +1").await;
    assert!(
        resp.starts_with("ACK [2@0]") && resp.contains("Number too large: 1"),
        "{resp}"
    );
    let resp = client.command("move 0 -4").await;
    assert!(resp.contains("Number too large: 4"), "{resp}");

    // The largest valid one: right after the current song, i.e. the end.
    assert_ok(&client.command("move 0 +0").await);
    let info = client.command("playlistinfo").await;
    assert_eq!(
        files(&info),
        vec![
            "/music/song1.mp3",
            "/music/song2.mp3",
            "/music/song3.mp3",
            "/music/song0.mp3"
        ],
        "{info}"
    );
}

#[tokio::test]
async fn delete_range_removes_exactly_the_range_and_renumbers() {
    let mut state = AppState::new();
    state.queue = Arc::new(RwLock::new(create_test_queue(6)));
    let (_server, mut client) = setup_with_state(state).await;

    assert_ok(&client.command("delete 1:4").await);

    let info = client.command("playlistinfo").await;
    assert_eq!(
        files(&info),
        vec!["/music/song0.mp3", "/music/song4.mp3", "/music/song5.mp3"],
        "{info}"
    );
    assert!(info.contains("Id: 6"), "{info}");
    let status = client.command("status").await;
    assert_eq!(get_field(&status, "playlistlength"), Some("3"));
}
