// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Helpers shared by the HTTP-based sources (`jellyfin`, `podcast`, `radio`,
//! `somafm`, `soulseek`, `subsonic`): virtual-path encoding, URL query
//! encoding, `Song` construction, HTTP client construction, bounded body
//! reads and error mapping.
//!
//! Compiled only when at least one of those features is enabled.

#![allow(dead_code)]

use camino::Utf8PathBuf;
use rmpd_core::config::SourceConfig;
use rmpd_core::song::{Song, intern_tag_key};
use rmpd_plugin::source::{SourceError, SourceResult};
use std::time::Duration;

/// `User-Agent` sent by every HTTP source: `rmpd/<version>`.
pub const USER_AGENT: &str = concat!("rmpd/", env!("CARGO_PKG_VERSION"));

// ─── Virtual path segments ───────────────────────────────────────────────────

/// Percent-encode characters that would break the virtual path scheme
/// (`%` and `/`), so splitting on `/` always yields intact segments.
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            _ => out.push(c),
        }
    }
    out
}

/// Encode a server directory name as one virtual path segment: [`enc`], plus
/// the segments the library cannot store verbatim — an empty name becomes
/// `_`, and `.` / `..` are percent-escaped so they never act as path steps
/// (`dec` restores the dots).
pub fn folder_seg(name: &str) -> String {
    match name {
        "" => "_".to_owned(),
        "." => "%2E".to_owned(),
        ".." => "%2E%2E".to_owned(),
        _ => enc(name),
    }
}

/// Inverse of [`enc`] (decodes every valid `%XX` sequence; invalid sequences
/// are kept verbatim).
pub fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Split a source-relative browse directory into decoded, non-empty segments.
pub fn dir_segments(dir: &str) -> Vec<String> {
    dir.split('/').filter(|s| !s.is_empty()).map(dec).collect()
}

// ─── URL encoding ────────────────────────────────────────────────────────────

/// RFC 3986 percent-encoding of a query/path component (unreserved
/// characters are kept, everything else is `%XX` per UTF-8 byte).
pub fn urlenc(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() + 8);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

/// Join `key=value` pairs (values percent-encoded) with `&`.
pub fn query_string(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", urlenc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Strip trailing `/` and validate an `http(s)://` base URL.
pub fn normalize_base_url(raw: &str, what: &str) -> SourceResult<String> {
    let t = raw.trim().trim_end_matches('/');
    if !(t.starts_with("http://") || t.starts_with("https://")) {
        return Err(SourceError::Config(format!(
            "{what} `url` must start with http:// or https://"
        )));
    }
    Ok(t.to_owned())
}

// ─── Audio helpers ───────────────────────────────────────────────────────────

/// Pick a file extension known to `extract_remote_id` from a container /
/// codec string (may be a comma list such as `"mov,mp4,m4a,3gp"`).
pub fn known_ext(container: &str) -> Option<String> {
    container
        .split(|c: char| c == ',' || c == '|' || c.is_whitespace())
        .map(|p| p.trim().trim_start_matches('.').to_ascii_lowercase())
        .find(|p| crate::AUDIO_EXTENSIONS.contains(&p.as_str()))
}

/// Map a common audio MIME type to a known file extension.
pub fn mime_to_ext(mime: &str) -> Option<&'static str> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    Some(match base.as_str() {
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mpeg" | "audio/mp3" | "audio/mpeg3" | "audio/x-mpeg-3" => "mp3",
        "audio/ogg" | "application/ogg" | "audio/vorbis" => "ogg",
        "audio/opus" => "opus",
        "audio/aac" | "audio/aacp" | "audio/x-aac" => "aac",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => "wav",
        "audio/x-ape" | "audio/ape" | "audio/x-monkeys-audio" => "ape",
        "audio/x-wavpack" | "audio/wavpack" => "wv",
        "audio/x-ms-wma" => "wma",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        "audio/dsf" | "audio/x-dsf" => "dsf",
        _ => return None,
    })
}

/// The id of a mount-style path leaf: last `/` segment minus a known audio
/// extension. Mirrors `SourceRegistry`'s extraction.
pub fn leaf_id(path: &str) -> &str {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    if let Some((stem, ext)) = leaf.rsplit_once('.')
        && crate::AUDIO_EXTENSIONS
            .iter()
            .any(|e| e.eq_ignore_ascii_case(ext))
    {
        return stem;
    }
    leaf
}

// ─── Song construction ───────────────────────────────────────────────────────

/// Build a `Song` with a virtual `path`; empty tag values are dropped.
pub fn make_song(
    path: String,
    tags: Vec<(&str, String)>,
    duration: Option<Duration>,
    bitrate: Option<u32>,
) -> Song {
    Song {
        id: 0,
        path: Utf8PathBuf::from(path),
        duration,
        sample_rate: None,
        channels: None,
        bits_per_sample: None,
        bitrate,
        replay_gain_track_gain: None,
        replay_gain_track_peak: None,
        replay_gain_album_gain: None,
        replay_gain_album_peak: None,
        added_at: 0,
        last_modified: 0,
        range: None,
        tags: tags
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (intern_tag_key(k), v))
            .collect(),
    }
}

// ─── HTTP ────────────────────────────────────────────────────────────────────

/// Build the shared HTTP client (`User-Agent: rmpd/<version>`).
pub fn http_client(timeout: Duration, accept_invalid_certs: bool) -> SourceResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .danger_accept_invalid_certs(accept_invalid_certs)
        .build()
        .map_err(|e| SourceError::Config(format!("cannot build HTTP client: {e}")))
}

/// Map a transport error to `SourceError::Unreachable`, stripping the URL
/// (it may carry an `api_key` query parameter).
pub fn map_reqwest_err(e: reqwest::Error) -> SourceError {
    SourceError::Unreachable(e.without_url().to_string())
}

/// Map a non-success HTTP status to a `SourceError` (no URL, no body).
pub fn status_error(status: reqwest::StatusCode) -> SourceError {
    match status.as_u16() {
        401 | 403 => SourceError::Auth(format!("HTTP {status}")),
        404 => SourceError::NotFound(format!("HTTP {status}")),
        500..=599 => SourceError::Unreachable(format!("HTTP {status}")),
        _ => SourceError::Protocol(format!("HTTP {status}")),
    }
}

/// Largest JSON / XML / playlist body a source will buffer.
pub const MAX_BODY: usize = 16 << 20;
/// Largest cover-art image a source will buffer.
pub const MAX_IMAGE: usize = 8 << 20;

/// Send a request and return the response body (at most [`MAX_BODY`] bytes),
/// mapping failures to `SourceError`.
pub async fn send_bytes(req: reqwest::RequestBuilder) -> SourceResult<Vec<u8>> {
    send_bytes_capped(req, MAX_BODY).await
}

/// [`send_bytes`] with an explicit body-size cap.
pub async fn send_bytes_capped(req: reqwest::RequestBuilder, cap: usize) -> SourceResult<Vec<u8>> {
    let resp = req.send().await.map_err(map_reqwest_err)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(status_error(status));
    }
    read_capped(resp, cap).await
}

/// Read a response body chunk by chunk, failing as soon as it exceeds `cap`
/// (a declared `Content-Length` over the cap fails before any byte is read).
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> SourceResult<Vec<u8>> {
    let too_large = || SourceError::Protocol(format!("response body exceeds {cap} bytes"));
    let declared = resp.content_length();
    if declared.is_some_and(|l| l > cap as u64) {
        return Err(too_large());
    }
    let mut buf: Vec<u8> = Vec::with_capacity(declared.map_or(0, |l| l as usize).min(1 << 20));
    while let Some(chunk) = resp.chunk().await.map_err(map_reqwest_err)? {
        if buf.len() + chunk.len() > cap {
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

// ─── Remote-supplied URLs ────────────────────────────────────────────────────

/// `true` for an absolute `http://` / `https://` URL.
pub fn is_http_url(s: &str) -> bool {
    let has_prefix = |p: &str| {
        s.len() >= p.len() && s.is_char_boundary(p.len()) && s[..p.len()].eq_ignore_ascii_case(p)
    };
    has_prefix("http://") || has_prefix("https://")
}

/// Accept a stream URL that came from remote data (feed, directory API,
/// playlist) only when it is `http(s)://`: anything else would be opened by
/// the player as a local file or another input scheme.
pub fn require_http_url(url: String) -> SourceResult<String> {
    let url = url.trim().to_owned();
    if is_http_url(&url) {
        Ok(url)
    } else {
        Err(SourceError::Protocol(
            "stream URL is not http(s)".to_owned(),
        ))
    }
}

/// `true` for addresses that are not publicly routable: loopback,
/// unspecified, private, link-local, carrier-grade NAT, multicast, broadcast,
/// documentation, reserved/benchmarking, IPv6 unique-local, NAT64 and 6to4 ranges.
pub fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                // 192.0.0.0/24 IETF protocol assignments
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                // 198.18.0.0/15 benchmarking
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                // 240.0.0.0/4 reserved
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                // 64:ff9b::/96 NAT64 and 2002::/16 6to4 embed an IPv4 address
                // that would bypass the checks above.
                || (seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6].iter().all(|&x| x == 0))
                || seg[0] == 0x2002
        }
    }
}

/// Redirect hops [`fetch_public`] follows.
const MAX_REDIRECTS: usize = 4;

/// GET a URL that came from remote data (a feed's image, a directory
/// entry's favicon), refusing loopback / private / link-local targets.
///
/// Every hop (redirects are followed manually) is resolved here, checked, and
/// pinned to the checked addresses, so a hostname cannot change its answer
/// between the check and the connection. `trusted_host` (the host the
/// operator configured, e.g. a LAN-hosted feed) is exempt from the check.
/// The body is capped at `cap` bytes.
pub async fn fetch_public(
    url: &str,
    cap: usize,
    timeout: Duration,
    trusted_host: Option<&str>,
) -> SourceResult<Vec<u8>> {
    let mut url =
        reqwest::Url::parse(url).map_err(|_| SourceError::Protocol("invalid URL".to_owned()))?;
    for _ in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(SourceError::Protocol("URL is not http(s)".to_owned()));
        }
        let host = url
            .host_str()
            .ok_or_else(|| SourceError::Protocol("URL has no host".to_owned()))?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url.port_or_known_default().unwrap_or(80);
        let trusted = trusted_host.is_some_and(|t| t.eq_ignore_ascii_case(&host));
        let addrs: Vec<std::net::SocketAddr> = match host.parse::<std::net::IpAddr>() {
            Ok(ip) => vec![std::net::SocketAddr::new(ip, port)],
            Err(_) => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| SourceError::Unreachable(format!("cannot resolve host: {e}")))?
                .collect(),
        };
        if addrs.is_empty() {
            return Err(SourceError::Unreachable("host has no address".to_owned()));
        }
        if !trusted && addrs.iter().any(|a| is_non_public_ip(a.ip())) {
            return Err(SourceError::Protocol(
                "URL targets a non-public address".to_owned(),
            ));
        }
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if host.parse::<std::net::IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        let client = builder
            .build()
            .map_err(|e| SourceError::Config(format!("cannot build HTTP client: {e}")))?;
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(map_reqwest_err)?;
        let status = resp.status();
        if status.is_redirection() {
            let next = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| url.join(l).ok())
                .ok_or_else(|| SourceError::Protocol("bad redirect".to_owned()))?;
            url = next;
            continue;
        }
        if !status.is_success() {
            return Err(status_error(status));
        }
        return read_capped(resp, cap).await;
    }
    Err(SourceError::Protocol("too many redirects".to_owned()))
}

// ─── Settings ────────────────────────────────────────────────────────────────

/// Read a list-valued setting: a TOML array of strings, or a single string.
pub fn setting_list(cfg: &SourceConfig, key: &str) -> Vec<String> {
    match cfg.settings.get(key) {
        Some(toml::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(toml::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Vec::new()
            } else {
                vec![t.to_owned()]
            }
        }
        _ => Vec::new(),
    }
}

/// Read a boolean setting (`true`/`false`, case-insensitive).
pub fn setting_bool(cfg: &SourceConfig, key: &str, default: bool) -> bool {
    match cfg
        .setting_str(key)
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("true" | "yes" | "1") => true,
        Some("false" | "no" | "0") => false,
        _ => default,
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enc_dec_roundtrip() {
        let s = "AC/DC 100% live";
        let e = enc(s);
        assert_eq!(e, "AC%2FDC 100%25 live");
        assert_eq!(dec(&e), s);
        assert_eq!(dec("100%"), "100%");
        assert_eq!(dec("a%zzb"), "a%zzb");
    }

    #[test]
    fn dir_segments_decodes() {
        assert_eq!(
            dir_segments("countries/AC%2FDC/"),
            vec!["countries".to_owned(), "AC/DC".to_owned()]
        );
        assert!(dir_segments("").is_empty());
    }

    #[test]
    fn urlenc_escapes_reserved() {
        assert_eq!(urlenc("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(urlenc("Az09-_.~"), "Az09-_.~");
        assert_eq!(query_string(&[("q", "a b"), ("n", "1")]), "q=a%20b&n=1");
    }

    #[test]
    fn base_url_validation() {
        assert_eq!(
            normalize_base_url(" https://x.example/jf/ ", "jellyfin").unwrap(),
            "https://x.example/jf"
        );
        assert!(normalize_base_url("x.example", "jellyfin").is_err());
    }

    #[test]
    fn known_ext_from_container_list() {
        assert_eq!(known_ext("mov,mp4,m4a,3gp,3g2,mj2").as_deref(), Some("mp4"));
        assert_eq!(known_ext("FLAC").as_deref(), Some("flac"));
        assert_eq!(known_ext("matroska,webm"), None);
    }

    #[test]
    fn mime_and_leaf_id() {
        assert_eq!(mime_to_ext("audio/mpeg; charset=x"), Some("mp3"));
        assert_eq!(mime_to_ext("video/mp4"), None);
        assert_eq!(leaf_id("home/Artist/Album/abc123.flac"), "abc123");
        assert_eq!(leaf_id("home/Artist/Album/abc123"), "abc123");
    }

    #[test]
    fn make_song_drops_empty_tags() {
        let s = make_song(
            "m/a/b.mp3".to_owned(),
            vec![("title", "T".to_owned()), ("artist", String::new())],
            Some(Duration::from_secs(3)),
            Some(128),
        );
        assert_eq!(s.tags.len(), 1);
        assert_eq!(s.path.as_str(), "m/a/b.mp3");
        assert_eq!(s.bitrate, Some(128));
    }

    #[test]
    fn setting_list_forms() {
        let mut t = toml::Table::new();
        t.insert(
            "feeds".to_owned(),
            toml::Value::Array(vec![
                toml::Value::String(" http://a ".to_owned()),
                toml::Value::String(String::new()),
                toml::Value::String("http://b".to_owned()),
            ]),
        );
        t.insert("one".to_owned(), toml::Value::String("x.opml".to_owned()));
        t.insert("flag".to_owned(), toml::Value::Boolean(true));
        let cfg = SourceConfig {
            name: "n".to_owned(),
            source_type: "podcast".to_owned(),
            enabled: true,
            settings: t,
        };
        assert_eq!(setting_list(&cfg, "feeds"), vec!["http://a", "http://b"]);
        assert_eq!(setting_list(&cfg, "one"), vec!["x.opml"]);
        assert!(setting_list(&cfg, "none").is_empty());
        assert!(setting_bool(&cfg, "flag", false));
        assert!(!setting_bool(&cfg, "none", false));
    }

    /// Serve one canned HTTP response on a loopback port; returns its URL.
    fn serve_once(response: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(&response);
            }
        });
        format!("http://127.0.0.1:{port}/x")
    }

    #[tokio::test]
    async fn send_bytes_rejects_oversized_declared_length() {
        let mut resp =
            b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n".to_vec();
        resp.extend(vec![b'a'; 4096]);
        let url = serve_once(resp);
        let err = send_bytes_capped(reqwest::Client::new().get(url), 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, SourceError::Protocol(_)), "{err:?}");
    }

    #[tokio::test]
    async fn send_bytes_rejects_oversized_undeclared_body() {
        let mut resp = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        resp.extend(vec![b'a'; 4096]);
        let url = serve_once(resp);
        let err = send_bytes_capped(reqwest::Client::new().get(url), 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, SourceError::Protocol(_)), "{err:?}");
    }

    #[tokio::test]
    async fn send_bytes_returns_body_within_cap() {
        let url = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec(),
        );
        let body = send_bytes_capped(reqwest::Client::new().get(url), 1024)
            .await
            .unwrap();
        assert_eq!(body, b"abc");
    }

    #[test]
    fn http_url_check_is_scheme_strict() {
        assert!(is_http_url("http://a/b"));
        assert!(is_http_url("HTTPS://a/b"));
        assert!(!is_http_url("/home/u/x.flac"));
        assert!(!is_http_url("slsk://u/f"));
        assert!(!is_http_url("file:///etc/passwd"));
        assert!(!is_http_url("日本語日本語"));
        assert!(require_http_url(" https://a/b ".to_owned()).is_ok());
        assert!(require_http_url("/dev/zero".to_owned()).is_err());
    }

    #[test]
    fn non_public_addresses_are_detected() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn fetch_public_refuses_private_targets() {
        let t = Duration::from_secs(2);
        for url in [
            "http://127.0.0.1:1/x",
            "http://[::1]:1/x",
            "http://169.254.169.254/latest",
            "http://localhost:1/x",
            "ftp://example.com/x",
        ] {
            let err = fetch_public(url, 1024, t, None).await.unwrap_err();
            assert!(matches!(err, SourceError::Protocol(_)), "{url}: {err:?}");
        }
    }

    #[tokio::test]
    async fn fetch_public_trusted_host_may_be_private() {
        let url = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec(),
        );
        let body = fetch_public(&url, 1024, Duration::from_secs(5), Some("127.0.0.1"))
            .await
            .unwrap();
        assert_eq!(body, b"abc");
    }
}
