// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Playlist-format SPI: [`PlaylistParser`] plus the compile-time
//! [`PLAYLIST_PLUGINS`] registry (M3U/extended M3U, PLS, XSPF, ASX).
//!
//! Parsers are pure functions over text: no I/O, no URI resolution against
//! `base_uri` unless a format requires it (the built-in parsers return
//! entries exactly as written, apart from stripping `file://` prefixes).

use std::time::Duration;

/// One entry of a parsed playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistEntry {
    /// Location as written in the playlist (`file://` prefix already removed).
    pub uri: String,
    /// Display title, when the format carries one.
    pub title: Option<String>,
    /// Duration, when the format carries a known (positive) one.
    pub duration: Option<Duration>,
}

impl PlaylistEntry {
    /// Entry with a location only.
    #[must_use]
    pub fn bare(uri: String) -> Self {
        Self {
            uri,
            title: None,
            duration: None,
        }
    }
}

/// A playlist format implementation.
pub trait PlaylistParser: Send + Sync {
    /// Registry name, e.g. `"m3u"`.
    fn name(&self) -> &'static str;
    /// Lowercase file suffixes without the dot, e.g. `["m3u", "m3u8"]`.
    fn suffixes(&self) -> &'static [&'static str];
    /// Lowercase MIME types, e.g. `["audio/x-mpegurl"]`.
    fn mime_types(&self) -> &'static [&'static str];
    /// Parse `content`. `base_uri` is the URI/path the playlist was fetched
    /// from (informational; may be empty). Malformed input yields fewer
    /// entries, never an error.
    fn parse(&self, base_uri: &str, content: &str) -> Vec<PlaylistEntry>;
}

/// All compiled-in playlist parsers, in lookup priority order.
pub static PLAYLIST_PLUGINS: &[&dyn PlaylistParser] =
    &[&M3uParser, &PlsParser, &XspfParser, &AsxParser];

/// Find a parser by file suffix (case-insensitive, leading `.` optional).
#[must_use]
pub fn parser_for_suffix(suffix: &str) -> Option<&'static dyn PlaylistParser> {
    let s = suffix.trim_start_matches('.').to_ascii_lowercase();
    PLAYLIST_PLUGINS
        .iter()
        .copied()
        .find(|p| p.suffixes().contains(&s.as_str()))
}

/// Find a parser by MIME type (case-insensitive, `; params` ignored).
#[must_use]
pub fn parser_for_mime(mime: &str) -> Option<&'static dyn PlaylistParser> {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    PLAYLIST_PLUGINS
        .iter()
        .copied()
        .find(|p| p.mime_types().contains(&m.as_str()))
}

/// Find a parser by registry name.
#[must_use]
pub fn parser_by_name(name: &str) -> Option<&'static dyn PlaylistParser> {
    PLAYLIST_PLUGINS.iter().copied().find(|p| p.name() == name)
}

/// Strip `file://localhost`, `file:///` and `file://` prefixes.
fn strip_file_uri_prefix(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("file://localhost") {
        rest.to_string()
    } else if let Some(rest) = value.strip_prefix("file:///") {
        format!("/{rest}")
    } else if let Some(rest) = value.strip_prefix("file://") {
        rest.to_string()
    } else {
        value.to_string()
    }
}

// ─── M3U / extended M3U ──────────────────────────────────────────────────────

/// Plain and extended M3U. `#EXTINF` metadata is attached only when the first
/// line is exactly `#EXTM3U` (mirrors MPD's `ExtM3uPlaylistPlugin`). A
/// leading byte order mark is skipped.
pub struct M3uParser;

/// Parse the payload of an `#EXTINF:` line: `<duration>[ <attributes>],<title>`,
/// where quoted attribute values may contain commas. Returns
/// `(title, duration)`; `None` when malformed or when the line carries no
/// information. A duration <= 0 means "unknown".
fn extm3u_parse_tag(line: &str) -> Option<(Option<String>, Option<Duration>)> {
    let mut quoted = false;
    let comma = line.find(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    })?;
    let secs: f64 = line[..comma].split_whitespace().next()?.parse().ok()?;
    let duration = Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|d| !d.is_zero());
    let title = line[comma + 1..].trim_start();
    let title = (!title.is_empty()).then(|| title.to_string());
    if title.is_none() && duration.is_none() {
        return None;
    }
    Some((title, duration))
}

impl PlaylistParser for M3uParser {
    fn name(&self) -> &'static str {
        "m3u"
    }

    fn suffixes(&self) -> &'static [&'static str] {
        &["m3u", "m3u8"]
    }

    fn mime_types(&self) -> &'static [&'static str] {
        &[
            "audio/x-mpegurl",
            "audio/mpegurl",
            "application/x-mpegurl",
            "application/vnd.apple.mpegurl",
        ]
    }

    fn parse(&self, _base_uri: &str, content: &str) -> Vec<PlaylistEntry> {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut lines = content.lines().peekable();
        let extended = lines.peek().is_some_and(|l| l.trim_end() == "#EXTM3U");
        let mut out = Vec::new();
        let mut pending: Option<(Option<String>, Option<Duration>)> = None;
        for line in lines {
            if extended && let Some(rest) = line.strip_prefix("#EXTINF:") {
                pending = extm3u_parse_tag(rest);
                continue;
            }
            if line.trim_start().starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let mut entry = PlaylistEntry::bare(line.to_string());
            if let Some((title, duration)) = pending.take() {
                entry.title = title;
                entry.duration = duration;
            }
            out.push(entry);
        }
        out
    }
}

// ─── PLS ─────────────────────────────────────────────────────────────────────

/// Winamp/Shoutcast `.pls` (`FileN=` lines).
pub struct PlsParser;

impl PlaylistParser for PlsParser {
    fn name(&self) -> &'static str {
        "pls"
    }

    fn suffixes(&self) -> &'static [&'static str] {
        &["pls"]
    }

    fn mime_types(&self) -> &'static [&'static str] {
        &["audio/x-scpls", "application/pls+xml"]
    }

    fn parse(&self, _base_uri: &str, content: &str) -> Vec<PlaylistEntry> {
        let mut out = Vec::new();
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some((key, value)) = trimmed.split_once('=')
                && key
                    .trim()
                    .as_bytes()
                    .get(..4)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file"))
            {
                out.push(PlaylistEntry::bare(strip_file_uri_prefix(value.trim())));
            }
        }
        out
    }
}

// ─── XSPF ────────────────────────────────────────────────────────────────────

/// XSPF (`<location>` elements; falls back to `<file>`).
pub struct XspfParser;

/// Decode the five predefined XML entities and numeric character references
/// in a single pass; unknown or malformed references are kept verbatim.
fn decode_xml_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..].find(';').filter(|&n| n <= 10).and_then(|n| {
            let name = &rest[1..=n];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|num| {
                    let code = match num.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => num.parse().ok(),
                    };
                    code.and_then(char::from_u32)
                }),
            };
            ch.map(|c| (c, n + 2))
        });
        if let Some((c, len)) = decoded {
            out.push(c);
            rest = &rest[len..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn extract_xml_tag_content(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut results = Vec::new();
    let mut remaining = xml;
    while let Some(start) = remaining.find(&open) {
        let after_open = &remaining[start + open.len()..];
        if let Some(end) = after_open.find(&close) {
            results.push(after_open[..end].trim().to_string());
            remaining = &after_open[end + close.len()..];
        } else {
            break;
        }
    }
    results
}

impl PlaylistParser for XspfParser {
    fn name(&self) -> &'static str {
        "xspf"
    }

    fn suffixes(&self) -> &'static [&'static str] {
        &["xspf"]
    }

    fn mime_types(&self) -> &'static [&'static str] {
        &["application/xspf+xml"]
    }

    fn parse(&self, _base_uri: &str, content: &str) -> Vec<PlaylistEntry> {
        let mut paths = extract_xml_tag_content(content, "location");
        if paths.is_empty() {
            paths = extract_xml_tag_content(content, "file");
        }
        paths
            .into_iter()
            .map(|p| {
                PlaylistEntry::bare(strip_file_uri_prefix(decode_xml_entities(p.trim()).trim()))
            })
            .collect()
    }
}

// ─── ASX ─────────────────────────────────────────────────────────────────────

/// Windows Media `.asx` (`<REF HREF="..."/>`, case-insensitive).
pub struct AsxParser;

impl PlaylistParser for AsxParser {
    fn name(&self) -> &'static str {
        "asx"
    }

    fn suffixes(&self) -> &'static [&'static str] {
        &["asx"]
    }

    fn mime_types(&self) -> &'static [&'static str] {
        &["video/x-ms-asf", "audio/x-ms-asx", "video/x-ms-asx"]
    }

    fn parse(&self, _base_uri: &str, content: &str) -> Vec<PlaylistEntry> {
        let mut out = Vec::new();
        // ASCII lowercasing keeps every byte offset, so positions found in
        // `lower` index `content` directly; one pass keeps parsing linear
        // however many `<ref` tags a hostile playlist carries.
        let lower = content.to_ascii_lowercase();
        let mut from = 0;
        while let Some(rel) = lower[from..].find("<ref ") {
            let pos = from + rel;
            // A tag runs to the next `<`; its `href` must be inside it.
            let tag_end = lower[pos + 1..]
                .find('<')
                .map_or(lower.len(), |i| pos + 1 + i);
            from = tag_end;
            let Some(href_pos) = lower[pos..tag_end].find("href=") else {
                continue;
            };
            let after_href = &content[pos + href_pos + 5..tag_end];
            let trimmed = after_href.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let (quote, rest) = if let Some(s) = trimmed.strip_prefix('"') {
                ('"', s)
            } else if let Some(s) = trimmed.strip_prefix('\'') {
                ('\'', s)
            } else {
                continue;
            };
            if let Some(end) = rest.find(quote) {
                out.push(PlaylistEntry::bare(strip_file_uri_prefix(
                    &decode_xml_entities(&rest[..end]),
                )));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_by_suffix_and_mime() {
        assert_eq!(parser_for_suffix(".M3U8").unwrap().name(), "m3u");
        assert_eq!(parser_for_suffix("pls").unwrap().name(), "pls");
        assert!(parser_for_suffix("txt").is_none());
        assert_eq!(
            parser_for_mime("Audio/X-MpegURL; charset=utf-8")
                .unwrap()
                .name(),
            "m3u"
        );
        assert_eq!(
            parser_for_mime("application/xspf+xml").unwrap().name(),
            "xspf"
        );
        assert!(parser_for_mime("text/html").is_none());
    }

    #[test]
    fn m3u_plain_has_no_metadata() {
        let e = M3uParser.parse("", "# c\n\na.mp3\n#EXTINF:1,x\nb.mp3\n");
        assert_eq!(e.len(), 2);
        assert!(e.iter().all(|x| x.title.is_none() && x.duration.is_none()));
    }

    #[test]
    fn m3u_extended_metadata() {
        let e = M3uParser.parse(
            "",
            "#EXTM3U\n#EXTINF:123,Artist - Title\nhttp://x/a\n#EXTINF:-1,Live\nhttp://x/b\n#EXTINF:5,\nc\n#EXTINF:9,orphan\n",
        );
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].title.as_deref(), Some("Artist - Title"));
        assert_eq!(e[0].duration, Some(Duration::from_secs(123)));
        assert_eq!(e[1].duration, None);
        assert_eq!(e[1].title.as_deref(), Some("Live"));
        assert_eq!(e[2].title, None);
        assert_eq!(e[2].duration, Some(Duration::from_secs(5)));
    }

    #[test]
    fn m3u_extinf_with_attributes_or_a_fraction() {
        let parse = |tag: &str| {
            let e = M3uParser.parse("", &format!("#EXTM3U\n#EXTINF:{tag}\na.mp3\n"));
            assert_eq!(e.len(), 1);
            (e[0].title.clone(), e[0].duration)
        };
        let title = Some("Station, Live".to_string());
        assert_eq!(
            parse("-1 tvg-id=\"x\",Station, Live"),
            (title.clone(), None)
        );
        assert_eq!(
            parse("60 group-title=\"a, b\" tvg-id=\"x\",Station, Live"),
            (title.clone(), Some(Duration::from_secs(60)))
        );
        assert_eq!(
            parse("215.5,Station, Live"),
            (title, Some(Duration::from_millis(215_500)))
        );
        for tag in ["x,Title", ",Title", "5", "-1 tvg-id=\"x,Title"] {
            assert_eq!(parse(tag), (None, None), "{tag}");
        }
    }

    #[test]
    fn m3u_byte_order_mark_is_skipped() {
        let e = M3uParser.parse("", "\u{feff}#EXTM3U\n#EXTINF:5,Title\na.mp3\n");
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].uri, "a.mp3");
        assert_eq!(e[0].title.as_deref(), Some("Title"));
        assert_eq!(e[0].duration, Some(Duration::from_secs(5)));

        let plain = M3uParser.parse("", "\u{feff}a.mp3\n");
        assert_eq!(plain[0].uri, "a.mp3");
    }

    #[test]
    fn pls_and_file_prefix() {
        let e = PlsParser.parse(
            "",
            "[playlist]\nFile1=file:///music/a.mp3\nTitle1=x\nfile2=http://h/s\n",
        );
        let uris: Vec<_> = e.iter().map(|x| x.uri.as_str()).collect();
        assert_eq!(uris, ["/music/a.mp3", "http://h/s"]);
    }

    #[test]
    fn pls_non_ascii_key_does_not_panic() {
        // Byte 4 of each key falls inside a multibyte character.
        let e = PlsParser.parse(
            "",
            "ab\u{20ac}=x\n\u{65e5}\u{672c}=y\nfil\u{e9}1=z\nFile1=http://h/s\n",
        );
        let uris: Vec<_> = e.iter().map(|x| x.uri.as_str()).collect();
        assert_eq!(uris, ["http://h/s"]);
    }

    #[test]
    fn xspf_location_then_file_fallback() {
        let e = XspfParser.parse("", "<track><location> http://h/a </location></track>");
        assert_eq!(e[0].uri, "http://h/a");
        let e = XspfParser.parse("", "<file>/m/a.mp3</file>");
        assert_eq!(e[0].uri, "/m/a.mp3");
    }

    #[test]
    fn asx_refs() {
        let e = AsxParser.parse(
            "",
            r#"<ASX><ENTRY><REF HREF="http://h/a"/></ENTRY><ref href='b.mp3'/></ASX>"#,
        );
        let uris: Vec<_> = e.iter().map(|x| x.uri.as_str()).collect();
        assert_eq!(uris, ["http://h/a", "b.mp3"]);
    }

    #[test]
    fn asx_ref_without_href_does_not_borrow_the_next_ones() {
        let e = AsxParser.parse("", r#"<ref title="x"/><ref href="http://h/a"/>"#);
        let uris: Vec<_> = e.iter().map(|x| x.uri.as_str()).collect();
        assert_eq!(uris, ["http://h/a"]);
    }

    #[test]
    fn asx_many_refs_parse_in_linear_time() {
        let content = r#"<ref href="http://h/a"/>"#.repeat(100_000);
        let start = std::time::Instant::now();
        let e = AsxParser.parse("", &content);
        assert_eq!(e.len(), 100_000);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn xml_entities_decoded() {
        assert_eq!(
            decode_xml_entities(
                "a&amp;b &lt;&gt;&quot;&apos; &#65;&#x42; &amp;amp; &bogus; &#xZZ; &"
            ),
            "a&b <>\"' AB &amp; &bogus; &#xZZ; &"
        );
        let e = XspfParser.parse("", "<location>http://h/s?sid=1&amp;type=mp3</location>");
        assert_eq!(e[0].uri, "http://h/s?sid=1&type=mp3");
        let e = AsxParser.parse("", r#"<REF HREF="http://h/s?sid=1&amp;type=mp3"/>"#);
        assert_eq!(e[0].uri, "http://h/s?sid=1&type=mp3");
    }
}
