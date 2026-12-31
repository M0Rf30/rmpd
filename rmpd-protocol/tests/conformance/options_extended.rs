// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Extended options conformance tests.
//! Tests mixrampdb and mixrampdelay set and status reflection.

use crate::tcp_harness::*;

#[tokio::test]
async fn mixrampdb_set() {
    let (_server, mut client) = setup().await;
    let resp = client.command("mixrampdb -10").await;
    assert_ok(&resp);
}

#[tokio::test]
async fn mixrampdb_reflected_in_status() {
    let (_server, mut client) = setup().await;
    client.command("mixrampdb -10").await;

    let status = client.command("status").await;
    assert_eq!(
        get_field(&status, "mixrampdb"),
        Some("-10"),
        "mixrampdb should be reflected in status"
    );
}

#[tokio::test]
async fn mixrampdelay_set() {
    let (_server, mut client) = setup().await;
    let resp = client.command("mixrampdelay 2").await;
    assert_ok(&resp);
}

#[tokio::test]
async fn mixrampdelay_reflected_in_status() {
    let (_server, mut client) = setup().await;
    client.command("mixrampdelay 2").await;

    let status = client.command("status").await;
    assert_eq!(
        get_field(&status, "mixrampdelay"),
        Some("2"),
        "mixrampdelay should be reflected in status"
    );
}

#[tokio::test]
async fn numbers_must_be_finite_and_in_range() {
    let (_server, mut client) = setup().await;
    for (command, message) in [
        ("mixrampdb nan", "Float expected: nan"),
        ("mixrampdb -inf", "Float expected: -inf"),
        ("mixrampdb 1e39", "Number out of range: 1e39"),
        ("mixrampdelay inf", "Float expected: inf"),
        ("seek 0 nan", "Float expected: nan"),
        ("seek 0 -1", "Negative value not allowed: -1"),
        ("seekid 1 4294968", "Number too large: 4294968"),
        ("seekcur inf", "Float expected: inf"),
        ("seekcur +1e30", "Number out of range: +1e30"),
        ("seekcur 3000000", "Number out of range: 3000000"),
        ("rangeid 1 0:inf", "Bad range"),
        ("rangeid 1 +5:", "Bad range"),
        ("rangeid 1 nan:", "Bad range"),
    ] {
        let resp = client.command(command).await;
        assert!(
            resp.starts_with("ACK [2@0]") && resp.contains(message),
            "{command}: {resp}"
        );
    }
}

#[tokio::test]
async fn mixrampdelay_nan_disables_mixramp() {
    let (_server, mut client) = setup().await;
    assert_ok(&client.command("mixrampdelay 2").await);
    assert!(client.command("status").await.contains("mixrampdelay: 2"));
    assert_ok(&client.command("mixrampdelay nan").await);
    assert!(!client.command("status").await.contains("mixrampdelay"));
}
