// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-connection behaviour: `idle` pending flags, command-list parse errors,
//! `password` without a configured password, `host_permissions` CIDR matching,
//! `tagtypes` masking, and partition fall-back after `delpartition`.

use rmpd_core::config::HostPermission;
use rmpd_core::event::Event;
use rmpd_core::state::PlayerState;
use rmpd_core::test_utils::make_test_song;
use rmpd_protocol::state::AppState;

#[path = "common/tcp_harness.rs"]
mod tcp_harness;
use tcp_harness::{MpdTestClient, MpdTestServer};

async fn connect(state: AppState) -> (MpdTestServer, MpdTestClient) {
    let server = MpdTestServer::start_with_state(state).await;
    let client = MpdTestClient::connect(server.port()).await;
    (server, client)
}

/// An event outside an `idle` call's filter must stay pending and be reported
/// by a later `idle` that does watch it, instead of being swallowed.
#[tokio::test]
async fn idle_keeps_events_outside_the_filter_pending() {
    let state = AppState::new();
    let bus = state.event_bus.clone();
    let (_server, mut client) = connect(state).await;

    client.send_raw("idle player\n").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Not watched by this call...
    bus.emit(Event::QueueChanged);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // ...this one is.
    bus.emit(Event::PlayerStateChanged(PlayerState::Play));
    assert_eq!(client.read_response().await, "changed: player\nOK\n");

    // The queue change that happened during the first idle is still owed.
    client.send_raw("idle playlist\n").await;
    assert_eq!(client.read_response().await, "changed: playlist\nOK\n");

    // And is reported only once.
    client.send_raw("idle playlist\nnoidle\n").await;
    assert_eq!(client.read_response().await, "OK\n");
}

/// Events emitted between commands are held for the next `idle`.
#[tokio::test]
async fn idle_reports_events_that_happened_between_commands() {
    let state = AppState::new();
    let bus = state.event_bus.clone();
    let (_server, mut client) = connect(state).await;

    assert_eq!(client.command("ping").await, "OK\n");
    bus.emit(Event::QueueChanged);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    client.send_raw("idle\n").await;
    assert_eq!(client.read_response().await, "changed: playlist\nOK\n");
}

/// MPD closes the connection when a client sends anything but `noidle` while
/// idle; the line must not be swallowed with an `OK`.
#[tokio::test]
async fn command_during_idle_closes_the_connection() {
    let (_server, mut client) = connect(AppState::new()).await;

    client.send_raw("idle\n").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    client.send_raw("ping\n").await;

    assert_eq!(client.read_line().await, "", "connection should be closed");
}

/// A line inside a command list that fails to tokenize is reported at its own
/// index when the list ends, after the earlier commands' output; nothing after
/// it runs and the stream stays in sync.
#[tokio::test]
async fn command_list_parse_error_is_reported_at_its_index() {
    let (_server, mut client) = connect(AppState::new()).await;

    client
        .send_raw("command_list_begin\nping\nadd \"unterminated\nping\ncommand_list_end\n")
        .await;
    let resp = client.read_response().await;
    assert!(
        resp.starts_with("ACK [") && resp.contains("@1]"),
        "expected an ACK at index 1, got {resp:?}"
    );
    assert_eq!(resp.matches("ACK").count(), 1, "{resp:?}");

    // No second reply for the commands after the bad line.
    assert_eq!(client.command("ping").await, "OK\n");
}

/// With no password configured, `password` must not lift a restricted
/// connection (default_permissions) to admin.
#[tokio::test]
async fn password_cannot_escalate_when_none_is_configured() {
    let mut state = AppState::new();
    state.default_permissions = Some(vec!["read".to_string()]);
    let (_server, mut client) = connect(state).await;

    let resp = client.command("password anything").await;
    assert!(resp.starts_with("ACK [3@0] {password}"), "{resp:?}");
    let resp = client.command("clear").await;
    assert!(
        resp.starts_with("ACK [4@0]"),
        "still no permission: {resp:?}"
    );
}

/// A `host_permissions` CIDR entry restricts matching peers.
#[tokio::test]
async fn host_permissions_cidr_entry_applies() {
    let mut state = AppState::new();
    state.password = Some("secret".to_string());
    state.host_permissions = vec![HostPermission {
        host: "127.0.0.0/8".to_string(),
        permissions: vec!["read".to_string()],
    }];
    let (_server, mut client) = connect(state).await;

    assert_eq!(client.command("status").await.lines().last(), Some("OK"));
    let resp = client.command("clear").await;
    assert!(resp.starts_with("ACK [4@0]"), "{resp:?}");
}

/// `tagtypes` masks tags in song responses.
#[tokio::test]
async fn tagtypes_mask_applies_to_song_responses() {
    let state = AppState::new();
    {
        let mut queue = state.queue.write().await;
        queue.add(make_test_song("a.flac", 1));
    }
    let (_server, mut client) = connect(state).await;

    let all = client.command("playlistinfo").await;
    assert!(all.contains("Title: Track 1\n") && all.contains("Artist: Test Artist\n"));

    assert_eq!(client.command("tagtypes clear").await, "OK\n");
    assert_eq!(client.command("tagtypes enable title").await, "OK\n");
    let masked = client.command("playlistinfo").await;
    assert!(masked.contains("Title: Track 1\n"), "{masked}");
    assert!(
        !masked.contains("Artist:") && !masked.contains("Album:"),
        "{masked}"
    );
    assert!(
        masked.contains("Time: 180\n") && masked.contains("Pos: 0\n"),
        "{masked}"
    );

    let resp = client.command("tagtypes enable nonsense").await;
    assert!(resp.starts_with("ACK [2@0] {tagtypes}"), "{resp:?}");
}

/// After `tagtypes enable`/`disable` the default set keeps every tag that is
/// on by default (it used to drop TitleSort, Mood, Conductor, ...).
#[tokio::test]
async fn tagtypes_default_set_is_complete_after_disable() {
    let (_server, mut client) = connect(AppState::new()).await;
    let before = client.command("tagtypes").await;
    assert_eq!(client.command("tagtypes disable Artist").await, "OK\n");
    let after = client.command("tagtypes").await;
    let expected = before.replace("tagtype: Artist\n", "");
    assert_eq!(after, expected);
    assert!(after.contains("tagtype: Conductor\n"));
}

/// A client whose partition is deleted by another connection falls back to
/// "default" instead of keeping a dangling name.
#[tokio::test]
async fn deleted_partition_clients_fall_back_to_default() {
    let (server, mut a) = connect(AppState::new()).await;
    let mut b = MpdTestClient::connect(server.port()).await;

    assert_eq!(a.command("newpartition room").await, "OK\n");
    assert_eq!(a.command("partition room").await, "OK\n");
    let status = a.command("status").await;
    assert_eq!(tcp_harness::get_field(&status, "partition"), Some("room"));

    assert_eq!(b.command("delpartition room").await, "OK\n");

    let status = a.command("status").await;
    assert_eq!(
        tcp_harness::get_field(&status, "partition"),
        Some("default")
    );
}
