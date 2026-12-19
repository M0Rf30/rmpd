// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `slsk://user/path` input: a file of a Soulseek peer, streamed through an orfd daemon.
//!
//! The URI names the peer and the peer-side path of the file (`slsk://alice/Music\Album\01.flac`,
//! optionally `?size=N`, which saves the daemon a browse of the peer). Opening asks the daemon
//! (`[stream.soulseek]`) for a stream, which serves the file with HTTP `Range` support while
//! it is still being fetched from the peer, and plays that URL as a seekable input.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use orf_api::v1::{API_PREFIX, StreamInfo, StreamRequest};

use crate::http::extension_hint_for;
use crate::input::{InputPlugin, OpenContext, OpenedInput};
use crate::range::open_seekable;
use crate::settings;

/// A seek past what has arrived waits for the peer: the read timeout is long.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Input plugin for `slsk://` URIs.
pub struct SlskInput;

impl InputPlugin for SlskInput {
    fn name(&self) -> &'static str {
        "slsk"
    }

    fn schemes(&self) -> &'static [&'static str] {
        &["slsk"]
    }

    fn open(&self, uri: &str, ctx: &OpenContext) -> io::Result<OpenedInput> {
        let cfg = settings::current();
        let daemon = cfg.soulseek.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "slsk:// needs `[stream.soulseek]` (the orfd URL) in the configuration",
            )
        })?;
        let (user, path, size) = parse_uri(uri).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a slsk:// URI is slsk://user/path",
            )
        })?;
        let base = daemon.url.trim_end_matches('/');
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(READ_TIMEOUT)
            .user_agent("rmpd")
            .build()
            .map_err(crate::to_io)?;

        let request = StreamRequest {
            user,
            path: path.clone(),
            size,
            free_slot: false,
            next: Vec::new(),
        };
        let mut call = client
            .post(format!("{base}{API_PREFIX}/streams"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&request).map_err(io::Error::other)?);
        if let Some(key) = daemon.api_key.as_deref().filter(|k| !k.is_empty()) {
            call = call.header("X-API-Key", key);
        }
        let response = call
            .send()
            .map_err(crate::to_io)?
            .error_for_status()
            .map_err(crate::to_io)?;
        let info: StreamInfo = serde_json::from_slice(&response.bytes().map_err(crate::to_io)?)
            .map_err(io::Error::other)?;

        let (source, content_type) = open_seekable(
            &format!("{base}{}", info.url),
            client,
            info.progressive,
            Arc::clone(&ctx.stop),
        )?;
        Ok(OpenedInput {
            source,
            title: None,
            extension_hint: extension_hint_for(suffix_of(&path), content_type.as_deref()),
            // Not the stream URL: it names the daemon and the stream.
            uri: uri.to_owned(),
        })
    }
}

/// The extension of a peer-side path (either separator).
fn suffix_of(path: &str) -> Option<&str> {
    let name = path.rsplit(['\\', '/']).next()?;
    let (_, ext) = name.rsplit_once('.')?;
    (!ext.is_empty()).then_some(ext)
}

/// `slsk://user/path[?size=N]` as the peer, the peer-side path and the size.
fn parse_uri(uri: &str) -> Option<(String, String, Option<u64>)> {
    let rest = uri.strip_prefix("slsk://")?;
    let (user, rest) = rest.split_once('/')?;
    let (path, size) = match rest.rsplit_once("?size=") {
        Some((path, size)) => (path, size.parse().ok()),
        None => (rest, None),
    };
    (!user.is_empty() && !path.is_empty()).then(|| (user.to_owned(), path.to_owned(), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_names_the_peer_the_path_and_the_size() {
        assert_eq!(
            parse_uri("slsk://alice/Music\\Album\\01 - Intro.flac?size=42"),
            Some((
                "alice".into(),
                "Music\\Album\\01 - Intro.flac".into(),
                Some(42)
            ))
        );
        assert_eq!(
            parse_uri("slsk://alice/a/b.mp3"),
            Some(("alice".into(), "a/b.mp3".into(), None))
        );
        assert_eq!(parse_uri("slsk://alice"), None);
        assert_eq!(parse_uri("slsk:///a.flac"), None);
        assert_eq!(parse_uri("http://alice/a.flac"), None);
    }

    #[test]
    fn without_a_daemon_the_uri_is_unsupported() {
        let error = SlskInput
            .open("slsk://alice/a.flac", &OpenContext::default())
            .err()
            .expect("no [stream.soulseek]");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
}
