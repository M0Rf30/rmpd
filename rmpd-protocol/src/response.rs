// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use rmpd_core::song::Song;
use rmpd_core::state::PlayerStatus;
use std::fmt::Write as FmtWrite;

/// Database statistics
pub struct Stats {
    pub artists: u32,
    pub albums: u32,
    pub songs: u32,
    pub uptime: u64,
    pub db_playtime: u64,
    pub db_update: i64,
    pub playtime: u64,
}

/// Response type that can be either text or binary
#[derive(Debug)]
pub enum Response {
    Text(String),
    Binary(Vec<u8>),
}

impl Response {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Response::Text(s) => s.as_bytes(),
            Response::Binary(b) => b.as_slice(),
        }
    }
}

impl From<String> for Response {
    fn from(s: String) -> Self {
        Response::Text(s)
    }
}

impl From<Vec<u8>> for Response {
    fn from(b: Vec<u8>) -> Self {
        Response::Binary(b)
    }
}

#[derive(Debug)]
pub struct ResponseBuilder {
    buffer: String,
    binary_data: Option<Vec<u8>>,
}

/// Render an audio format the way MPD's `ToString(AudioFormat)` does
/// (`src/pcm/AudioFormat.cxx`): `rate:bits:channels`, with `f` for the float
/// sample format (`bits == 0` sentinel), and `dsdN:channels` for DSD sources.
///
/// DSD sources are stored with `bits == 1` and the 1-bit-per-sample rate
/// (e.g. 2 822 400 for DSD64). MPD's own DSD sample rate is that divided by 8
/// (bytes per second), and it prints `dsd{rate * 8 / 44100}` whenever that
/// rate is a multiple of 44100, else `{rate}:dsd:channels` with the byte rate.
pub(crate) fn format_audio_format(sample_rate: u32, bits: u16, channels: u8) -> String {
    if bits == 1 && sample_rate.is_multiple_of(8) {
        let mpd_rate = u64::from(sample_rate / 8);
        if mpd_rate > 0 && mpd_rate.is_multiple_of(44100) {
            return format!("dsd{}:{}", mpd_rate * 8 / 44100, channels);
        }
        return format!("{mpd_rate}:dsd:{channels}");
    }
    if bits == 0 {
        format!("{sample_rate}:f:{channels}")
    } else {
        format!("{sample_rate}:{bits}:{channels}")
    }
}

impl ResponseBuilder {
    pub fn new() -> Self {
        Self {
            buffer: String::with_capacity(4096),
            binary_data: None,
        }
    }

    /// Clear the buffer for reuse without deallocating.
    /// Useful for reusing the builder across multiple responses.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.binary_data = None;
    }

    pub fn ok(mut self) -> String {
        // If we have binary data, we need to handle it differently
        // For now, just append OK (binary handling will need special treatment)
        self.buffer.push_str("OK\n");
        self.buffer
    }

    pub fn binary_field(&mut self, key: &str, data: &[u8]) -> &mut Self {
        // Store binary data for later
        // The actual binary response format is: "binary: <length>\n<data>OK\n"
        writeln!(self.buffer, "{}: {}", key, data.len())
            .expect("writing to String buffer cannot fail");
        self.binary_data = Some(data.to_vec());
        self
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut result = self.buffer.into_bytes();
        if let Some(binary) = self.binary_data {
            result.extend_from_slice(&binary);
        }
        // Don't add extra newline here - it's handled by ok() or caller
        result
    }

    pub fn to_binary_response(self) -> Vec<u8> {
        let mut result = self.buffer.into_bytes();
        if let Some(binary) = self.binary_data {
            result.extend_from_slice(&binary);
        }
        result.extend_from_slice(b"\nOK\n");
        result
    }

    pub fn error(code: i32, command_list_num: i32, command: &str, message: &str) -> String {
        format!("ACK [{code}@{command_list_num}] {{{command}}} {message}\n")
    }

    pub fn field(&mut self, key: &str, value: impl std::fmt::Display) -> &mut Self {
        let value = value.to_string();
        if value.bytes().any(|b| b < 0x20) {
            // Strip control characters (newline, carriage return, NUL, ...)
            // so a crafted tag/filename/ICY title can't inject a fake
            // protocol line (matches MPD's FixTagString behavior).
            let sanitized: String = value
                .chars()
                .map(|c| if (c as u32) < 0x20 { ' ' } else { c })
                .collect();
            writeln!(self.buffer, "{key}: {sanitized}")
                .expect("writing to String buffer cannot fail");
        } else {
            writeln!(self.buffer, "{key}: {value}").expect("writing to String buffer cannot fail");
        }
        self
    }

    pub fn optional_field<T: std::fmt::Display>(
        &mut self,
        key: &str,
        value: Option<T>,
    ) -> &mut Self {
        if let Some(val) = value {
            self.field(key, val);
        }
        self
    }

    /// Add an optional string field, skipping None and empty strings.
    /// MPD omits tags entirely when their value is empty.
    pub fn optional_str_field(&mut self, key: &str, value: Option<&String>) -> &mut Self {
        if let Some(val) = value
            && !val.is_empty()
        {
            self.field(key, val);
        }
        self
    }

    /// Add a blank line to separate entities in the response
    pub fn blank_line(&mut self) -> &mut Self {
        self.buffer.push('\n');
        self
    }

    pub fn status(
        &mut self,
        status: &PlayerStatus,
        partition: &str,
        last_loaded_playlist: &str,
    ) -> &mut Self {
        self.status_with_volume(status, partition, last_loaded_playlist, true)
    }

    /// Like [`Self::status`], but `show_volume = false` omits the `volume`
    /// field (MPD does so when no mixer can report a volume).
    pub fn status_with_volume(
        &mut self,
        status: &PlayerStatus,
        partition: &str,
        last_loaded_playlist: &str,
        show_volume: bool,
    ) -> &mut Self {
        if show_volume {
            self.field("volume", status.volume);
        }
        self.field("repeat", if status.repeat { 1 } else { 0 });
        self.field("random", if status.random { 1 } else { 0 });

        let single_val = match status.single {
            rmpd_core::state::SingleMode::Off => "0",
            rmpd_core::state::SingleMode::On => "1",
            rmpd_core::state::SingleMode::Oneshot => "oneshot",
        };
        self.field("single", single_val);

        let consume_val = match status.consume {
            rmpd_core::state::ConsumeMode::Off => "0",
            rmpd_core::state::ConsumeMode::On => "1",
            rmpd_core::state::ConsumeMode::Oneshot => "oneshot",
        };
        self.field("consume", consume_val);

        self.field("partition", partition);

        self.field("playlist", status.playlist_version);
        self.field("playlistlength", status.playlist_length);
        self.field("mixrampdb", status.mixramp_db);

        let state_str = match status.state {
            rmpd_core::state::PlayerState::Stop => "stop",
            rmpd_core::state::PlayerState::Play => "play",
            rmpd_core::state::PlayerState::Pause => "pause",
        };
        self.field("state", state_str);
        self.field("lastloadedplaylist", last_loaded_playlist);

        // MPD order: xfade then mixrampdelay, both only when non-default
        // (PlayerCommands.cxx handle_status).
        if status.crossfade > 0 {
            self.field("xfade", status.crossfade);
        }
        if status.mixramp_delay > 0.0 {
            self.field("mixrampdelay", status.mixramp_delay);
        }

        if let Some(pos) = &status.current_song {
            self.field("song", pos.position);
            self.field("songid", pos.id);
        }

        // time/elapsed/bitrate/duration/audio only when playing or paused
        // (not stopped). time/elapsed/bitrate are unconditional in that
        // state per MPD; duration and audio are individually optional.
        if !matches!(status.state, rmpd_core::state::PlayerState::Stop) {
            let elapsed = status.elapsed.unwrap_or_default();
            let duration_secs = status.duration.map(|d| d.as_secs()).unwrap_or(0);
            self.field("time", format!("{}:{duration_secs}", elapsed.as_secs()));
            self.field("elapsed", format!("{:.3}", elapsed.as_secs_f64()));
            self.field("bitrate", status.bitrate.unwrap_or(0));
            self.optional_field(
                "duration",
                status.duration.map(|d| format!("{:.3}", d.as_secs_f64())),
            );

            if let Some(fmt) = status.audio_format {
                self.field(
                    "audio",
                    format_audio_format(
                        fmt.sample_rate,
                        u16::from(fmt.bits_per_sample),
                        fmt.channels,
                    ),
                );
            }
        }

        self.optional_field("updating_db", status.updating_db);
        self.optional_field("error", status.error.as_ref());

        // nextsong/nextsongid are printed last, matching handle_status, and
        // only when there is a current song: MPD derives them from
        // playlist::GetNextPosition(), which returns -1 whenever
        // `current < 0` (Playlist.cxx:320). A stopped player keeps its
        // current song (playlist::Stop), so it still reports the next one.
        if let (Some(_), Some(next)) = (&status.current_song, &status.next_song) {
            self.field("nextsong", next.position);
            self.field("nextsongid", next.id);
        }

        self
    }

    pub fn song(
        &mut self,
        song: &Song,
        position: Option<u32>,
        id: Option<u32>,
        range: Option<(f64, f64)>,
    ) -> &mut Self {
        self.field("file", &song.path);
        // MPD prints `RealUri` right after `file` (SongPrint.cxx song_print_info);
        // for CUE virtual tracks it is the container file.
        if let Some(real) = song.real_uri() {
            self.field("RealUri", real);
        }
        // MPD order (SongPrint.cxx song_print_info): Range, Last-Modified,
        // Added, Format, tags in file insertion order, Time/duration, then
        // Pos/Id/Prio appended by the caller (queue/Print.cxx).
        //
        // An explicit `range` (a queue item's rangeid/CUE-load override)
        // wins; otherwise fall back to the song's own persisted range, which
        // is set only for embedded-cue virtual tracks (see
        // `rmpd_library::embedded_cue`) so browsing them (`lsinfo`/`find`)
        // shows `Range:` without every call site threading it through.
        if let Some((start, end)) = range.or(song.range) {
            if end > 0.0 {
                self.field("Range", format!("{start:.3}-{end:.3}"));
            } else if start > 0.0 {
                self.field("Range", format!("{start:.3}-"));
            }
        }
        if song.last_modified > 0 {
            let ts = crate::commands::utils::format_iso8601_timestamp(song.last_modified);
            self.field("Last-Modified", &ts);
        }
        if song.added_at > 0 {
            let ts = crate::commands::utils::format_iso8601_timestamp(song.added_at);
            self.field("Added", &ts);
        }
        // Format: samplerate:bits:channels (or `dsdN:channels`) — before tags (matching MPD's SongPrint.cxx order)
        if let Some(sr) = song.sample_rate {
            let ch = song.channels.unwrap_or(2);
            self.field(
                "Format",
                format_audio_format(sr, song.bits_per_sample.unwrap_or(0), ch),
            );
        }
        // Tags in file insertion order (matching MPD which outputs tags as stored in the file).
        // Comment is excluded from default tag mask (MPD's Settings.cxx: All & ~TAG_COMMENT)
        for (tag, value) in &song.tags {
            if tag == "comment" || value.is_empty() {
                continue;
            }
            let canonical = rmpd_core::song::canonical_tag_name(tag);
            self.field(canonical, value);
        }
        // Duration
        if let Some(duration) = song.duration {
            self.field("Time", duration.as_millis().saturating_add(500) / 1000);
            self.field("duration", format!("{:.3}", duration.as_secs_f64()));
        }
        // Queue position/id (at the end, matching MPD)
        if let Some(pos) = position {
            self.field("Pos", pos);
        }
        if let Some(song_id) = id {
            self.field("Id", song_id);
        }
        self
    }

    pub fn stats(&mut self, stats: &Stats) -> &mut Self {
        self.field("uptime", stats.uptime);
        self.field("playtime", stats.playtime);
        self.field("artists", stats.artists);
        self.field("albums", stats.albums);
        self.field("songs", stats.songs);
        self.field("db_playtime", stats.db_playtime);
        // MPD omits db_update when the database has never been updated
        // (db.GetUpdateStamp() negative -> Stats.cxx db_stats_print).
        if stats.db_update > 0 {
            self.field("db_update", stats.db_update);
        }
        self
    }
}

/// Drop the tag lines a client has masked out with `tagtypes` from the song
/// blocks of an already-built response.
///
/// `ResponseBuilder::song` has no access to the requesting connection (and
/// most song listings are built on blocking threads), so the per-client tag
/// mask is applied here, once, to the finished response of every command that
/// prints songs. A song block starts at its `file:` line and ends at the next
/// `directory:`/`playlist:`/`file:` entry; within it only keys that are tag
/// types are filtered, so `Time`, `duration`, `Pos`, `Id`, `Range`, ... always
/// pass. `enabled` holds canonical tag names ([`crate::connection::ALL_TAG_TYPES`]).
pub fn filter_song_tags(response: &str, enabled: &std::collections::HashSet<String>) -> String {
    let mut out = String::with_capacity(response.len());
    let mut in_song = false;
    for line in response.split_inclusive('\n') {
        if let Some((key, _)) = line.split_once(": ") {
            match key {
                "file" => in_song = true,
                "directory" | "playlist" => in_song = false,
                _ if in_song
                    && crate::connection::ALL_TAG_TYPES.contains(&key)
                    && !enabled.contains(key) =>
                {
                    continue;
                }
                _ => {}
            }
        }
        out.push_str(line);
    }
    out
}

impl Default for ResponseBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmpd_core::song::Song;

    /// A synced source song carrying sample-rate / bit-depth / channel-count,
    /// shaped like `map_song`'s output.
    fn source_song() -> Song {
        Song {
            id: 0,
            path: "alarm-music/Artist/Album/song-1.flac".into(),
            duration: Some(std::time::Duration::from_secs(240)),
            sample_rate: Some(48_000),
            channels: Some(2),
            bits_per_sample: Some(24),
            bitrate: Some(960),
            replay_gain_track_gain: None,
            replay_gain_track_peak: None,
            replay_gain_album_gain: None,
            replay_gain_album_peak: None,
            added_at: 0,
            last_modified: 0,
            range: None,
            tags: vec![(
                rmpd_core::song::intern_tag_key("title"),
                "Echoes".to_string(),
            )],
        }
    }

    /// The source song emits the MPD `Format: <rate>:<bits>:<channels>` line,
    /// and its mount-style `file` path keeps the codec-revealing `.flac` suffix.
    #[test]
    fn source_song_emits_format_line_and_keeps_extension() {
        let mut rb = ResponseBuilder::new();
        rb.song(&source_song(), None, None, None);
        let out = rb.ok();

        assert!(
            out.contains("Format: 48000:24:2"),
            "expected 'Format: 48000:24:2' in response, got:\n{out}"
        );
        assert!(
            out.contains("file: alarm-music/Artist/Album/song-1.flac"),
            "expected mount-style file line with .flac extension, got:\n{out}"
        );
    }

    #[test]
    fn audio_format_dsd_uses_shorthand() {
        // DSD bit rates (1 bit/sample) -> MPD `dsd{rate*8/44100}:channels`
        assert_eq!(format_audio_format(2_822_400, 1, 2), "dsd64:2");
        assert_eq!(format_audio_format(5_644_800, 1, 2), "dsd128:2");
        assert_eq!(format_audio_format(11_289_600, 1, 2), "dsd256:2");
        assert_eq!(format_audio_format(22_579_200, 1, 6), "dsd512:6");
        // non multiple of 44100 falls back to the generic form
        assert_eq!(format_audio_format(3_072_000, 1, 2), "384000:dsd:2");
    }

    #[test]
    fn audio_format_pcm_and_float() {
        assert_eq!(format_audio_format(44_100, 16, 2), "44100:16:2");
        assert_eq!(format_audio_format(96_000, 24, 2), "96000:24:2");
        assert_eq!(format_audio_format(48_000, 0, 2), "48000:f:2");
    }

    #[test]
    fn dsd_song_and_status_use_shorthand() {
        let mut song = source_song();
        song.sample_rate = Some(2_822_400);
        song.bits_per_sample = Some(1);
        let mut rb = ResponseBuilder::new();
        rb.song(&song, None, None, None);
        let out = rb.ok();
        assert!(out.contains("Format: dsd64:2\n"), "{out}");

        let mut status = base_status();
        status.state = rmpd_core::state::PlayerState::Play;
        status.audio_format = Some(rmpd_core::song::AudioFormat {
            sample_rate: 5_644_800,
            channels: 2,
            bits_per_sample: 1,
        });
        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();
        assert!(out.contains("audio: dsd128:2\n"), "{out}");
    }

    #[test]
    fn cue_virtual_track_prints_real_uri_after_file() {
        let mut song = source_song();
        song.path = "Artist/Album.flac/track0002".into();
        song.range = Some((60.0, 120.0));
        let mut rb = ResponseBuilder::new();
        rb.song(&song, None, None, None);
        let out = rb.ok();
        assert!(
            out.starts_with(
                "file: Artist/Album.flac/track0002\nRealUri: Artist/Album.flac\nRange: 60.000-120.000\n"
            ),
            "{out}"
        );

        // Ordinary song, and ranged real file, print no RealUri.
        let mut plain = source_song();
        let mut rb = ResponseBuilder::new();
        rb.song(&plain, None, None, None);
        assert!(!rb.ok().contains("RealUri"));
        plain.range = Some((1.0, 2.0));
        let mut rb = ResponseBuilder::new();
        rb.song(&plain, None, None, None);
        assert!(!rb.ok().contains("RealUri"));
    }

    fn base_status() -> PlayerStatus {
        PlayerStatus::default()
    }

    /// Regression: `mixrampdelay` and `xfade` must be emitted after `state`
    /// and `lastloadedplaylist`, and `nextsong`/`nextsongid` must be the
    /// very last fields — matching PlayerCommands.cxx handle_status, not
    /// the previous interleaved order.
    #[test]
    fn status_field_order_matches_mpd() {
        let mut status = base_status();
        status.state = rmpd_core::state::PlayerState::Play;
        status.crossfade = 5;
        status.mixramp_delay = 2.5;
        status.current_song = Some(rmpd_core::state::QueuePosition { position: 0, id: 1 });
        status.next_song = Some(rmpd_core::state::QueuePosition { position: 1, id: 2 });
        status.elapsed = Some(std::time::Duration::from_secs(10));
        status.duration = Some(std::time::Duration::from_secs(200));
        status.bitrate = Some(320);
        status.updating_db = Some(3);
        status.error = Some("boom".to_string());

        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();

        let idx = |name: &str| {
            out.find(&format!("{name}:"))
                .unwrap_or_else(|| panic!("missing '{name}' in:\n{out}"))
        };

        assert!(idx("state") < idx("xfade"), "state before xfade:\n{out}");
        assert!(
            idx("xfade") < idx("mixrampdelay"),
            "xfade before mixrampdelay:\n{out}"
        );
        assert!(
            idx("mixrampdelay") < idx("song"),
            "mixrampdelay before song:\n{out}"
        );
        assert!(idx("song") < idx("time"), "song before time:\n{out}");
        assert!(idx("time") < idx("bitrate"), "time before bitrate:\n{out}");
        assert!(
            idx("bitrate") < idx("duration"),
            "bitrate before duration:\n{out}"
        );
        assert!(
            idx("error") < idx("nextsong"),
            "error before nextsong:\n{out}"
        );
        assert!(
            idx("nextsong") < idx("nextsongid"),
            "nextsong before nextsongid:\n{out}"
        );
    }

    /// While playing/paused, MPD always emits `time`/`elapsed`/`bitrate`
    /// (defaulting duration to 0, bitrate to 0) even when the decoder hasn't
    /// reported them yet; `duration` itself stays omitted when unknown.
    #[test]
    fn status_playing_defaults_time_and_bitrate_when_unknown() {
        let mut status = base_status();
        status.state = rmpd_core::state::PlayerState::Play;
        status.elapsed = Some(std::time::Duration::from_secs(5));
        status.duration = None;
        status.bitrate = None;

        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();

        assert!(out.contains("time: 5:0\n"), "got:\n{out}");
        assert!(out.contains("elapsed: 5.000\n"), "got:\n{out}");
        assert!(out.contains("bitrate: 0\n"), "got:\n{out}");
        assert!(!out.contains("duration:"), "got:\n{out}");
    }

    /// Stopped state omits every playback-only field.
    #[test]
    fn status_stopped_omits_playback_fields() {
        let status = base_status();
        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();

        for field in [
            "time:",
            "elapsed:",
            "bitrate:",
            "duration:",
            "audio:",
            "song:",
            "songid:",
            "nextsong:",
            "xfade:",
            "mixrampdelay:",
            "updating_db:",
            "error:",
        ] {
            assert!(
                !out.contains(field),
                "unexpected '{field}' when stopped:\n{out}"
            );
        }
    }

    /// `bits_per_sample == 0` is the sentinel `Song`/`AudioFormat` use for lossy/float-decoded
    /// codecs (Opus, Vorbis, AAC, MP3/MP2/MP1; see `rmpd_library::metadata`); `audio:` must
    /// render it as `f` (MPD's `SampleFormat::FLOAT`), while a real bit depth (lossless codecs)
    /// renders as a plain number.
    #[test]
    fn status_audio_field_renders_float_sentinel_and_bit_depth() {
        let mut status = base_status();
        status.state = rmpd_core::state::PlayerState::Play;

        status.audio_format = Some(rmpd_core::song::AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 0,
        });
        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();
        assert!(out.contains("audio: 48000:f:2\n"), "got:\n{out}");

        status.audio_format = Some(rmpd_core::song::AudioFormat {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 24,
        });
        let mut rb = ResponseBuilder::new();
        rb.status(&status, "default", "");
        let out = rb.ok();
        assert!(out.contains("audio: 44100:24:2\n"), "got:\n{out}");
    }

    /// `Range` is positioned right after `file` (SongPrint.cxx PrintRange),
    /// and formats an open-ended range without a trailing bound.
    #[test]
    fn song_range_field_placement_and_format() {
        let mut rb = ResponseBuilder::new();
        rb.song(&source_song(), Some(3), Some(7), Some((12.5, 60.0)));
        let out = rb.ok();
        assert!(out.contains("Range: 12.500-60.000\n"), "got:\n{out}");
        let file_idx = out.find("file:").unwrap();
        let range_idx = out.find("Range:").unwrap();
        let format_idx = out.find("Format:").unwrap();
        assert!(
            file_idx < range_idx && range_idx < format_idx,
            "got:\n{out}"
        );

        let mut rb2 = ResponseBuilder::new();
        rb2.song(&source_song(), None, None, Some((12.5, 0.0)));
        let out2 = rb2.ok();
        assert!(out2.contains("Range: 12.500-\n"), "got:\n{out2}");

        let mut rb3 = ResponseBuilder::new();
        rb3.song(&source_song(), None, None, None);
        let out3 = rb3.ok();
        assert!(!out3.contains("Range:"), "got:\n{out3}");
    }

    /// A browsing call site (`lsinfo`/`find`) passes `None` for the explicit
    /// range override; an embedded-cue virtual track's own persisted
    /// `song.range` (see `rmpd_library::embedded_cue`) must still surface as
    /// `Range:`, and an explicit override still wins over it.
    #[test]
    fn song_falls_back_to_its_own_persisted_range() {
        let mut virtual_track = source_song();
        virtual_track.range = Some((3.0, 6.0));

        let mut rb = ResponseBuilder::new();
        rb.song(&virtual_track, None, None, None);
        let out = rb.ok();
        assert!(out.contains("Range: 3.000-6.000\n"), "got:\n{out}");

        // An explicit override (e.g. `rangeid`) still takes priority.
        let mut rb2 = ResponseBuilder::new();
        rb2.song(&virtual_track, None, None, Some((4.0, 5.0)));
        let out2 = rb2.ok();
        assert!(out2.contains("Range: 4.000-5.000\n"), "got:\n{out2}");
    }

    /// MPD omits `db_update` entirely when the database has never been
    /// updated (Stats.cxx db_stats_print: `IsNegative(update_stamp)`).
    #[test]
    fn stats_omits_db_update_when_never_updated() {
        let stats = Stats {
            artists: 0,
            albums: 0,
            songs: 0,
            uptime: 10,
            db_playtime: 0,
            db_update: 0,
            playtime: 0,
        };
        let mut rb = ResponseBuilder::new();
        rb.stats(&stats);
        let out = rb.ok();
        assert!(!out.contains("db_update"), "got:\n{out}");
    }

    #[test]
    fn stats_includes_db_update_when_present() {
        let stats = Stats {
            artists: 1,
            albums: 1,
            songs: 1,
            uptime: 10,
            db_playtime: 100,
            db_update: 1_700_000_000,
            playtime: 0,
        };
        let mut rb = ResponseBuilder::new();
        rb.stats(&stats);
        let out = rb.ok();
        assert!(out.contains("db_update: 1700000000\n"), "got:\n{out}");
    }

    #[test]
    fn field_strips_control_characters() {
        let mut rb = ResponseBuilder::new();
        rb.field("Title", "evil\ninjected: line\r\0end");
        let out = rb.ok();
        assert!(!out.contains('\0'));
        // Only one real newline per emitted field: the one `field()` itself
        // appends. An injected '\n'/'\r' must not create extra lines.
        assert_eq!(out.lines().count(), 2);
        assert!(
            out.starts_with("Title: evil injected: line  end\n"),
            "got:\n{out}"
        );
    }

    #[test]
    fn filter_song_tags_drops_only_masked_tags_inside_songs() {
        let enabled: std::collections::HashSet<String> =
            ["Title".to_string()].into_iter().collect();
        let input = "directory: Music\nArtist: not a song tag\nfile: a.flac\nArtist: A\nTitle: T\nTime: 3\nduration: 3.000\nPos: 0\nId: 1\nplaylist: pl\nAlbum: kept\nfile: b.flac\nAlbum: B\nOK\n";
        assert_eq!(
            filter_song_tags(input, &enabled),
            "directory: Music\nArtist: not a song tag\nfile: a.flac\nTitle: T\nTime: 3\nduration: 3.000\nPos: 0\nId: 1\nplaylist: pl\nAlbum: kept\nfile: b.flac\nOK\n"
        );
    }
}
