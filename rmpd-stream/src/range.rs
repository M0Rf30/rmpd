// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Seekable HTTP input: playcore's [`RangeReader`] over a blocking reqwest client.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use playcore::range::{FetchError, Fetched, Options, RangeFetch, RangeReader};
use playcore::source::ReadSeekSource;
use reqwest::header::{ACCEPT_RANGES, CONTENT_RANGE, CONTENT_TYPE, HeaderName, RANGE};
use symphonia::core::io::MediaSource;

/// How much is buffered before the decoder starts, and how long that may take.
const PREBUFFER_BYTES: u64 = 256 * 1024;
const PREBUFFER_WAIT: Duration = Duration::from_secs(10);

/// The transport of a [`RangeReader`].
pub(crate) struct ReqwestFetch(pub reqwest::blocking::Client);

fn header(response: &reqwest::blocking::Response, name: HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

impl RangeFetch for ReqwestFetch {
    fn get(&self, url: &str, offset: u64) -> Result<Fetched, FetchError> {
        let mut request = self.0.get(url);
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let response = request.send().map_err(|e| {
            let kind = if e.is_timeout() {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::Other
            };
            // The URL may carry credentials.
            FetchError::new(kind, format!("HTTP request failed: {}", e.without_url()))
        })?;
        Ok(Fetched {
            status: response.status().as_u16(),
            accept_ranges: header(&response, ACCEPT_RANGES),
            content_range: header(&response, CONTENT_RANGE),
            content_length: response.content_length(),
            content_type: header(&response, CONTENT_TYPE),
            body: Box::new(response),
        })
    }
}

/// Opens `url` as a seekable, read-ahead source. Returns it with the response's
/// `Content-Type`.
///
/// # Errors
/// The request failed or the server answered with an error status.
pub(crate) fn open_seekable(
    url: &str,
    client: reqwest::blocking::Client,
    progressive: bool,
) -> io::Result<(Box<dyn MediaSource>, Option<String>)> {
    let reader = RangeReader::open(
        url.to_owned(),
        Arc::new(ReqwestFetch(client)),
        Arc::new(AtomicBool::new(false)),
        Options { progressive },
    )
    .map_err(io::Error::other)?;
    reader.prebuffer(PREBUFFER_BYTES, PREBUFFER_WAIT);
    let length = reader.probe_length();
    let content_type = reader.content_type();
    Ok((Box::new(ReadSeekSource::new(reader, length)), content_type))
}
