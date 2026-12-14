// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use rmpd_core::error::{Result, RmpdError};
use rmpd_core::history::HistoryLog;
use rmpd_core::queue::Queue;
use rmpd_core::state::{PlayerState, PlayerStatus, ReplayGainMode};
use std::fs;
use std::path::Path;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// Save and restore MPD-compatible state file
#[derive(Debug)]
pub struct StateFile {
    path: String,
    /// Content written by the last successful `save()`, and the lock that
    /// serializes saves end-to-end (check + blocking write). Lets periodic
    /// ticks skip rewriting unchanged state (mpd's `StateFile::CheckModified`,
    /// src/StateFile.cxx) and, when one `StateFile` is shared between the
    /// periodic ticker and a shutdown save, guarantees the shutdown save can
    /// never be clobbered by a tick that was already in flight.
    last_saved: Mutex<Option<String>>,
    /// Play history persisted alongside the queue, when enabled.
    history: Option<HistoryLog>,
}

impl StateFile {
    pub fn new(path: String) -> Self {
        Self {
            path,
            last_saved: Mutex::new(None),
            history: None,
        }
    }

    /// Persist `history` (oldest first, as `history:` lines) on every save,
    /// and treat a change of it as a reason to rewrite the file.
    #[must_use]
    pub fn with_history(mut self, history: HistoryLog) -> Self {
        self.history = Some(history);
        self
    }

    /// Save current state to file. Returns `Ok(true)` if the file was
    /// actually rewritten, `Ok(false)` if the serialized content was
    /// identical to the last save and the write was skipped.
    ///
    /// Holds `status` and `queue` borrowed across the (blocking) write; a
    /// caller that owns locks on them should [`Self::render`] under the
    /// locks, drop them, then [`Self::save_rendered`].
    pub async fn save(
        &self,
        status: &PlayerStatus,
        queue: &Queue,
        disabled_outputs: &[String],
    ) -> Result<bool> {
        self.save_rendered(self.render(status, queue, disabled_outputs))
            .await
    }

    /// Serialize the state file content. Pure and non-blocking, so it can run
    /// while the status and queue locks are held.
    #[must_use]
    pub fn render(
        &self,
        status: &PlayerStatus,
        queue: &Queue,
        disabled_outputs: &[String],
    ) -> String {
        let mut content = String::new();

        // Volume (sw_volume for software volume)
        content.push_str(&format!("sw_volume: {}\n", status.volume));

        // Playback state
        let state_str = match status.state {
            PlayerState::Stop => "stop",
            PlayerState::Play => "play",
            PlayerState::Pause => "pause",
        };
        content.push_str(&format!("state: {state_str}\n"));

        // Current song position. A stopped player keeps its current song
        // (MPD `PlaylistState.cxx` writes `current:` for `state: stop` too).
        if let Some(current) = &status.current_song {
            content.push_str(&format!("current: {}\n", current.position));
        }

        // Playback time (elapsed) — only while playing/paused; MPD writes no
        // `time:` for a stopped player.
        if status.state != PlayerState::Stop
            && let Some(elapsed) = &status.elapsed
        {
            content.push_str(&format!("time: {:.6}\n", elapsed.as_secs_f64()));
        }

        // Playback options
        content.push_str(&format!("random: {}\n", if status.random { 1 } else { 0 }));
        content.push_str(&format!("repeat: {}\n", if status.repeat { 1 } else { 0 }));

        let single_val = match status.single {
            rmpd_core::state::SingleMode::Off => 0,
            rmpd_core::state::SingleMode::On => 1,
            rmpd_core::state::SingleMode::Oneshot => 2,
        };
        content.push_str(&format!("single: {single_val}\n"));

        let consume_val = match status.consume {
            rmpd_core::state::ConsumeMode::Off => 0,
            rmpd_core::state::ConsumeMode::On => 1,
            rmpd_core::state::ConsumeMode::Oneshot => 2,
        };
        content.push_str(&format!("consume: {consume_val}\n"));

        // Crossfade and mixramp
        content.push_str(&format!("crossfade: {}\n", status.crossfade));
        content.push_str(&format!("mixrampdb: {:.6}\n", status.mixramp_db));
        content.push_str(&format!("mixrampdelay: {:.6}\n", status.mixramp_delay));
        content.push_str(&format!(
            "replay_gain_mode: {}\n",
            status.replay_gain_mode.as_str()
        ));

        // Output device states (only disabled ones; enabled is the default)
        for name in disabled_outputs {
            if needs_encoding(name) {
                content.push_str(&format!(
                    "{AUDIO_DEVICE_ENCODED_KEY}:0:{}\n",
                    encode_field(name)
                ));
            } else {
                content.push_str(&format!("audio_device_state:0:{name}\n"));
            }
        }

        // Last stored playlist loaded via `load` (MPD: PlaylistState.cxx,
        // written unconditionally, empty when none has been loaded).
        content.push_str(&format!(
            "lastloadedplaylist: {}\n",
            queue.last_loaded_playlist()
        ));

        // Playlist
        content.push_str("playlist_begin\n");
        for item in queue.items() {
            if needs_encoding(item.song.path.as_str()) {
                content.push_str(&format!(
                    "{}{ENCODED_ITEM_SEP}{}\n",
                    item.position,
                    encode_field(item.song.path.as_str())
                ));
            } else {
                content.push_str(&format!("{}:{}\n", item.position, item.song.path));
            }
            // MPD's per-song state lines (queue_save.cxx / SongSave.cxx).
            if item.priority != 0 {
                content.push_str(&format!("{PRIO_LABEL}{}\n", item.priority));
            }
            if let Some((start, end)) = item.range {
                // Whole milliseconds; an end of 0 means "no upper bound".
                content.push_str(&format!(
                    "{RANGE_LABEL}{}-{}\n",
                    (start * 1000.0).round() as u64,
                    (end * 1000.0).round() as u64
                ));
            }
        }
        content.push_str("playlist_end\n");

        // Play history, oldest first (a key MPD itself does not know about;
        // only written when history is enabled and non-empty).
        if let Some(history) = &self.history {
            for entry in history.oldest_first() {
                content.push_str(&format!("history: {}\n", entry.to_line()));
            }
        }

        content
    }

    /// Write already-[`render`](Self::render)ed content. Returns `Ok(false)`
    /// when it is identical to the last successful write.
    pub async fn save_rendered(&self, content: String) -> Result<bool> {
        // Hold the lock across the whole check-and-write so saves are
        // serialized end-to-end: a periodic tick and a shutdown save
        // sharing this StateFile can never interleave their writes in
        // reverse order.
        let mut last_saved = self.last_saved.lock().await;
        if last_saved.as_deref() == Some(content.as_str()) {
            debug!("state unchanged, skipping save to {}", self.path);
            return Ok(false);
        }

        // Write to file atomically (write to temp, then rename). Runs on a
        // blocking-pool thread since fs::write/fs::rename block the caller.
        let path = self.path.clone();
        let write_content = content.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            use std::io::Write;
            let temp_path = format!("{path}.tmp");
            // fsync the data before the rename, and the directory after it,
            // so a power loss cannot leave an empty or missing state file.
            let mut file = fs::File::create(&temp_path)?;
            file.write_all(write_content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp_path, &path)?;
            #[cfg(unix)]
            if let Some(dir) = Path::new(&path).parent() {
                let dir = if dir.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    dir
                };
                if let Err(e) = fs::File::open(dir).and_then(|d| d.sync_all()) {
                    debug!("could not fsync state directory {}: {e}", dir.display());
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| RmpdError::Protocol(format!("spawn_blocking panicked: {e}")))??;

        *last_saved = Some(content);
        // Downgraded from info!: with a periodic ticker (state_file_interval,
        // default 120s) this now fires far more often than on shutdown alone.
        debug!("state saved to {}", self.path);
        Ok(true)
    }

    /// Load state from file
    pub fn load(&self) -> Result<Option<SavedState>> {
        let path = Path::new(&self.path);
        if !path.exists() {
            debug!("state file not found: {}", self.path);
            return Ok(None);
        }

        let content = fs::read_to_string(path)?;

        let mut state = SavedState::default();
        let mut in_playlist = false;
        let mut playlist_items: Vec<String> = Vec::new();
        let mut playlist_meta: Vec<SavedItemMeta> = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            if line == "playlist_begin" {
                in_playlist = true;
                continue;
            } else if line == "playlist_end" {
                in_playlist = false;
                continue;
            }

            if in_playlist {
                // Per-song attributes follow the item they belong to.
                if let Some(value) = line.strip_prefix(PRIO_LABEL.trim_end()) {
                    match (value.trim().parse::<u8>(), playlist_meta.last_mut()) {
                        (Ok(prio), Some(meta)) => meta.priority = prio,
                        _ => warn!("ignoring invalid Prio line in state file: {line:?}"),
                    }
                    continue;
                }
                if let Some(value) = line.strip_prefix(RANGE_LABEL.trim_end()) {
                    match (parse_range_ms(value.trim()), playlist_meta.last_mut()) {
                        (Some(range), Some(meta)) => meta.range = Some(range),
                        _ => warn!("ignoring invalid Range line in state file: {line:?}"),
                    }
                    continue;
                }
                // Encoded item: "position~escaped-path" (see `encode_field`).
                if let Some((pos, enc)) = line.split_once(ENCODED_ITEM_SEP)
                    && !pos.is_empty()
                    && pos.bytes().all(|b| b.is_ascii_digit())
                {
                    match decode_field(enc) {
                        Some(path) => {
                            playlist_items.push(path);
                            playlist_meta.push(SavedItemMeta::default());
                        }
                        None => warn!("ignoring undecodable playlist line in state file"),
                    }
                    continue;
                }
                // Parse playlist item: "position:path"
                if let Some((_pos_str, path)) = line.split_once(':') {
                    playlist_items.push(path.to_string());
                    playlist_meta.push(SavedItemMeta::default());
                }
            } else {
                // Parse key: value pairs
                if let Some((key, value)) = line.split_once(':') {
                    let key = key.trim();
                    let value = value.trim();

                    match key {
                        "sw_volume" => {
                            state.volume = Some(value.parse().unwrap_or_else(|_| {
                                warn!("invalid sw_volume value in state file: {value:?}");
                                100
                            }));
                        }
                        "state" => {
                            state.state = match value {
                                "play" => Some(PlayerState::Play),
                                "pause" => Some(PlayerState::Pause),
                                "stop" => Some(PlayerState::Stop),
                                _ => None,
                            };
                        }
                        "current" => {
                            state.current_position = value.parse().ok().or_else(|| {
                                warn!("invalid current value in state file: {value:?}");
                                None
                            });
                        }
                        "time" => {
                            // Reject NaN/inf/negative: they are not a valid
                            // elapsed time to seek to.
                            state.elapsed_seconds = value
                                .parse::<f64>()
                                .ok()
                                .filter(|t| t.is_finite() && *t >= 0.0)
                                .or_else(|| {
                                    warn!("invalid time value in state file: {value:?}");
                                    None
                                });
                        }
                        "random" => {
                            state.random = value == "1";
                        }
                        "repeat" => {
                            state.repeat = value == "1";
                        }
                        "single" => {
                            state.single = match value {
                                "1" => rmpd_core::state::SingleMode::On,
                                "2" => rmpd_core::state::SingleMode::Oneshot,
                                _ => rmpd_core::state::SingleMode::Off,
                            };
                        }
                        "consume" => {
                            state.consume = match value {
                                "1" => rmpd_core::state::ConsumeMode::On,
                                "2" => rmpd_core::state::ConsumeMode::Oneshot,
                                _ => rmpd_core::state::ConsumeMode::Off,
                            };
                        }
                        "crossfade" => {
                            state.crossfade = value.parse().unwrap_or_else(|_| {
                                warn!("invalid crossfade value in state file: {value:?}");
                                0
                            });
                        }
                        "mixrampdb" => {
                            state.mixramp_db = value.parse().unwrap_or_else(|_| {
                                warn!("invalid mixrampdb value in state file: {value:?}");
                                0.0
                            });
                        }
                        "mixrampdelay" => {
                            state.mixramp_delay = value.parse().unwrap_or_else(|_| {
                                warn!("invalid mixrampdelay value in state file: {value:?}");
                                -1.0
                            });
                        }
                        "replay_gain_mode" => {
                            state.replay_gain_mode = Some(ReplayGainMode::parse_mode(value));
                        }
                        "lastloadedplaylist" => {
                            state.last_loaded_playlist = value.to_string();
                        }
                        "audio_device_state" => {
                            // value is "STATE:NAME" where NAME may contain ':'
                            if let Some((state_str, name)) = value.split_once(':')
                                && state_str == "0"
                            {
                                state.disabled_outputs.push(name.to_string());
                            }
                            // malformed or state "1" (enabled) → skip
                        }
                        AUDIO_DEVICE_ENCODED_KEY => {
                            if let Some((state_str, enc)) = value.split_once(':')
                                && state_str == "0"
                                && let Some(name) = decode_field(enc)
                            {
                                state.disabled_outputs.push(name);
                            }
                        }
                        "history" => {
                            if let Some(entry) = rmpd_core::history::HistoryEntry::from_line(value)
                            {
                                state.history.push(entry);
                            } else {
                                warn!("ignoring malformed history line in state file");
                            }
                        }
                        _ => {} // Ignore unknown keys
                    }
                }
            }
        }

        state.playlist_paths = playlist_items;
        state.playlist_meta = playlist_meta;
        info!("state loaded from {}", self.path);
        Ok(Some(state))
    }
}

/// Separator between position and percent-encoded path in an encoded
/// playlist line (`3~a%0Ab`), as opposed to the plain `3:path` form.
const ENCODED_ITEM_SEP: char = '~';
/// Key for a disabled-output line whose name needed encoding.
const AUDIO_DEVICE_ENCODED_KEY: &str = "audio_device_state_enc";

/// Whether `s` can't survive the line-oriented, whitespace-trimming file
/// format verbatim: a line break would inject extra state lines, and edge
/// whitespace is stripped on load.
fn needs_encoding(s: &str) -> bool {
    s.contains(['\n', '\r']) || s.trim() != s
}

/// Percent-encode `%`, whitespace and control characters (UTF-8 bytes of
/// each), leaving everything else verbatim.
fn encode_field(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '%' || c.is_whitespace() || c.is_control() {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                let _ = write!(out, "%{b:02X}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Inverse of [`encode_field`]; `None` for a malformed escape.
fn decode_field(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `Prio: N` line following a playlist entry (MPD's `PRIO_LABEL`).
const PRIO_LABEL: &str = "Prio: ";
/// `Range: START_MS-END_MS` line following a playlist entry (MPD's song
/// state; an end of 0 means "no upper bound").
const RANGE_LABEL: &str = "Range: ";

/// Parse `START_MS-END_MS` into seconds.
fn parse_range_ms(s: &str) -> Option<(f64, f64)> {
    let (start, end) = s.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    Some((start as f64 / 1000.0, end as f64 / 1000.0))
}

/// Per-song state saved after each playlist entry.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct SavedItemMeta {
    /// Queue priority (0 when no `Prio:` line was saved).
    pub priority: u8,
    /// Playback range in seconds from a `rangeid`/CUE override.
    pub range: Option<(f64, f64)>,
}

/// State loaded from file
#[derive(Debug, Default)]
pub struct SavedState {
    /// Software volume; `None` when the file has no `sw_volume` line (the
    /// current volume is then left alone rather than muted).
    pub volume: Option<u8>,
    pub state: Option<PlayerState>,
    pub current_position: Option<u32>,
    pub elapsed_seconds: Option<f64>,
    pub random: bool,
    pub repeat: bool,
    pub single: rmpd_core::state::SingleMode,
    pub consume: rmpd_core::state::ConsumeMode,
    pub crossfade: u32,
    pub mixramp_db: f32,
    pub mixramp_delay: f32,
    /// `None` when the file has no `replay_gain_mode` line (the configured
    /// mode then stays in effect).
    pub replay_gain_mode: Option<ReplayGainMode>,
    pub playlist_paths: Vec<String>,
    /// Priority and range of each entry of `playlist_paths` (same length).
    pub playlist_meta: Vec<SavedItemMeta>,
    pub disabled_outputs: Vec<String>,
    /// Last stored playlist loaded via `load` before the state was saved
    /// (MPD's `lastloadedplaylist`); empty when none had been loaded.
    pub last_loaded_playlist: String,
    /// Play history saved in the state file (oldest first).
    pub history: Vec<rmpd_core::history::HistoryEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmpd_core::queue::Queue;
    use rmpd_core::state::{ConsumeMode, PlayerState, PlayerStatus, QueuePosition, SingleMode};
    use rmpd_core::test_utils::make_test_song;
    use std::time::Duration;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_save_and_load_basic() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let mut queue = Queue::new();
        queue.add(make_test_song("/music/song1.mp3", 0));
        queue.add(make_test_song("/music/song2.mp3", 1));
        queue.set_last_loaded_playlist("favorites");

        let status = PlayerStatus {
            volume: 75,
            state: PlayerState::Play,
            current_song: Some(QueuePosition { position: 0, id: 0 }),
            next_song: None,
            elapsed: Some(Duration::from_secs(42)),
            duration: Some(Duration::from_secs(180)),
            bitrate: Some(320),
            audio_format: Some(rmpd_core::song::AudioFormat {
                sample_rate: 44100,
                channels: 2,
                bits_per_sample: 16,
            }),
            random: false,
            repeat: true,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 2,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();

        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.volume, Some(75));
        assert_eq!(loaded.state, Some(PlayerState::Play));
        assert_eq!(loaded.current_position, Some(0));
        assert_eq!(loaded.elapsed_seconds, Some(42.0));
        assert!(loaded.repeat);
        assert!(!loaded.random);
        assert_eq!(loaded.playlist_paths.len(), 2);
        assert_eq!(loaded.playlist_paths[0], "/music/song1.mp3");
        assert_eq!(loaded.playlist_paths[1], "/music/song2.mp3");
        assert_eq!(loaded.last_loaded_playlist, "favorites");
    }

    /// MPD `playlist_state_save`: a stopped player still writes `current:`
    /// (the song it stopped on) but no `time:`, which only means something
    /// while a song is playing or paused.
    #[tokio::test]
    async fn test_stopped_state_saves_current_but_not_time() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path.clone());

        let mut queue = Queue::new();
        queue.add(make_test_song("/music/song1.mp3", 0));
        queue.add(make_test_song("/music/song2.mp3", 1));

        let status = PlayerStatus {
            state: PlayerState::Stop,
            current_song: Some(QueuePosition { position: 1, id: 2 }),
            // A stale position left over from the song that was playing.
            elapsed: Some(Duration::from_secs(42)),
            ..PlayerStatus::default()
        };
        statefile.save(&status, &queue, &[]).await.unwrap();

        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(raw.contains("state: stop\n"), "{raw}");
        assert!(raw.contains("current: 1\n"), "{raw}");
        assert!(!raw.contains("time:"), "no time while stopped: {raw}");

        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.state, Some(PlayerState::Stop));
        assert_eq!(loaded.current_position, Some(1));
        assert_eq!(loaded.elapsed_seconds, None);
    }

    #[tokio::test]
    async fn test_save_and_load_all_playback_modes() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();

        // Test Play state
        let mut status = PlayerStatus {
            volume: 100,
            state: PlayerState::Play,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: true,
            repeat: true,
            single: SingleMode::On,
            consume: ConsumeMode::Oneshot,
            crossfade: 5,
            mixramp_db: -17.0,
            mixramp_delay: 2.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.state, Some(PlayerState::Play));
        assert!(loaded.random);
        assert!(loaded.repeat);
        assert_eq!(loaded.single, SingleMode::On);
        assert_eq!(loaded.consume, ConsumeMode::Oneshot);
        assert_eq!(loaded.crossfade, 5);
        assert_eq!(loaded.mixramp_db, -17.0);
        assert_eq!(loaded.mixramp_delay, 2.0);

        // Test Pause state
        status.state = PlayerState::Pause;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.state, Some(PlayerState::Pause));

        // Test Stop state
        status.state = PlayerState::Stop;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.state, Some(PlayerState::Stop));
    }

    #[tokio::test]
    async fn test_save_and_load_single_modes() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let mut status = PlayerStatus {
            volume: 100,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        // Test SingleMode::Off
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.single, SingleMode::Off);

        // Test SingleMode::On
        status.single = SingleMode::On;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.single, SingleMode::On);

        // Test SingleMode::Oneshot
        status.single = SingleMode::Oneshot;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.single, SingleMode::Oneshot);
    }

    #[tokio::test]
    async fn test_save_and_load_consume_modes() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let mut status = PlayerStatus {
            volume: 100,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        // Test ConsumeMode::Off
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.consume, ConsumeMode::Off);

        // Test ConsumeMode::On
        status.consume = ConsumeMode::On;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.consume, ConsumeMode::On);

        // Test ConsumeMode::Oneshot
        status.consume = ConsumeMode::Oneshot;
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.consume, ConsumeMode::Oneshot);
    }

    #[tokio::test]
    async fn test_empty_queue() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let status = PlayerStatus {
            volume: 100,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.playlist_paths.len(), 0);
    }

    #[tokio::test]
    async fn test_large_queue() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let mut queue = Queue::new();
        for i in 0..1000 {
            queue.add(make_test_song(&format!("/music/song{i}.mp3"), i));
        }

        let status = PlayerStatus {
            volume: 100,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 1000,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.playlist_paths.len(), 1000);
        assert_eq!(loaded.playlist_paths[0], "/music/song0.mp3");
        assert_eq!(loaded.playlist_paths[999], "/music/song999.mp3");
    }

    #[tokio::test]
    async fn test_atomic_write() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path.clone());

        let queue = Queue::new();
        let status = PlayerStatus {
            volume: 50,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();

        // Verify temp file doesn't exist
        let temp_path = format!("{state_path}.tmp");
        assert!(!std::path::Path::new(&temp_path).exists());

        // Verify main file exists
        assert!(std::path::Path::new(&state_path).exists());
    }

    #[tokio::test]
    async fn test_unchanged_state_is_not_rewritten() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let status = PlayerStatus {
            volume: 50,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        // First save always writes.
        assert!(statefile.save(&status, &queue, &[]).await.unwrap());
        // Same status/queue/outputs again: nothing changed, so the write
        // (and therefore a periodic ticker's rewrite) is skipped.
        assert!(!statefile.save(&status, &queue, &[]).await.unwrap());

        // A real change is detected and written again.
        let mut changed = status.clone();
        changed.volume = 51;
        assert!(statefile.save(&changed, &queue, &[]).await.unwrap());
    }

    #[test]
    fn test_load_nonexistent_file() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir
            .path()
            .join("nonexistent")
            .to_str()
            .unwrap()
            .to_string();
        let statefile = StateFile::new(state_path);

        let result = statefile.load().unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_malformed_volume() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(&state_path, "sw_volume: invalid\n").unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.volume, Some(100)); // Should default to 100
    }

    #[test]
    fn test_parse_unknown_keys() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(
            &state_path,
            "sw_volume: 80\nfuture_key: some_value\nstate: play\n",
        )
        .unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.volume, Some(80));
        assert_eq!(loaded.state, Some(PlayerState::Play));
    }

    #[test]
    fn test_parse_invalid_state() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(&state_path, "state: invalid\n").unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.state, None);
    }

    #[test]
    fn test_parse_playlist_with_colons() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(
            &state_path,
            "sw_volume: 100\nplaylist_begin\n0:/music/artist:album/song.mp3\nplaylist_end\n",
        )
        .unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.playlist_paths.len(), 1);
        assert_eq!(loaded.playlist_paths[0], "/music/artist:album/song.mp3");
    }

    #[test]
    fn test_parse_empty_lines() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(&state_path, "\n\nsw_volume: 90\n\nstate: play\n\n").unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.volume, Some(90));
        assert_eq!(loaded.state, Some(PlayerState::Play));
    }

    #[tokio::test]
    async fn test_elapsed_time_precision() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let status = PlayerStatus {
            volume: 100,
            state: PlayerState::Play,
            current_song: None,
            next_song: None,
            elapsed: Some(Duration::from_millis(12345)),
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert!(loaded.elapsed_seconds.is_some());
        let elapsed = loaded.elapsed_seconds.unwrap();
        assert!((elapsed - 12.345).abs() < 0.001);
    }

    #[test]
    fn test_default_values() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        std::fs::write(&state_path, "").unwrap();

        let statefile = StateFile::new(state_path);
        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.volume, None);
        assert_eq!(loaded.replay_gain_mode, None);
        assert_eq!(loaded.state, None);
        assert_eq!(loaded.current_position, None);
        assert_eq!(loaded.elapsed_seconds, None);
        assert!(!loaded.random);
        assert!(!loaded.repeat);
        assert_eq!(loaded.single, SingleMode::Off);
        assert_eq!(loaded.consume, ConsumeMode::Off);
        assert_eq!(loaded.crossfade, 0);
        assert_eq!(loaded.mixramp_db, 0.0);
        assert_eq!(loaded.mixramp_delay, 0.0);
        assert_eq!(loaded.playlist_paths.len(), 0);
    }

    #[tokio::test]
    async fn test_save_and_load_disabled_outputs() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let queue = Queue::new();
        let status = PlayerStatus {
            volume: 100,
            state: PlayerState::Stop,
            current_song: None,
            next_song: None,
            elapsed: None,
            duration: None,
            bitrate: None,
            audio_format: None,
            random: false,
            repeat: false,
            single: SingleMode::Off,
            consume: ConsumeMode::Off,
            crossfade: 0,
            mixramp_db: 0.0,
            mixramp_delay: -1.0,
            playlist_version: 1,
            playlist_length: 0,
            updating_db: None,
            error: None,
            replay_gain_mode: ReplayGainMode::Off,
        };

        // Persist two disabled outputs; one name contains a colon.
        let disabled = vec!["Some Output".to_string(), "HDMI:Output 1".to_string()];
        statefile.save(&status, &queue, &disabled).await.unwrap();

        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.disabled_outputs.len(), 2);
        assert!(loaded.disabled_outputs.contains(&"Some Output".to_string()));
        assert!(
            loaded
                .disabled_outputs
                .contains(&"HDMI:Output 1".to_string())
        );

        // Enabled output should NOT appear in disabled_outputs.
        statefile.save(&status, &queue, &[]).await.unwrap();
        let loaded = statefile.load().unwrap().unwrap();
        assert!(loaded.disabled_outputs.is_empty());
    }

    #[tokio::test]
    async fn test_priority_and_range_round_trip() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path.clone());

        let mut queue = Queue::new();
        let a = queue.add(make_test_song("/music/a.mp3", 0));
        let b = queue.add(make_test_song("/music/b.mp3", 1));
        queue.add(make_test_song("http://radio.example/stream", 2));
        queue.set_priority_ids(7, &[b]);
        queue.set_range_by_id(a, Some((1.5, 3.25)));
        queue.set_range_by_id(b, Some((10.0, 0.0)));

        statefile
            .save(&PlayerStatus::default(), &queue, &[])
            .await
            .unwrap();
        let loaded = statefile.load().unwrap().unwrap();

        // Attribute lines are not mistaken for playlist entries.
        assert_eq!(loaded.playlist_paths.len(), 3);
        assert_eq!(loaded.playlist_meta.len(), 3);
        assert_eq!(loaded.playlist_meta[0].priority, 0);
        assert_eq!(loaded.playlist_meta[0].range, Some((1.5, 3.25)));
        assert_eq!(loaded.playlist_meta[1].priority, 7);
        assert_eq!(loaded.playlist_meta[1].range, Some((10.0, 0.0)));
        assert_eq!(loaded.playlist_meta[2], SavedItemMeta::default());
    }

    #[tokio::test]
    async fn test_save_rendered_matches_save() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path.clone());
        let queue = Queue::new();
        let status = PlayerStatus::default();
        let content = statefile.render(&status, &queue, &[]);
        assert!(statefile.save_rendered(content.clone()).await.unwrap());
        assert_eq!(std::fs::read_to_string(&state_path).unwrap(), content);
        assert!(!statefile.save(&status, &queue, &[]).await.unwrap());
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use rmpd_core::history::{HistoryEntry, HistoryLog};
    use tempfile::TempDir;

    fn entry(n: u64) -> HistoryEntry {
        HistoryEntry {
            timestamp_ms: 1_700_000_000_000 + n,
            uri: format!("Artist: X/track{n}.flac"),
            title: Some(format!("Title {n}")),
            artist: Some("Artist: X".into()),
            album: None,
        }
    }

    #[tokio::test]
    async fn history_round_trips_through_the_state_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state").to_str().unwrap().to_string();
        let log = HistoryLog::new(10);
        for n in 1..=3 {
            log.push(entry(n));
        }
        let statefile = StateFile::new(path.clone()).with_history(log.clone());
        statefile
            .save(&PlayerStatus::default(), &Queue::new(), &[])
            .await
            .unwrap();

        let loaded = StateFile::new(path).load().unwrap().unwrap();
        assert_eq!(loaded.history, log.oldest_first());
    }

    #[tokio::test]
    async fn history_change_triggers_a_rewrite() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state").to_str().unwrap().to_string();
        let log = HistoryLog::new(10);
        let statefile = StateFile::new(path).with_history(log.clone());
        let (status, queue) = (PlayerStatus::default(), Queue::new());
        assert!(statefile.save(&status, &queue, &[]).await.unwrap());
        assert!(!statefile.save(&status, &queue, &[]).await.unwrap());
        log.push(entry(1));
        assert!(statefile.save(&status, &queue, &[]).await.unwrap());
    }

    #[tokio::test]
    async fn state_file_without_history_loads_empty() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(path);
        statefile
            .save(&PlayerStatus::default(), &Queue::new(), &[])
            .await
            .unwrap();
        assert!(statefile.load().unwrap().unwrap().history.is_empty());
    }

    #[test]
    fn malformed_history_lines_are_skipped() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state");
        std::fs::write(
            &path,
            "sw_volume: 50\nhistory: garbage\nhistory: 5\tok.mp3\nhistory: \n",
        )
        .unwrap();
        let loaded = StateFile::new(path.to_str().unwrap().to_string())
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(loaded.history.len(), 1);
        assert_eq!(loaded.history[0].uri, "ok.mp3");
    }

    fn stopped_status() -> PlayerStatus {
        PlayerStatus::default()
    }

    /// A path with a line break must neither inject state lines nor be lost;
    /// edge whitespace must survive the trimming `load`.
    #[tokio::test]
    async fn awkward_paths_and_output_names_round_trip() {
        let temp_dir = TempDir::new().unwrap();
        let state_path = temp_dir.path().join("state").to_str().unwrap().to_string();
        let statefile = StateFile::new(state_path);

        let evil = "x\nplaylist_end\nsw_volume: 0\nrepeat: 1";
        let paths = [
            "plain/a.mp3",
            evil,
            " leading.mp3",
            "trailing.mp3 ",
            "cr\rlf\r\n.mp3",
            "100%25 sure.mp3",
            "colon:in:name.mp3",
        ];
        let mut queue = Queue::new();
        for (i, p) in paths.iter().enumerate() {
            queue.add(rmpd_core::test_utils::make_test_song(p, i as u32));
        }
        let outputs = vec!["Out\nsw_volume: 5".to_string(), " padded ".to_string()];
        statefile
            .save(&stopped_status(), &queue, &outputs)
            .await
            .unwrap();

        let loaded = statefile.load().unwrap().unwrap();
        assert_eq!(loaded.playlist_paths, paths);
        assert_eq!(loaded.playlist_meta.len(), paths.len());
        assert_eq!(
            loaded.volume,
            Some(stopped_status().volume),
            "no injected sw_volume line"
        );
        assert!(!loaded.repeat, "no injected repeat line");
        assert_eq!(loaded.disabled_outputs, outputs);
    }

    #[test]
    fn non_finite_or_negative_elapsed_time_is_ignored() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("state");
        let statefile = StateFile::new(path.to_str().unwrap().to_string());
        for bad in ["NaN", "inf", "-3"] {
            std::fs::write(&path, format!("time: {bad}\n")).unwrap();
            let loaded = statefile.load().unwrap().unwrap();
            assert_eq!(loaded.elapsed_seconds, None, "{bad}");
        }
        std::fs::write(&path, "time: 12.5\n").unwrap();
        assert_eq!(
            statefile.load().unwrap().unwrap().elapsed_seconds,
            Some(12.5)
        );
    }
}
