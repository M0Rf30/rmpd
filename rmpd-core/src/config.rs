// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::error::{Result, RmpdError};
use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use std::path::Path;

mod layers;
pub use layers::{apply_override, mask_secrets, merge_tables};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub output: Vec<OutputConfig>,
    #[serde(default)]
    pub source: Vec<SourceConfig>,
    #[serde(default)]
    pub integration: Vec<IntegrationConfig>,
    /// `[[filter]]` blocks: named DSP filters (normalize, equalizer, route)
    /// referenced by `[audio].filters` or an output's `filters` list.
    #[serde(default)]
    pub filter: Vec<FilterConfig>,
    /// `[[artwork]]` blocks: cover-art providers consulted by `albumart` /
    /// `readpicture` when a song has no local or embedded art.
    #[serde(default)]
    pub artwork: Vec<ArtworkConfig>,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub playlist: PlaylistConfig,
    #[serde(default)]
    pub stream: StreamConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GeneralConfig {
    #[serde(default = "default_music_dir")]
    pub music_directory: Utf8PathBuf,
    #[serde(default = "default_playlist_dir")]
    pub playlist_directory: Utf8PathBuf,
    #[serde(default = "default_db_file")]
    pub db_file: Utf8PathBuf,
    #[serde(default = "default_state_file")]
    pub state_file: Utf8PathBuf,
    /// Auto-save the state file this many seconds after each state change.
    /// Matches mpd.conf's `state_file_interval` (MPD's
    /// `DEFAULT_STATE_FILE_INTERVAL` default is 120, i.e. 2 minutes). `0`
    /// disables periodic saving; the state file is still written on a clean
    /// shutdown.
    #[serde(default = "default_state_file_interval")]
    pub state_file_interval: u64,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Write logs to this file instead of stdout. Matches mpd.conf's
    /// `log_file`. `None` (the default) logs to stdout via `tracing`.
    #[serde(default)]
    pub log_file: Option<Utf8PathBuf>,
    /// Follow a symlink whose target resolves inside `music_directory`
    /// during library scans. Matches mpd.conf's `follow_inside_symlinks`
    /// (mpd default: yes). See mpd `src/db/update/Config.cxx`.
    #[serde(default = "default_true")]
    pub follow_inside_symlinks: bool,
    /// Follow a symlink whose target resolves outside `music_directory`
    /// during library scans. Matches mpd.conf's `follow_outside_symlinks`
    /// (mpd default: yes). See mpd `src/db/update/Config.cxx`. The old
    /// single `follow_symlinks` key is still accepted as a deprecated
    /// alias that sets both flags (see `Config::apply_follow_symlinks_alias`).
    #[serde(default = "default_true")]
    pub follow_outside_symlinks: bool,
    #[serde(default = "default_charset")]
    pub filesystem_charset: String,
    /// Maximum number of songs allowed in the queue. Matches mpd.conf's
    /// `max_playlist_length`.
    #[serde(default = "default_max_playlist_length")]
    pub max_playlist_length: usize,
    /// Number of played songs remembered for the play history exposed by the
    /// HTTP API's `core.history.get_history`. The history is kept in memory
    /// (and saved in the state file); the oldest entries are dropped once the
    /// limit is reached. `0` disables history recording.
    #[serde(default = "default_history_length")]
    pub history_length: usize,
    /// Store absolute filesystem paths (instead of paths relative to
    /// `music_directory`) when saving `.m3u` playlists. Matches mpd.conf's
    /// `save_absolute_paths_in_playlists`.
    #[serde(default)]
    pub save_absolute_paths_in_playlists: bool,
    /// Restrict which tag types are read and stored during library scans.
    /// Matches mpd.conf's `metadata_to_use`. `None` (the default) keeps
    /// every supported tag.
    #[serde(default)]
    pub metadata_to_use: Option<Vec<String>>,
    /// Bytes the audio probe scans for a container/stream marker before
    /// giving up on a file, during library scans and playback. Raise it if
    /// scans log `reached probe limit of N bytes` (files with large junk,
    /// padding or mis-sized tags before the first audio frame). Values below
    /// 1 MiB are raised to 1 MiB. Default 16 MiB.
    #[serde(default = "default_max_probe_depth")]
    pub max_probe_depth: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkConfig {
    /// Bind address for the MPD TCP listener. IPv4 and IPv6 are supported (e.g. "127.0.0.1", "::1", "::").
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub unix_socket: Option<Utf8PathBuf>,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_connection_timeout")]
    pub connection_timeout: u64,
    /// Legacy single password granting full access to any client that sends
    /// it. Matches mpd.conf's `password` when it carries every permission.
    /// Kept alongside `passwords` below for backwards compatibility.
    pub password: Option<String>,
    /// Additional passwords, each granting its own permission set. Matches
    /// mpd.conf's repeatable `password "pw@perm1,perm2"` directive, split
    /// here into an array of tables. Coexists with the legacy `password`
    /// field above.
    #[serde(default)]
    pub passwords: Vec<PasswordEntry>,
    /// Permissions granted to a client that has not authenticated. Matches
    /// mpd.conf's `default_permissions`. `None` (the default) grants every
    /// permission when no password is configured at all, matching MPD.
    #[serde(default)]
    pub default_permissions: Option<Vec<String>>,
    /// Permissions granted to clients connecting over the Unix domain
    /// socket. Matches mpd.conf's `local_permissions`. `None` (the default)
    /// falls back to `default_permissions`.
    #[serde(default)]
    pub local_permissions: Option<Vec<String>>,
    /// Permissions granted to clients by source address: an IP literal,
    /// optionally with a CIDR prefix length (`192.168.1.0/24`); hostnames are
    /// rejected. Matches mpd.conf's repeatable `host_permissions`.
    #[serde(default)]
    pub host_permissions: Vec<HostPermission>,
    /// Maximum size, in bytes, of a single MPD command list. Matches
    /// mpd.conf's `max_command_list_size` (specified there in KiB).
    #[serde(default = "default_max_command_list_size")]
    pub max_command_list_size: usize,
    /// Maximum size, in bytes, of the outgoing response buffer to a client.
    /// Matches mpd.conf's `max_output_buffer_size` (specified there in KiB).
    #[serde(default = "default_max_output_buffer_size")]
    pub max_output_buffer_size: usize,
    /// Advertise mDNS/Zeroconf under this service name; `%h` is replaced
    /// with the machine hostname. Matches mpd.conf's `zeroconf_name`.
    #[serde(default = "default_zeroconf_name")]
    pub zeroconf_name: String,
    /// Desktop media integration: MPRIS over D-Bus on Linux, native Now
    /// Playing + remote commands on macOS.
    ///
    /// The previous key name `mpris` is still accepted.
    #[serde(default = "default_true", alias = "mpris")]
    pub media_controls: bool,
    /// Advertise the daemon on the LAN via mDNS/Zeroconf (`_mpd._tcp`) so
    /// clients can auto-discover it. Matches MPD's `zeroconf_enabled`.
    #[serde(default = "default_true")]
    pub zeroconf_enabled: bool,
}

/// One `[[network.passwords]]` entry: a password string plus the
/// permissions it grants. Mirrors mpd.conf's `password "pw@perm1,perm2"`
/// directive, split into separate fields for TOML.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PasswordEntry {
    pub password: String,
    pub permissions: Vec<String>,
}

/// One `[[network.host_permissions]]` entry: a host (IP literal, optionally
/// with a CIDR prefix length) plus the permissions granted to clients
/// connecting from it. Mirrors mpd.conf's `host_permissions "host perms"`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HostPermission {
    pub host: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AudioConfig {
    #[serde(default = "default_output")]
    pub default_output: String,
    #[serde(default = "default_buffer_time")]
    pub buffer_time: u32,
    #[serde(default)]
    pub resampler_quality: ResamplerQuality,
    /// DSD over PCM mode: "no" (default), "yes", or "auto".
    #[serde(default)]
    pub dop: DopMode,
    /// macOS only: pause playback when the system default output device
    /// disappears while playing (e.g. Bluetooth headphones power off). Other
    /// media players pause as well; Linux and Windows ignore this key.
    #[serde(default = "default_true")]
    pub pause_on_device_loss: bool,
    /// Output device id (ALSA PCM name, e.g. "hw:CARD=1,DEV=0"). Unset/empty =
    /// system default. Set a raw `hw:` device for bit-perfect DoP, bypassing
    /// PipeWire/PulseAudio resampling.
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub replay_gain: ReplayGainMode,
    #[serde(default)]
    pub replay_gain_preamp: f32,
    #[serde(default)]
    pub replay_gain_missing_preamp: f32,
    #[serde(default)]
    pub volume_normalization: bool,
    #[serde(default)]
    pub crossfade: f32,
    #[serde(default = "default_mixramp_db")]
    pub mixramp_db: f32,
    #[serde(default)]
    pub mixramp_delay: f32,
    /// Put MPD into pause mode instead of starting playback after startup
    /// Default: false (auto-resume if was playing)
    #[serde(default)]
    pub restore_paused: bool,
    /// Keep the computer from suspending automatically while playing, with a
    /// systemd-logind idle inhibitor lock (Linux). Matches mpd.conf's
    /// `inhibit_idle`.
    #[serde(default)]
    pub inhibit_idle: bool,
    /// Global filter chain: names of `[[filter]]` blocks applied, in order, to
    /// every output that has no `filters` setting of its own. Empty (the
    /// default) leaves the audio path untouched.
    #[serde(default)]
    pub filters: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OutputConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub output_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub settings: toml::Table,
}

/// Look up a string-valued setting from a flattened TOML settings table,
/// trimmed and non-empty. Booleans/integers are stringified (for keys like
/// `dop`, `max_bitrate`). Returns `None` when absent or empty.
fn setting_str(table: &toml::Table, key: &str) -> Option<String> {
    match table.get(key) {
        Some(toml::Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        Some(toml::Value::Boolean(b)) => Some(b.to_string()),
        Some(toml::Value::Integer(i)) => Some(i.to_string()),
        _ => None,
    }
}

/// Parse a boolean setting from a flattened settings table: a TOML boolean,
/// an integer (`0` = false, anything else = true), or one of the strings
/// `true`/`false`/`yes`/`no`/`1`/`0`/`on`/`off` (case-insensitive). Returns
/// `default` when absent or unparsable.
fn setting_bool(table: &toml::Table, key: &str, default: bool) -> bool {
    match table.get(key) {
        Some(toml::Value::Boolean(b)) => *b,
        Some(toml::Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => true,
            "false" | "no" | "0" | "off" => false,
            _ => default,
        },
        Some(toml::Value::Integer(i)) => *i != 0,
        _ => default,
    }
}

impl OutputConfig {
    /// A synthesized default output (system audio via cpal). Used when no
    /// `[[output]]` blocks are configured.
    #[must_use]
    pub fn cpal_default() -> Self {
        Self {
            name: "Default Output".to_owned(),
            output_type: "cpal".to_owned(),
            enabled: true,
            settings: toml::Table::new(),
        }
    }

    /// Look up a string-valued setting from the flattened `[[output]]` table,
    /// trimmed and non-empty. Booleans/integers are stringified (for keys like
    /// `dop`). Returns `None` when absent or empty.
    #[must_use]
    pub fn setting_str(&self, key: &str) -> Option<String> {
        setting_str(&self.settings, key)
    }

    /// Look up a boolean setting (`yes`/`no`, `on`/`off`, `true`/`false`,
    /// `1`/`0`, or a TOML boolean/integer; case-insensitive). Returns `default`
    /// when absent or unparsable.
    #[must_use]
    pub fn setting_bool(&self, key: &str, default: bool) -> bool {
        setting_bool(&self.settings, key, default)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SourceConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub settings: toml::Table,
}

impl std::fmt::Debug for SourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceConfig")
            .field("name", &self.name)
            .field("source_type", &self.source_type)
            .field("enabled", &self.enabled)
            .field("settings", &"<redacted>")
            .finish()
    }
}

impl SourceConfig {
    /// Look up a string-valued setting from the flattened `[[source]]` table,
    /// trimmed and non-empty. Booleans/integers are stringified (for keys like
    /// `max_bitrate`). Returns `None` when absent or empty.
    #[must_use]
    pub fn setting_str(&self, key: &str) -> Option<String> {
        setting_str(&self.settings, key)
    }
}

/// `[[integration]]` block: a compile-time-registered integration plugin
/// (scrobbler, notifier, ...). Same shape as [`SourceConfig`].
#[derive(Clone, Deserialize, Serialize)]
pub struct IntegrationConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub integration_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub settings: toml::Table,
}

impl std::fmt::Debug for IntegrationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntegrationConfig")
            .field("name", &self.name)
            .field("integration_type", &self.integration_type)
            .field("enabled", &self.enabled)
            .field("settings", &"<redacted>")
            .finish()
    }
}

impl IntegrationConfig {
    /// Look up a string-valued setting (trimmed, non-empty; scalars are
    /// stringified). Returns `None` when absent or empty.
    #[must_use]
    pub fn setting_str(&self, key: &str) -> Option<String> {
        setting_str(&self.settings, key)
    }
}

/// `[[artwork]]` block: a compile-time-registered cover-art provider
/// (`type = "coverartarchive"`, ...). Same shape as [`IntegrationConfig`].
#[derive(Clone, Deserialize, Serialize)]
pub struct ArtworkConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub artwork_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub settings: toml::Table,
}

impl std::fmt::Debug for ArtworkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtworkConfig")
            .field("name", &self.name)
            .field("artwork_type", &self.artwork_type)
            .field("enabled", &self.enabled)
            .field("settings", &"<redacted>")
            .finish()
    }
}

impl ArtworkConfig {
    /// Look up a string-valued setting (trimmed, non-empty; scalars are
    /// stringified). Returns `None` when absent or empty.
    #[must_use]
    pub fn setting_str(&self, key: &str) -> Option<String> {
        setting_str(&self.settings, key)
    }

    /// Look up a boolean setting (`yes`/`no`, `on`/`off`, `true`/`false`,
    /// `1`/`0`, or a TOML boolean/integer; case-insensitive). Returns `default`
    /// when absent or unparsable.
    #[must_use]
    pub fn setting_bool(&self, key: &str, default: bool) -> bool {
        setting_bool(&self.settings, key, default)
    }
}

/// `[[filter]]` block: a compile-time-registered DSP filter plugin
/// (`normalize`, `equalizer`, `route`). `name` is what `[audio].filters` and
/// an `[[output]]`'s `filters` list refer to. Plugin settings are flattened
/// next to `name`/`type`/`enabled`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FilterConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub filter_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub settings: toml::Table,
}

/// Check a plugin settings table against the keys the plugin accepts.
///
/// Returns one human-readable message per unknown key (with a "did you
/// mean" hint when a close match exists). Never fatal: callers log these as
/// warnings. Values are never included in messages.
#[must_use]
pub fn unknown_setting_messages(
    kind: &str,
    name: &str,
    settings: &toml::Table,
    accepted: &[&'static str],
) -> Vec<String> {
    settings
        .keys()
        .filter(|k| !accepted.contains(&k.as_str()))
        .map(|key| match suggest(key, accepted) {
            Some(s) => {
                format!("unknown setting `{key}` in [[{kind}]] `{name}` (did you mean `{s}`?)")
            }
            None => format!("unknown setting `{key}` in [[{kind}]] `{name}`"),
        })
        .collect()
}

/// Where local files in `music_directory` are served from.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseMode {
    /// Scan `music_directory` into the database and serve it from there.
    #[default]
    Scan,
    /// Read `music_directory` live: directories are listed from disk and tags
    /// are read when a song is queued, with no scan and no watcher. `find`,
    /// `search` and `list` see no local files. Music sources still use the
    /// database.
    Filesystem,
    /// Mirror the database of another MPD server (`[database.proxy]`) instead
    /// of scanning, like MPD's `proxy` database plugin. Files are played from
    /// `music_directory`, which must hold the same tree as the server's.
    Proxy,
}

/// `[database.proxy]`: the server mirrored by [`DatabaseMode::Proxy`].
#[derive(Clone, Deserialize, Serialize)]
pub struct DatabaseProxyConfig {
    /// Host name or IP address.
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub password: Option<String>,
}

impl std::fmt::Debug for DatabaseProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseProxyConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DatabaseConfig {
    #[serde(default)]
    pub mode: DatabaseMode,
    /// Required by `mode = "proxy"`, ignored otherwise.
    #[serde(default)]
    pub proxy: Option<DatabaseProxyConfig>,
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default = "default_true")]
    pub filesystem_watch: bool,
    /// Maximum directory depth watched by the filesystem watcher, below
    /// `music_directory`. `None` (the default) is unlimited. Matches
    /// mpd.conf's `auto_update_depth` (mpd `src/db/update/InotifyUpdate.cxx`).
    #[serde(default)]
    pub auto_update_depth: Option<u32>,
    /// Hide a song from directory listings/`find`/`search` when it is the
    /// physical file underlying embedded-cue virtual tracks (see
    /// `[playlist].embedded_cue_as_directory`) -- it stays directly
    /// addressable/playable by its exact path. Matches mpd.conf's
    /// `hide_playlist_targets` (mpd default: yes;
    /// `SimpleDatabasePlugin.cxx`).
    #[serde(default = "default_true")]
    pub hide_playlist_targets: bool,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            mode: DatabaseMode::Scan,
            proxy: None,
            auto_update: true,
            filesystem_watch: true,
            auto_update_depth: None,
            hide_playlist_targets: true,
        }
    }
}

/// Playlist-plugin-style settings (mpd.conf `playlist_plugin { ... }`
/// blocks), currently limited to the one plugin this fork implements.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct PlaylistConfig {
    /// Show a FLAC's embedded `CUESHEET` (text comment or binary block --
    /// see `rmpd_library::embedded_cue`) as a browsable virtual directory of
    /// per-track songs during library scans. Mirrors mpd.conf's
    /// `playlist_plugin "embcue"/"flac" { as_directory "yes" }` (mpd
    /// default for those plugins: no -- stock MPD never scans an embedded
    /// cue sheet into its database at all; rmpd defaults this to `true`
    /// instead as an intentional deviation, since browsing/searching the
    /// per-track split is the whole point of this feature. Set to `false`
    /// for MPD-parity: `false` only stops the scanner from creating the
    /// virtual rows -- `load`/`listplaylist(info)` on the file still expand
    /// it into range-restricted tracks, matching MPD's `embcue`/`flac`
    /// playlist plugins exactly regardless of this setting.
    #[serde(default = "default_true")]
    pub embedded_cue_as_directory: bool,
}

impl Default for PlaylistConfig {
    fn default() -> Self {
        Self {
            embedded_cue_as_directory: true,
        }
    }
}

const fn default_stream_timeout_ms() -> u64 {
    5000
}

/// `[stream]`: HTTP(S) radio input settings (Mopidy `[stream]` equivalent).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StreamConfig {
    /// Connect and per-read timeout, in milliseconds. Default 5000.
    #[serde(default = "default_stream_timeout_ms")]
    pub timeout_ms: u64,
    /// `fnmatch`-style globs (`*`, `?`, `[abc]`); a stream whose URL matches
    /// any of them has its ICY `StreamTitle` ignored (some stations send
    /// advertising or garbage in-band metadata).
    #[serde(default)]
    pub metadata_blacklist: Vec<String>,
    /// Optional HTTP proxy for all stream and playlist requests
    /// (`[stream.proxy]`).
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    /// Optional ceiling for HLS adaptive streams, in bits per second (the
    /// unit of the playlist `BANDWIDTH` attribute). The best variant not
    /// exceeding it is played; when every variant exceeds it the lowest one
    /// is used. Unset: the best audio-only variant (lowest overall when the
    /// playlist has no audio-only variant).
    #[serde(default)]
    pub hls_max_bandwidth: Option<u64>,
    /// The orfd daemon that serves `slsk://` URIs (`[stream.soulseek]`). Without it
    /// such URIs cannot be opened.
    #[serde(default)]
    pub soulseek: Option<SoulseekStreamConfig>,
}

/// `[stream.soulseek]`: where to ask an orfd daemon for Soulseek streams.
#[derive(Clone, Deserialize, Serialize)]
pub struct SoulseekStreamConfig {
    /// The daemon's URL, e.g. `http://127.0.0.1:5030`.
    pub url: String,
    /// The daemon's API key (`X-API-Key`); none when it runs without authentication.
    #[serde(default)]
    pub api_key: Option<String>,
}

impl std::fmt::Debug for SoulseekStreamConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoulseekStreamConfig")
            .field("url", &self.url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            timeout_ms: default_stream_timeout_ms(),
            metadata_blacklist: Vec::new(),
            proxy: None,
            hls_max_bandwidth: None,
            soulseek: None,
        }
    }
}

/// `[stream.proxy]`: HTTP proxy used for stream requests.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct ProxyConfig {
    /// Proxy URL, e.g. `http://proxy.example:3128`.
    #[serde(default)]
    pub url: String,
    /// Optional basic-auth user name.
    #[serde(default)]
    pub username: Option<String>,
    /// Optional basic-auth password.
    #[serde(default)]
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxyConfig {
    // The URL may embed credentials and the password is a secret: never print them.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("url", &"<redacted>")
            .field("username", &self.username.as_ref().map(|_| "<redacted>"))
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
    Auto,
}

impl ReplayGainMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Track => "track",
            Self::Album => "album",
            Self::Auto => "auto",
        }
    }

    pub fn parse_mode(s: &str) -> Self {
        match s {
            "track" => Self::Track,
            "album" => Self::Album,
            "auto" => Self::Auto,
            _ => Self::Off,
        }
    }
}

impl std::fmt::Display for ReplayGainMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResamplerQuality {
    SincBest,
    #[default]
    SincMedium,
    SincFast,
    Linear,
}

/// DSD over PCM (DoP) policy for DSD sources.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DopMode {
    /// Always convert DSD to PCM. Works on any DAC. Default.
    #[default]
    No,
    /// Always attempt native DSD via DoP. Needs a DoP-capable DAC over a
    /// bit-perfect path — set `audio.device` to a raw `hw:` device.
    Yes,
    /// Use DoP only when an explicit output `device` is configured (assumed a
    /// dedicated DAC); otherwise convert to PCM.
    Auto,
}

/// Where a loaded [`Config`] came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// Loaded from an existing file.
    File(Utf8PathBuf),
    /// No config existed; this file was written from the template, then loaded.
    Generated(Utf8PathBuf),
    /// No config file used (none found and generation skipped/failed, or `no_config`).
    Defaults,
}

/// Severity of a [`Diagnostic`] produced while loading a config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagLevel {
    Info,
    Warn,
}

/// A single human-readable note produced while discovering/parsing a config.
/// The caller is expected to log these through `tracing` once logging is
/// initialized (`discover` itself never logs).
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub level: DiagLevel,
    pub message: String,
}

impl Diagnostic {
    fn warn(message: impl Into<String>) -> Self {
        Self {
            level: DiagLevel::Warn,
            message: message.into(),
        }
    }

    fn info(message: impl Into<String>) -> Self {
        Self {
            level: DiagLevel::Info,
            message: message.into(),
        }
    }
}

/// The result of [`Config::discover`]: the parsed config, where it came from,
/// and every diagnostic produced along the way.
#[derive(Debug, Clone)]
pub struct ConfigLoad {
    pub config: Config,
    pub source: ConfigSource,
    pub diagnostics: Vec<Diagnostic>,
}

/// Options controlling [`Config::discover`]'s search behavior.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoverOptions {
    /// Write a starter config when none is found.
    pub generate_if_missing: bool,
    /// Skip file discovery entirely (MPD's `--no-config`).
    pub no_config: bool,
}

// Default value functions

/// Join `rel` onto the user's home directory. Used only as a fallback when the
/// XDG lookup fails (headless systems without `xdg-user-dirs`), so the result
/// must still be an absolute, usable path rather than a literal `~/…`.
fn home_join(rel: &str) -> Utf8PathBuf {
    dirs::home_dir()
        .and_then(|p| Utf8PathBuf::try_from(p).ok())
        .map_or_else(|| Utf8PathBuf::from(rel), |home| home.join(rel))
}

fn default_music_dir() -> Utf8PathBuf {
    // Honor $XDG_MUSIC_DIR (e.g. ~/Musica) when set, else fall back to ~/Music.
    dirs::audio_dir()
        .and_then(|p| Utf8PathBuf::try_from(p).ok())
        .unwrap_or_else(|| home_join("Music"))
}

fn default_playlist_dir() -> Utf8PathBuf {
    dirs::config_dir()
        .map(|p| p.join("rmpd/playlists"))
        .and_then(|p| Utf8PathBuf::try_from(p).ok())
        .unwrap_or_else(|| home_join(".config/rmpd/playlists"))
}

fn default_db_file() -> Utf8PathBuf {
    dirs::config_dir()
        .map(|p| p.join("rmpd/database.db"))
        .and_then(|p| Utf8PathBuf::try_from(p).ok())
        .unwrap_or_else(|| home_join(".config/rmpd/database.db"))
}

/// Pure core of the state-file default so it can be tested without touching
/// the process environment or the real home directory.
///
/// Returns `(preferred, legacy)`:
/// - `preferred` is `<state dir>/rmpd/state` (`$STATE_DIRECTORY/state` when
///   systemd provides one via `StateDirectory=`, otherwise
///   `$XDG_STATE_HOME/rmpd/state`, falling back to `~/.local/state`), or the
///   legacy location on platforms with no notion of a state directory;
/// - `legacy` is `<config dir>/rmpd/state`, where earlier rmpd releases kept
///   the file.
fn state_file_candidates(
    systemd_state_dir: Option<&str>,
    state_dir: Option<std::path::PathBuf>,
    config_dir: Option<std::path::PathBuf>,
) -> (Utf8PathBuf, Utf8PathBuf) {
    let legacy = config_dir
        .map(|p| p.join("rmpd/state"))
        .and_then(|p| Utf8PathBuf::try_from(p).ok())
        .unwrap_or_else(|| home_join(".config/rmpd/state"));

    // systemd(1) passes a ':'-separated list; like MPD's GetAppStateDir() use
    // the first entry.
    let from_systemd = systemd_state_dir
        .and_then(|s| s.split(':').next())
        .filter(|s| !s.is_empty())
        .map(|s| Utf8PathBuf::from(s).join("state"));
    let preferred = from_systemd
        .or_else(|| {
            state_dir
                .map(|p| p.join("rmpd/state"))
                .and_then(|p| Utf8PathBuf::try_from(p).ok())
        })
        .unwrap_or_else(|| legacy.clone());
    (preferred, legacy)
}

/// Pick the default state file: `preferred` unless only the `legacy` file
/// exists, in which case keep using it so upgrading does not silently drop
/// the saved queue/playback state.
fn choose_state_file(preferred: Utf8PathBuf, legacy: Utf8PathBuf) -> Utf8PathBuf {
    if !preferred.exists() && legacy.exists() {
        legacy
    } else {
        preferred
    }
}

fn current_state_file_candidates() -> (Utf8PathBuf, Utf8PathBuf) {
    state_file_candidates(
        std::env::var("STATE_DIRECTORY").ok().as_deref(),
        dirs::state_dir(),
        dirs::config_dir(),
    )
}

/// Default `state_file` (MPD 0.25 follows `$XDG_STATE_HOME` for state). Kept
/// at the legacy `$XDG_CONFIG_HOME/rmpd/state` while only that file exists;
/// [`Config`] reports it with an info diagnostic when that happens.
fn default_state_file() -> Utf8PathBuf {
    let (preferred, legacy) = current_state_file_candidates();
    choose_state_file(preferred, legacy)
}

fn default_log_level() -> String {
    "info".to_owned()
}

fn default_charset() -> String {
    "UTF-8".to_owned()
}

const fn default_state_file_interval() -> u64 {
    120
}

const fn default_max_playlist_length() -> usize {
    16384
}

const fn default_history_length() -> usize {
    1000
}

const fn default_max_probe_depth() -> u32 {
    16 * 1024 * 1024
}

fn default_bind_address() -> String {
    "127.0.0.1".to_owned()
}

const fn default_port() -> u16 {
    6600
}

const fn default_max_connections() -> usize {
    100
}

const fn default_connection_timeout() -> u64 {
    60
}

const fn default_max_command_list_size() -> usize {
    16 * 1024 * 1024
}

const fn default_max_output_buffer_size() -> usize {
    8 * 1024 * 1024
}

fn default_zeroconf_name() -> String {
    "rmpd@%h".to_owned()
}

fn default_output() -> String {
    "default".to_owned()
}

fn default_buffer_time() -> u32 {
    500
}

fn default_mixramp_db() -> f32 {
    0.0
}

fn default_true() -> bool {
    true
}

// Known-key schema for the unknown-key/removed-key lint pass. `[[output]]`
// and `[[source]]` tables use `#[serde(flatten)]` for backend-specific
// settings and are intentionally not covered here beyond `name`/`type`.

const KNOWN_SECTIONS: &[&str] = &[
    "general",
    "network",
    "audio",
    "output",
    "source",
    "integration",
    "artwork",
    "filter",
    "database",
    "playlist",
    "stream",
];

const GENERAL_KEYS: &[&str] = &[
    "music_directory",
    "playlist_directory",
    "db_file",
    "state_file",
    "state_file_interval",
    "log_level",
    "log_file",
    "follow_inside_symlinks",
    "follow_outside_symlinks",
    "follow_symlinks",
    "filesystem_charset",
    "max_playlist_length",
    "history_length",
    "save_absolute_paths_in_playlists",
    "metadata_to_use",
    "max_probe_depth",
];

const NETWORK_KEYS: &[&str] = &[
    "bind_address",
    "port",
    "unix_socket",
    "max_connections",
    "connection_timeout",
    "password",
    "passwords",
    "default_permissions",
    "local_permissions",
    "host_permissions",
    "max_command_list_size",
    "max_output_buffer_size",
    "zeroconf_name",
    "media_controls",
    "mpris", // still accepted through the serde alias
    "zeroconf_enabled",
];

const AUDIO_KEYS: &[&str] = &[
    "default_output",
    "buffer_time",
    "resampler_quality",
    "dop",
    "device",
    "replay_gain",
    "replay_gain_preamp",
    "replay_gain_missing_preamp",
    "volume_normalization",
    "crossfade",
    "mixramp_db",
    "mixramp_delay",
    "restore_paused",
    "inhibit_idle",
    "filters",
    "pause_on_device_loss",
];

const DATABASE_KEYS: &[&str] = &[
    "mode",
    "proxy",
    "auto_update",
    "filesystem_watch",
    "auto_update_depth",
    "hide_playlist_targets",
];

const DATABASE_PROXY_KEYS: &[&str] = &["host", "port", "password"];

const PLAYLIST_KEYS: &[&str] = &["embedded_cue_as_directory"];

const STREAM_KEYS: &[&str] = &[
    "timeout_ms",
    "metadata_blacklist",
    "proxy",
    "hls_max_bandwidth",
    "soulseek",
];

const SOULSEEK_STREAM_KEYS: &[&str] = &["url", "api_key"];

const PROXY_KEYS: &[&str] = &["url", "username", "password"];

/// Levenshtein edit distance between two strings (two-row DP, no allocation
/// beyond the two rows).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr: Vec<usize> = vec![0; b.len() + 1];

    for i in 1..=a.len() {
        curr[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Whether an unrecognized config key plausibly means to configure client
/// authentication or the listen address.
fn looks_like_auth_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("pass")
        || key.contains("perm")
        || key.starts_with("bind")
        || suggest(&key, NETWORK_KEYS)
            .is_some_and(|k| k.contains("pass") || k.contains("perm") || k.starts_with("bind"))
}

/// The closest entry in `known` to `key`, if within edit distance 2.
fn suggest(key: &str, known: &[&'static str]) -> Option<&'static str> {
    known
        .iter()
        .copied()
        .map(|k| (k, edit_distance(key, k)))
        .filter(|(_, d)| *d <= 2)
        .min_by_key(|(_, d)| *d)
        .map(|(k, _)| k)
}

/// Explanation for a config key that was deliberately removed (parsed but
/// never read), keyed by `(section, key)`.
fn removed_key_reason(section: &str, key: &str) -> Option<&'static str> {
    match (section, key) {
        ("audio", "gapless") => Some("gapless playback is always enabled"),
        ("database", "cache_size") => Some("it had no effect"),
        ("database", "fts_enabled") => Some("it had no effect"),
        _ => None,
    }
}

/// mpd.conf-style bare top-level key -> rmpd migration hint message.
fn mpd_migration_hint(key: &str) -> Option<String> {
    let target: Option<(&str, &str)> = match key {
        "music_directory" => Some(("general", "music_directory")),
        "playlist_directory" => Some(("general", "playlist_directory")),
        "db_file" => Some(("general", "db_file")),
        "state_file" => Some(("general", "state_file")),
        "bind_to_address" => Some(("network", "bind_address")),
        "port" => Some(("network", "port")),
        "password" => Some(("network", "password")),
        "max_connections" => Some(("network", "max_connections")),
        "connection_timeout" => Some(("network", "connection_timeout")),
        "filesystem_charset" => Some(("general", "filesystem_charset")),
        "follow_inside_symlinks" => Some(("general", "follow_inside_symlinks")),
        "follow_outside_symlinks" => Some(("general", "follow_outside_symlinks")),
        "auto_update" => Some(("database", "auto_update")),
        "auto_update_depth" => Some(("database", "auto_update_depth")),
        "replaygain" => Some(("audio", "replay_gain")),
        "inhibit_idle" => Some(("audio", "inhibit_idle")),
        "volume_normalization" => Some(("audio", "volume_normalization")),
        "state_file_interval" => Some(("general", "state_file_interval")),
        "log_file" => Some(("general", "log_file")),
        "max_playlist_length" => Some(("general", "max_playlist_length")),
        "save_absolute_paths_in_playlists" => Some(("general", "save_absolute_paths_in_playlists")),
        "metadata_to_use" => Some(("general", "metadata_to_use")),
        "max_command_list_size" => Some(("network", "max_command_list_size")),
        "max_output_buffer_size" => Some(("network", "max_output_buffer_size")),
        "zeroconf_name" => Some(("network", "zeroconf_name")),
        "default_permissions" => Some(("network", "default_permissions")),
        "local_permissions" => Some(("network", "local_permissions")),
        "host_permissions" => Some(("network", "host_permissions")),
        "pid_file" => {
            return Some(
                "`pid_file` is mpd.conf syntax; rmpd daemonizes via the `--daemonize` flag and writes no pid file, so there is no config equivalent"
                    .to_owned(),
            );
        }
        "audio_output" => {
            return Some(
                "`audio_output` is mpd.conf syntax; rmpd uses one or more `[[output]]` tables instead"
                    .to_owned(),
            );
        }
        "zeroconf_enabled" => Some(("network", "zeroconf_enabled")),
        _ => None,
    };
    target.map(|(section, rmpd_key)| {
        format!("`{key}` is mpd.conf syntax; rmpd uses `{rmpd_key}` in the `[{section}]` section")
    })
}

/// Applies the deprecated `general.follow_symlinks` config key: rmpd used a
/// single flag before splitting it into `follow_inside_symlinks`/
/// `follow_outside_symlinks` (mirroring mpd's own two independent options,
/// mpd `src/db/update/Config.cxx`). If present, the old key sets both new
/// flags and a deprecation diagnostic is recorded. `follow_symlinks` is no
/// longer a `GeneralConfig` field, so this re-parses the raw TOML rather
/// than relying on serde.
fn apply_follow_symlinks_alias(
    content: &str,
    config: &mut Config,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Ok(toml::Value::Table(root)) = toml::from_str::<toml::Value>(content) else {
        return;
    };
    let Some(toml::Value::Table(general)) = root.get("general") else {
        return;
    };
    if let Some(toml::Value::Boolean(v)) = general.get("follow_symlinks") {
        config.general.follow_inside_symlinks = *v;
        config.general.follow_outside_symlinks = *v;
        diagnostics.push(Diagnostic::warn(
            "general.follow_symlinks is deprecated; use general.follow_inside_symlinks and general.follow_outside_symlinks instead",
        ));
    }
}

fn lint_section(
    section: &str,
    value: &toml::Value,
    known: &[&'static str],
    out: &mut Vec<Diagnostic>,
) {
    let toml::Value::Table(table) = value else {
        return;
    };
    for key in table.keys() {
        if known.contains(&key.as_str()) {
            continue;
        }
        if let Some(reason) = removed_key_reason(section, key) {
            out.push(Diagnostic::warn(format!(
                "config key `{section}.{key}` was removed: {reason}"
            )));
            continue;
        }
        out.push(Diagnostic::warn(match suggest(key, known) {
            Some(s) => format!("unknown config key `{section}.{key}` (did you mean `{s}`?)"),
            None => format!("unknown config key `{section}.{key}`"),
        }));
    }
}

fn lint_tables(section: &str, value: &toml::Value, out: &mut Vec<Diagnostic>) {
    let toml::Value::Array(items) = value else {
        return;
    };
    for item in items {
        let toml::Value::Table(table) = item else {
            continue;
        };
        let has_name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_type = table
            .get("type")
            .and_then(toml::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_name {
            out.push(Diagnostic::warn(format!(
                "a `[[{section}]]` table is missing a non-empty `name`"
            )));
        }
        if !has_type {
            out.push(Diagnostic::warn(format!(
                "a `[[{section}]]` table is missing a non-empty `type`"
            )));
        }
    }
}

/// `true` for an IP literal, optionally with a `/prefix` length in range for
/// its address family.
fn is_ip_or_cidr(s: &str) -> bool {
    match s.split_once('/') {
        None => s.parse::<std::net::IpAddr>().is_ok(),
        Some((addr, prefix)) => {
            let Ok(addr) = addr.parse::<std::net::IpAddr>() else {
                return false;
            };
            let max = if addr.is_ipv4() { 32 } else { 128 };
            prefix.bytes().all(|b| b.is_ascii_digit())
                && prefix.parse::<u8>().is_ok_and(|n| n <= max)
        }
    }
}

fn to_utf8(path: &Path) -> Utf8PathBuf {
    Utf8PathBuf::from_path_buf(path.to_path_buf())
        .unwrap_or_else(|p| Utf8PathBuf::from(p.to_string_lossy().into_owned()))
}

impl Config {
    /// Search locations for a config file, in priority order, restricted to
    /// candidates this system can actually resolve (e.g. `dirs::config_dir()`
    /// is skipped when unavailable). Mirrors MPD's own search order:
    /// `$XDG_CONFIG_HOME/mpd/mpd.conf`, `~/.mpdconf`, `~/.mpd/mpd.conf`.
    #[must_use]
    pub fn search_paths() -> Vec<Utf8PathBuf> {
        let mut paths = Vec::new();
        if let Some(p) = dirs::config_dir()
            .map(|p| p.join("rmpd/rmpd.toml"))
            .and_then(|p| Utf8PathBuf::try_from(p).ok())
        {
            paths.push(p);
        }
        if let Some(home) = dirs::home_dir().and_then(|p| Utf8PathBuf::try_from(p).ok()) {
            paths.push(home.join(".rmpd.toml"));
            paths.push(home.join(".rmpd/rmpd.toml"));
        }
        paths.push(Utf8PathBuf::from("/etc/rmpd/rmpd.toml"));
        paths
    }

    /// The starter config template, also the single source of truth for
    /// `rmpd.toml` at the repository root: there is exactly one copy of the
    /// starter config in the tree.
    #[must_use]
    pub fn template_toml() -> &'static str {
        include_str!("../../rmpd.toml")
    }

    /// Writes the template to `path`, creating parent directories as needed.
    /// Errs if `path` already exists so a real user file is never clobbered.
    pub fn write_template(path: &Path) -> Result<()> {
        if path.exists() {
            return Err(RmpdError::Config(format!(
                "refusing to overwrite existing config file {}",
                path.display()
            )));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                RmpdError::Config(format!(
                    "failed to create config directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        std::fs::write(path, Self::template_toml()).map_err(|e| {
            RmpdError::Config(format!("failed to write config {}: {e}", path.display()))
        })?;
        Ok(())
    }

    /// Discover and load the effective config.
    ///
    /// - `explicit` (e.g. from `--config`) is authoritative: a missing,
    ///   unreadable, or unparseable explicit file is a hard error and is
    ///   never silently substituted with defaults.
    /// - Otherwise, with `opts.no_config`, no filesystem search happens at
    ///   all and built-in defaults are used.
    /// - Otherwise the first existing entry of [`Self::search_paths`] wins.
    ///   If none exist and `opts.generate_if_missing`, a starter config is
    ///   written to `search_paths()[0]` and then loaded. If that generation
    ///   fails (read-only filesystem, no resolvable home/XDG directory), a
    ///   `Warn` diagnostic is emitted and defaults are used instead.
    ///
    /// This never logs through `tracing` itself: every message is returned in
    /// `ConfigLoad::diagnostics` so the caller can initialize logging at the
    /// config-specified level first, then replay them.
    pub fn discover(explicit: Option<&Path>, opts: DiscoverOptions) -> Result<ConfigLoad> {
        if let Some(path) = explicit {
            let (config, diagnostics) = Self::load_file(path)?;
            return Ok(ConfigLoad {
                config,
                source: ConfigSource::File(to_utf8(path)),
                diagnostics,
            });
        }

        if opts.no_config {
            return Self::defaults_load(Vec::new());
        }

        let candidates = Self::search_paths();
        for candidate in &candidates {
            if candidate.exists() {
                let (config, diagnostics) = Self::load_file(candidate.as_std_path())?;
                return Ok(ConfigLoad {
                    config,
                    source: ConfigSource::File(candidate.clone()),
                    diagnostics,
                });
            }
        }

        if opts.generate_if_missing
            && let Some(target) = candidates.first()
        {
            if let Err(e) = Self::write_template(target.as_std_path()) {
                return Self::defaults_load(vec![Diagnostic::warn(format!(
                    "could not generate starter config at {target}: {e}"
                ))]);
            }
            return match Self::load_file(target.as_std_path()) {
                Ok((config, diagnostics)) => Ok(ConfigLoad {
                    config,
                    source: ConfigSource::Generated(target.clone()),
                    diagnostics,
                }),
                Err(e) => Self::defaults_load(vec![Diagnostic::warn(format!(
                    "generated config at {target} failed to load: {e}"
                ))]),
            };
        }

        Self::defaults_load(Vec::new())
    }

    fn defaults_load(mut diagnostics: Vec<Diagnostic>) -> Result<ConfigLoad> {
        let mut config = Self::default();
        config.expand_paths(&mut diagnostics, None);
        config.push_state_file_notice(&mut diagnostics);
        config.ensure_directories();
        Self::validate_and_normalize(&mut config, &mut diagnostics)?;
        Ok(ConfigLoad {
            config,
            source: ConfigSource::Defaults,
            diagnostics,
        })
    }

    /// Reads and parses `path`, lints it for unknown/removed keys, expands
    /// paths, ensures directories, and validates/normalizes values.
    fn load_file(path: &Path) -> Result<(Self, Vec<Diagnostic>)> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            RmpdError::Config(format!("failed to read config {}: {e}", path.display()))
        })?;
        Self::load_content(&content, &path.display().to_string(), path.parent())
    }

    /// Same as [`Self::load_file`] for already-read TOML; `label` names the
    /// origin in parse errors. Relative paths in the config resolve against
    /// `base_dir` (the config file's directory), or the current directory
    /// when `None`.
    pub(crate) fn load_content(
        content: &str,
        label: &str,
        base_dir: Option<&Path>,
    ) -> Result<(Self, Vec<Diagnostic>)> {
        let content = content.to_owned();
        let mut config: Config = toml::from_str(&content)
            .map_err(|e| RmpdError::Config(format!("failed to parse config {label}: {e}")))?;

        if let Some(msg) = Self::auth_key_errors(&content) {
            return Err(RmpdError::Config(format!("invalid config {label}: {msg}")));
        }
        let mut diagnostics = Self::lint(&content);
        apply_follow_symlinks_alias(&content, &mut config, &mut diagnostics);
        config.expand_paths(&mut diagnostics, base_dir);
        config.push_state_file_notice(&mut diagnostics);
        config.ensure_directories();
        Self::validate_and_normalize(&mut config, &mut diagnostics)?;
        Ok((config, diagnostics))
    }

    /// Hard error for an unknown or misplaced key that looks like an access
    /// control setting (`password`, `*_permissions`, `bind*`). Such a typo
    /// would otherwise leave the daemon silently open to every client, so it
    /// must not degrade to a warning like other unknown keys.
    fn auth_key_errors(content: &str) -> Option<String> {
        let Ok(toml::Value::Table(root)) = toml::from_str::<toml::Value>(content) else {
            return None;
        };
        let mut problems = Vec::new();

        for (key, value) in &root {
            match value {
                toml::Value::Table(table) => {
                    let known = match key.as_str() {
                        "network" => NETWORK_KEYS,
                        "general" => GENERAL_KEYS,
                        _ => continue,
                    };
                    for k in table.keys() {
                        if !known.contains(&k.as_str()) && looks_like_auth_key(k) {
                            problems.push(match suggest(k, NETWORK_KEYS) {
                                Some(s) if key == "network" => {
                                    format!("unknown key `{key}.{k}` (did you mean `{s}`?)")
                                }
                                _ => format!("unknown key `{key}.{k}`; access control settings belong in `[network]`"),
                            });
                        }
                    }
                }
                _ if looks_like_auth_key(key) => problems.push(
                    mpd_migration_hint(key)
                        .unwrap_or_else(|| format!("unknown top-level key `{key}`")),
                ),
                _ => {}
            }
        }

        if problems.is_empty() {
            None
        } else {
            Some(format!(
                "{} (refusing to start: an ignored access-control setting would leave the daemon unprotected)",
                problems.join("; ")
            ))
        }
    }

    /// Parses `content` as raw TOML and walks it against the known
    /// section/key schema, producing a `Warn` diagnostic for every
    /// unrecognized, removed, or mpd.conf-style key. Never fatal: a typo must
    /// not stop a headless music daemon, but it must be loudly reported.
    fn lint(content: &str) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let Ok(toml::Value::Table(root)) = toml::from_str::<toml::Value>(content) else {
            return diagnostics;
        };

        for (key, value) in &root {
            match key.as_str() {
                "general" => lint_section("general", value, GENERAL_KEYS, &mut diagnostics),
                "network" => lint_section("network", value, NETWORK_KEYS, &mut diagnostics),
                "audio" => lint_section("audio", value, AUDIO_KEYS, &mut diagnostics),
                "database" => {
                    lint_section("database", value, DATABASE_KEYS, &mut diagnostics);
                    if let Some(proxy) = value.get("proxy") {
                        lint_section(
                            "database.proxy",
                            proxy,
                            DATABASE_PROXY_KEYS,
                            &mut diagnostics,
                        );
                    }
                }
                "playlist" => lint_section("playlist", value, PLAYLIST_KEYS, &mut diagnostics),
                "stream" => {
                    lint_section("stream", value, STREAM_KEYS, &mut diagnostics);
                    if let toml::Value::Table(table) = value
                        && let Some(proxy) = table.get("proxy")
                    {
                        lint_section("stream.proxy", proxy, PROXY_KEYS, &mut diagnostics);
                    }
                    if let toml::Value::Table(table) = value
                        && let Some(soulseek) = table.get("soulseek")
                    {
                        lint_section(
                            "stream.soulseek",
                            soulseek,
                            SOULSEEK_STREAM_KEYS,
                            &mut diagnostics,
                        );
                    }
                }
                "output" => lint_tables("output", value, &mut diagnostics),
                "source" => lint_tables("source", value, &mut diagnostics),
                "integration" => lint_tables("integration", value, &mut diagnostics),
                "artwork" => lint_tables("artwork", value, &mut diagnostics),
                "filter" => lint_tables("filter", value, &mut diagnostics),
                "decoder" => diagnostics.push(Diagnostic::warn(
                    "config section `[decoder]` was removed: decoders are selected at build time",
                )),
                _ => {
                    if matches!(value, toml::Value::Table(_)) {
                        diagnostics.push(Diagnostic::warn(match suggest(key, KNOWN_SECTIONS) {
                            Some(s) => {
                                format!("unknown config section `[{key}]` (did you mean `[{s}]`?)")
                            }
                            None => format!("unknown config section `[{key}]`"),
                        }));
                    } else if let Some(hint) = mpd_migration_hint(key) {
                        diagnostics.push(Diagnostic::warn(hint));
                    } else {
                        diagnostics.push(Diagnostic::warn(format!("unknown config key `{key}`")));
                    }
                }
            }
        }
        diagnostics
    }

    /// Effective DoP mode. Prefers `[audio].dop`; if that is the default `No`,
    /// falls back to the first enabled `[[output]]` block's `dop` setting
    /// (MPD's `audio_output { dop "yes" }`).
    #[must_use]
    pub fn dop_mode(&self) -> DopMode {
        if self.audio.dop != DopMode::No {
            return self.audio.dop;
        }
        for out in &self.output {
            if !out.enabled {
                continue;
            }
            if out.setting_bool("dop", false) {
                return DopMode::Yes;
            }
        }
        DopMode::No
    }

    /// Effective output device id. Prefers `[audio].device`; otherwise the first
    /// enabled `[[output]]` block's `device` setting (MPD's
    /// `audio_output { device "hw:0,0" }`). Returns `None` for the system default.
    #[must_use]
    pub fn output_device(&self) -> Option<String> {
        if let Some(dev) = self
            .audio
            .device
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(dev.to_owned());
        }
        for out in &self.output {
            if !out.enabled {
                continue;
            }
            let dev = out
                .settings
                .get("device")
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(dev) = dev {
                return Some(dev.to_owned());
            }
        }
        None
    }

    /// Expands `~`/`$XDG_*` prefixes and makes every path absolute, resolving
    /// relative ones against `base_dir` (the config file's directory; the
    /// current directory when `None`). The daemon may `chdir("/")` when
    /// daemonizing, so a relative path must not survive loading.
    fn expand_paths(&mut self, diagnostics: &mut Vec<Diagnostic>, base_dir: Option<&Path>) {
        use crate::path::expand_path;

        let base: Utf8PathBuf = base_dir
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf()))
            .or_else(|| std::env::current_dir().ok())
            .map(|d| to_utf8(&d))
            .unwrap_or_default();

        // `~` and MPD's `$XDG_*`/`$HOME` prefixes (src/config/Path.cxx).
        let mut expand = |name: &str, path: &mut Utf8PathBuf| {
            let (expanded, err) = expand_path(path);
            if let Some(err) = err {
                diagnostics.push(Diagnostic::warn(format!(
                    "cannot expand {name} = {path:?}: {err}"
                )));
            }
            *path = if expanded.as_str().is_empty() || expanded.is_absolute() {
                expanded
            } else {
                base.join(expanded)
            };
        };

        expand("music_directory", &mut self.general.music_directory);
        expand("playlist_directory", &mut self.general.playlist_directory);
        expand("db_file", &mut self.general.db_file);
        expand("state_file", &mut self.general.state_file);
        if let Some(p) = self.general.log_file.as_mut() {
            expand("log_file", p);
        }
        if let Some(p) = self.network.unix_socket.as_mut() {
            expand("unix_socket", p);
        }
    }

    /// Info diagnostic when the effective `state_file` is the pre-XDG-state
    /// default location (see [`default_state_file`]).
    fn push_state_file_notice(&self, diagnostics: &mut Vec<Diagnostic>) {
        let (preferred, legacy) = current_state_file_candidates();
        if preferred != legacy && self.general.state_file == legacy {
            diagnostics.push(Diagnostic::info(format!(
                "using existing state file {legacy}; the default is now {preferred} \
                 (move the file there, or set `state_file`, to silence this)"
            )));
        }
    }

    /// Create the directories referenced by the config entries if they do not
    /// already exist. This covers the `playlist_directory` itself and the
    /// parent directories of `db_file` and `state_file`. The `music_directory`
    /// is intentionally left alone: a missing library directory is reported as
    /// a diagnostic rather than created, since it must be supplied by the user.
    fn ensure_directories(&self) {
        let mut dirs: Vec<&camino::Utf8Path> = vec![self.general.playlist_directory.as_path()];
        dirs.extend(self.general.db_file.parent());
        dirs.extend(self.general.state_file.parent());

        for dir in dirs {
            if dir.as_str().is_empty() || dir.exists() {
                continue;
            }
            if let Err(e) = std::fs::create_dir_all(dir) {
                tracing::warn!("failed to create directory {dir}: {e}");
            }
        }
    }

    /// Validates values that would make the daemon unusable (hard errors),
    /// and clamps/normalizes everything else while recording a `Warn`
    /// diagnostic. Mirrors MPD, which logs and degrades on most bad values
    /// rather than refusing to start.
    fn validate_and_normalize(config: &mut Self, diagnostics: &mut Vec<Diagnostic>) -> Result<()> {
        if config.network.max_connections == 0 {
            return Err(RmpdError::Config(
                "network.max_connections must be greater than 0 (0 accepts no clients)".to_owned(),
            ));
        }
        if config.network.port == 0 {
            return Err(RmpdError::Config("network.port must be nonzero".to_owned()));
        }
        if config.network.connection_timeout == 0 {
            return Err(RmpdError::Config(
                "network.connection_timeout must be greater than 0 (0 would time out every connection instantly)".to_owned(),
            ));
        }

        if config.database.mode == DatabaseMode::Proxy
            && config
                .database
                .proxy
                .as_ref()
                .is_none_or(|p| p.host.trim().is_empty())
        {
            return Err(RmpdError::Config(
                "database.mode = \"proxy\" needs the server to mirror: set `host` in [database.proxy]"
                    .to_owned(),
            ));
        }

        const VALID_PERMISSIONS: &[&str] = &["read", "add", "control", "admin", "player"];
        fn validate_permission_list(key: &str, permissions: &[String]) -> Result<()> {
            for p in permissions {
                if !VALID_PERMISSIONS.contains(&p.as_str()) {
                    return Err(RmpdError::Config(format!(
                        "{key} contains invalid permission {p:?}; valid permissions are read, add, control, admin, player"
                    )));
                }
            }
            Ok(())
        }

        for (i, entry) in config.network.passwords.iter().enumerate() {
            if entry.password.is_empty() {
                return Err(RmpdError::Config(format!(
                    "network.passwords[{i}].password must not be empty"
                )));
            }
            if entry.permissions.is_empty() {
                return Err(RmpdError::Config(format!(
                    "network.passwords[{i}].permissions must not be empty (a password granting no permissions is always a mistake)"
                )));
            }
            validate_permission_list(
                &format!("network.passwords[{i}].permissions"),
                &entry.permissions,
            )?;
        }
        if let Some(perms) = &config.network.default_permissions {
            validate_permission_list("network.default_permissions", perms)?;
        }
        if let Some(perms) = &config.network.local_permissions {
            validate_permission_list("network.local_permissions", perms)?;
        }
        for (i, entry) in config.network.host_permissions.iter_mut().enumerate() {
            let host = entry.host.trim();
            if !is_ip_or_cidr(host) {
                return Err(RmpdError::Config(format!(
                    "network.host_permissions[{i}].host {:?} is not an IP address or CIDR range (e.g. \"192.168.1.0/24\"); hostnames are not supported",
                    entry.host
                )));
            }
            entry.host = host.to_owned();
            validate_permission_list(
                &format!("network.host_permissions[{i}].permissions"),
                &entry.permissions,
            )?;
        }

        // A source name is a path component (its mount directory) and keys the
        // runtime registry; an integration name keys its registry too. Reject
        // names that would collide or escape the mount point.
        fn validate_names<'a>(section: &str, names: impl Iterator<Item = &'a str>) -> Result<()> {
            let mut seen = std::collections::HashSet::new();
            for (i, name) in names.enumerate() {
                if name.is_empty() {
                    return Err(RmpdError::Config(format!(
                        "[[{section}]] #{} has an empty name",
                        i + 1
                    )));
                }
                if name.contains('/') || name == "." || name == ".." {
                    return Err(RmpdError::Config(format!(
                        "[[{section}]] name {name:?} must not contain '/' or be '.' or '..'"
                    )));
                }
                if !seen.insert(name) {
                    return Err(RmpdError::Config(format!(
                        "[[{section}]] name {name:?} is used more than once"
                    )));
                }
            }
            Ok(())
        }
        validate_names("source", config.source.iter().map(|s| s.name.as_str()))?;
        validate_names(
            "integration",
            config.integration.iter().map(|s| s.name.as_str()),
        )?;

        if !config.general.music_directory.exists() {
            diagnostics.push(Diagnostic::warn(format!(
                "music directory {} does not exist; library scanning is disabled until it exists",
                config.general.music_directory
            )));
        }

        if config.audio.buffer_time == 0 {
            config.audio.buffer_time = default_buffer_time();
            diagnostics.push(Diagnostic::warn(format!(
                "audio.buffer_time was 0; clamped to {}",
                config.audio.buffer_time
            )));
        }

        if config.audio.crossfade < 0.0 {
            config.audio.crossfade = 0.0;
            diagnostics.push(Diagnostic::warn(
                "audio.crossfade was negative; clamped to 0.0",
            ));
        }

        const PREAMP_BOUND: f32 = 60.0;
        if !(-PREAMP_BOUND..=PREAMP_BOUND).contains(&config.audio.replay_gain_preamp) {
            let clamped = config
                .audio
                .replay_gain_preamp
                .clamp(-PREAMP_BOUND, PREAMP_BOUND);
            diagnostics.push(Diagnostic::warn(format!(
                "audio.replay_gain_preamp {} out of range [-{PREAMP_BOUND}, {PREAMP_BOUND}] dB; clamped to {clamped}",
                config.audio.replay_gain_preamp
            )));
            config.audio.replay_gain_preamp = clamped;
        }
        if !(-PREAMP_BOUND..=PREAMP_BOUND).contains(&config.audio.replay_gain_missing_preamp) {
            let clamped = config
                .audio
                .replay_gain_missing_preamp
                .clamp(-PREAMP_BOUND, PREAMP_BOUND);
            diagnostics.push(Diagnostic::warn(format!(
                "audio.replay_gain_missing_preamp {} out of range [-{PREAMP_BOUND}, {PREAMP_BOUND}] dB; clamped to {clamped}",
                config.audio.replay_gain_missing_preamp
            )));
            config.audio.replay_gain_missing_preamp = clamped;
        }

        let lowered = config.general.log_level.to_lowercase();
        if matches!(
            lowered.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            config.general.log_level = lowered;
        } else {
            diagnostics.push(Diagnostic::warn(format!(
                "general.log_level {:?} is not one of trace/debug/info/warn/error; using \"info\"",
                config.general.log_level
            )));
            config.general.log_level = "info".to_owned();
        }

        if config.stream.timeout_ms == 0 {
            config.stream.timeout_ms = default_stream_timeout_ms();
            diagnostics.push(Diagnostic::warn(format!(
                "stream.timeout_ms was 0; using {}",
                config.stream.timeout_ms
            )));
        }
        if config
            .stream
            .proxy
            .as_ref()
            .is_some_and(|p| p.url.trim().is_empty())
        {
            config.stream.proxy = None;
            diagnostics.push(Diagnostic::warn(
                "[stream.proxy] has no `url`; the proxy is ignored",
            ));
        }
        if config
            .stream
            .soulseek
            .as_ref()
            .is_some_and(|s| s.url.trim().is_empty())
        {
            config.stream.soulseek = None;
            diagnostics.push(Diagnostic::warn(
                "[stream.soulseek] has no `url`; slsk:// URIs cannot be played",
            ));
        }

        Ok(())
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            music_directory: default_music_dir(),
            playlist_directory: default_playlist_dir(),
            db_file: default_db_file(),
            state_file: default_state_file(),
            state_file_interval: default_state_file_interval(),
            log_level: default_log_level(),
            log_file: None,
            follow_inside_symlinks: true,
            follow_outside_symlinks: true,
            filesystem_charset: default_charset(),
            max_playlist_length: default_max_playlist_length(),
            history_length: default_history_length(),
            save_absolute_paths_in_playlists: false,
            metadata_to_use: None,
            max_probe_depth: default_max_probe_depth(),
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bind_address: default_bind_address(),
            port: default_port(),
            unix_socket: None,
            max_connections: default_max_connections(),
            connection_timeout: default_connection_timeout(),
            password: None,
            passwords: Vec::new(),
            default_permissions: None,
            local_permissions: None,
            host_permissions: Vec::new(),
            max_command_list_size: default_max_command_list_size(),
            max_output_buffer_size: default_max_output_buffer_size(),
            zeroconf_name: default_zeroconf_name(),
            media_controls: true,
            zeroconf_enabled: true,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            default_output: default_output(),
            buffer_time: default_buffer_time(),
            resampler_quality: ResamplerQuality::default(),
            dop: DopMode::default(),
            pause_on_device_loss: true,
            device: None,
            replay_gain: ReplayGainMode::default(),
            replay_gain_preamp: 0.0,
            replay_gain_missing_preamp: 0.0,
            volume_normalization: false,
            crossfade: 0.0,
            mixramp_db: default_mixramp_db(),
            mixramp_delay: 0.0,
            restore_paused: false,
            inhibit_idle: false,
            filters: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(tag: &str) -> Utf8PathBuf {
        let base = std::env::temp_dir().join(format!(
            "rmpd-cfgtest-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        Utf8PathBuf::try_from(base).unwrap()
    }

    fn output_block(enabled: bool) -> OutputConfig {
        let mut settings = toml::Table::new();
        settings.insert(
            "device".to_owned(),
            toml::Value::String("hw:CARD=1,DEV=0".to_owned()),
        );
        settings.insert("dop".to_owned(), toml::Value::String("yes".to_owned()));
        OutputConfig {
            name: "DAC".to_owned(),
            output_type: "alsa".to_owned(),
            enabled,
            settings,
        }
    }

    #[test]
    fn partial_config_keeps_defaults_for_absent_sections() {
        // A config listing only the sections a user cares about must still
        // deserialize; requiring [network]/[audio] silently discarded the whole
        // file and fell back to defaults.
        let c: Config = toml::from_str(
            r#"
[general]
music_directory = "/srv/music"

[network]
port = 6611
"#,
        )
        .unwrap();

        assert_eq!(c.general.music_directory, "/srv/music");
        assert_eq!(c.network.port, 6611);
        assert_eq!(c.network.bind_address, default_bind_address());
        assert_eq!(c.audio.buffer_time, default_buffer_time());
        assert!(c.database.auto_update);
    }

    #[test]
    fn state_file_defaults_to_xdg_state_dir() {
        let base = unique_temp_dir("state-new");
        let state = base.join("state");
        let config = base.join("config");
        let (preferred, legacy) = state_file_candidates(
            None,
            Some(state.clone().into_std_path_buf()),
            Some(config.clone().into_std_path_buf()),
        );
        assert_eq!(preferred, state.join("rmpd/state"));
        assert_eq!(legacy, config.join("rmpd/state"));
        // Nothing exists yet: the new location wins.
        assert_eq!(choose_state_file(preferred.clone(), legacy), preferred);
    }

    #[test]
    fn state_file_keeps_legacy_location_while_only_it_exists() {
        let base = unique_temp_dir("state-legacy");
        let state = base.join("state");
        let config = base.join("config");
        let (preferred, legacy) = state_file_candidates(
            None,
            Some(state.into_std_path_buf()),
            Some(config.into_std_path_buf()),
        );
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "sw_volume: 50\n").unwrap();
        assert_eq!(
            choose_state_file(preferred.clone(), legacy.clone()),
            legacy,
            "legacy file exists, new one does not -> keep legacy"
        );

        // Once the new file exists it takes over, even if the old one remains.
        std::fs::create_dir_all(preferred.parent().unwrap()).unwrap();
        std::fs::write(&preferred, "sw_volume: 60\n").unwrap();
        assert_eq!(choose_state_file(preferred.clone(), legacy), preferred);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn state_file_honors_systemd_state_directory() {
        let (preferred, _) = state_file_candidates(
            Some("/var/lib/rmpd:/var/lib/other"),
            Some("/home/u/.local/state".into()),
            Some("/home/u/.config".into()),
        );
        assert_eq!(preferred, "/var/lib/rmpd/state");
        // An empty STATE_DIRECTORY is ignored.
        let (preferred, _) = state_file_candidates(
            Some(""),
            Some("/home/u/.local/state".into()),
            Some("/home/u/.config".into()),
        );
        assert_eq!(preferred, "/home/u/.local/state/rmpd/state");
    }

    #[test]
    fn state_file_without_state_dir_falls_back_to_config_dir() {
        // Platforms without a state directory keep the historical default.
        let (preferred, legacy) = state_file_candidates(None, None, Some("/home/u/.config".into()));
        assert_eq!(preferred, legacy);
        assert_eq!(preferred, "/home/u/.config/rmpd/state");
    }

    #[test]
    fn expand_paths_handles_xdg_variables_and_reports_failures() {
        let mut c = Config::default();
        c.general.db_file = Utf8PathBuf::from("$XDG_CACHE_HOME/rmpd/database");
        c.general.state_file = Utf8PathBuf::from("$NOT_A_VARIABLE/state");
        c.general.log_file = Some(Utf8PathBuf::from("~/rmpd.log"));
        c.network.unix_socket = Some(Utf8PathBuf::from("/run/rmpd/socket"));
        let mut diags = Vec::new();
        c.expand_paths(&mut diags, Some(Path::new("/etc/rmpd")));

        assert!(!c.general.db_file.as_str().starts_with('$'));
        assert!(c.general.db_file.as_str().ends_with("/rmpd/database"));
        assert!(
            !c.general
                .log_file
                .as_ref()
                .unwrap()
                .as_str()
                .starts_with('~')
        );
        assert_eq!(
            c.network.unix_socket.as_deref(),
            Some("/run/rmpd/socket".into())
        );
        // The unresolvable one is kept (relative to the config dir) and warned about.
        assert_eq!(c.general.state_file, "/etc/rmpd/$NOT_A_VARIABLE/state");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("state_file"));
    }

    #[test]
    fn empty_config_deserializes_to_defaults() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.general.music_directory, default_music_dir());
        assert_eq!(c.network.port, default_port());
    }

    #[test]
    fn default_paths_are_absolute() {
        // A literal "~/Music" fallback is never usable: nothing expands it on
        // the defaults path, so the daemon scanned a directory named "~".
        for p in [
            default_music_dir(),
            default_playlist_dir(),
            default_db_file(),
            default_state_file(),
        ] {
            assert!(!p.as_str().starts_with('~'), "unexpanded default: {p}");
        }
    }

    #[test]
    fn dop_and_device_default_off() {
        let c = Config::default();
        assert_eq!(c.dop_mode(), DopMode::No);
        assert_eq!(c.output_device(), None);
    }

    #[test]
    fn audio_section_dop_and_device() {
        let mut c = Config::default();
        c.audio.dop = DopMode::Yes;
        c.audio.device = Some("hw:CARD=1,DEV=0".to_owned());
        assert_eq!(c.dop_mode(), DopMode::Yes);
        assert_eq!(c.output_device().as_deref(), Some("hw:CARD=1,DEV=0"));
    }

    #[test]
    fn mpd_style_output_block_fallback() {
        // No [audio] dop/device -> fall back to the enabled [[output]] block.
        let mut c = Config::default();
        c.output.push(output_block(true));
        assert_eq!(c.dop_mode(), DopMode::Yes);
        assert_eq!(c.output_device().as_deref(), Some("hw:CARD=1,DEV=0"));
    }

    #[test]
    fn disabled_output_block_ignored() {
        let mut c = Config::default();
        c.output.push(output_block(false));
        assert_eq!(c.dop_mode(), DopMode::No);
        assert_eq!(c.output_device(), None);
    }

    #[test]
    fn output_setting_bool_parses_common_spellings() {
        let mut out = output_block(false);
        assert!(!out.setting_bool("missing", false));
        assert!(out.setting_bool("missing", true));
        assert!(out.setting_bool("dop", false));

        out.settings
            .insert("dop".to_owned(), toml::Value::String("  YeS ".to_owned()));
        assert!(out.setting_bool("dop", false));

        out.settings
            .insert("dop".to_owned(), toml::Value::Boolean(false));
        assert!(!out.setting_bool("dop", true));

        out.settings
            .insert("dop".to_owned(), toml::Value::Integer(2));
        assert!(out.setting_bool("dop", false));

        out.settings
            .insert("dop".to_owned(), toml::Value::String("bogus".to_owned()));
        assert!(out.setting_bool("dop", true));

        out.settings
            .insert("dop".to_owned(), toml::Value::String("off".to_owned()));
        assert!(!out.setting_bool("dop", true));
    }

    #[test]
    fn output_dop_is_case_insensitive() {
        let mut c = Config::default();
        let mut out = output_block(false);
        out.enabled = true;
        out.settings
            .insert("dop".to_owned(), toml::Value::String("Yes".to_owned()));
        c.output.push(out);
        assert_eq!(c.dop_mode(), DopMode::Yes);
    }

    #[test]
    fn audio_section_dop_overrides_output_block() {
        let mut c = Config::default();
        c.audio.dop = DopMode::Auto;
        c.output.push(output_block(true));
        assert_eq!(c.dop_mode(), DopMode::Auto);
    }

    #[test]
    fn output_dop_false_spellings_do_not_enable_dop() {
        for value in [
            toml::Value::Boolean(false),
            toml::Value::String("no".to_owned()),
            toml::Value::String("off".to_owned()),
            toml::Value::Integer(0),
        ] {
            let mut c = Config::default();
            let mut out = output_block(true);
            out.settings.insert("dop".to_owned(), value.clone());
            c.output.push(out);
            assert_eq!(c.dop_mode(), DopMode::No, "value: {value:?}");
        }
    }

    #[test]
    fn output_dop_accepts_boolean_and_integer_true() {
        for value in [toml::Value::Boolean(true), toml::Value::Integer(1)] {
            let mut c = Config::default();
            let mut out = output_block(true);
            out.settings.insert("dop".to_owned(), value.clone());
            c.output.push(out);
            assert_eq!(c.dop_mode(), DopMode::Yes, "value: {value:?}");
        }
    }

    #[test]
    fn ensure_directories_creates_configured_dirs() {
        let base = unique_temp_dir("ensuredirs");

        // music_directory must already exist for a clean (no-diagnostic) run.
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();

        let mut c = Config::default();
        c.general.music_directory = music;
        c.general.playlist_directory = base.join("playlists");
        c.general.db_file = base.join("state/rmpd.db");
        c.general.state_file = base.join("run/state");

        assert!(!c.general.playlist_directory.exists());
        c.ensure_directories();

        assert!(c.general.playlist_directory.exists());
        assert!(c.general.db_file.parent().unwrap().exists());
        assert!(c.general.state_file.parent().unwrap().exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn source_config_deserializes_from_toml() {
        let toml_str = r#"
[[source]]
name = "home"
type = "subsonic"
url = "https://music.example.com"
username = "alice"
password = "hunter2"
max_bitrate = 320
"#;
        let sources: Vec<SourceConfig> = toml::from_str::<toml::Value>(toml_str)
            .unwrap()
            .get("source")
            .unwrap()
            .clone()
            .try_into()
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name, "home");
        assert_eq!(sources[0].source_type, "subsonic");
        assert!(sources[0].enabled, "enabled defaults to true");
        assert_eq!(
            sources[0].setting_str("url").as_deref(),
            Some("https://music.example.com")
        );
        assert_eq!(
            sources[0].setting_str("max_bitrate").as_deref(),
            Some("320")
        );
    }

    #[test]
    fn absent_source_section_yields_empty_vec() {
        // Config::default() must produce an empty source vec.
        let c = Config::default();
        assert!(c.source.is_empty());

        // Deserializing a TOML snippet with no [[source]] key also gives empty.
        #[derive(serde::Deserialize)]
        struct Wrapper {
            #[serde(default)]
            source: Vec<SourceConfig>,
        }
        let w: Wrapper =
            toml::from_str("[dummy]\nx = 1\n").unwrap_or(Wrapper { source: Vec::new() });
        assert!(w.source.is_empty());
    }

    #[test]
    fn source_config_debug_redacts_settings() {
        let mut settings = toml::Table::new();
        settings.insert(
            "password".to_owned(),
            toml::Value::String("hunter2".to_owned()),
        );
        settings.insert(
            "url".to_owned(),
            toml::Value::String("https://music.example.com".to_owned()),
        );
        let sc = SourceConfig {
            name: "home".to_owned(),
            source_type: "subsonic".to_owned(),
            enabled: true,
            settings,
        };
        let debug_str = format!("{sc:?}");
        assert!(
            !debug_str.contains("hunter2"),
            "debug output must not expose credential: got {debug_str}"
        );
        assert!(
            debug_str.contains("redacted"),
            "debug output must say <redacted>: got {debug_str}"
        );
        assert!(debug_str.contains("home"));
        assert!(debug_str.contains("subsonic"));
    }

    #[test]
    fn template_matches_defaults_and_lints_clean() {
        // Anti-drift guarantee: adding a key to a struct without documenting
        // it in rmpd.toml, or leaving a stale/removed key in the template,
        // fails here via a non-empty lint result.
        let content = Config::template_toml();
        let diagnostics = Config::lint(content);
        assert!(
            diagnostics.is_empty(),
            "shipped rmpd.toml produced diagnostics: {diagnostics:?}"
        );

        let parsed: Config = toml::from_str(content).unwrap();
        let default = Config::default();

        // music_directory is intentionally "~/Music" in the template rather
        // than the resolved XDG music dir; everything else must match the
        // built-in default exactly so a generated file changes no behavior.
        assert_eq!(
            parsed.general.playlist_directory,
            default.general.playlist_directory
        );
        assert_eq!(parsed.general.db_file, default.general.db_file);
        assert_eq!(parsed.general.state_file, default.general.state_file);
        assert_eq!(parsed.general.log_level, default.general.log_level);
        assert_eq!(
            parsed.general.follow_inside_symlinks,
            default.general.follow_inside_symlinks
        );
        assert_eq!(
            parsed.general.follow_outside_symlinks,
            default.general.follow_outside_symlinks
        );
        assert_eq!(
            parsed.general.filesystem_charset,
            default.general.filesystem_charset
        );
        assert_eq!(
            parsed.general.state_file_interval,
            default.general.state_file_interval
        );
        assert_eq!(parsed.general.log_file, default.general.log_file);
        assert_eq!(
            parsed.general.max_playlist_length,
            default.general.max_playlist_length
        );
        assert_eq!(
            parsed.general.history_length,
            default.general.history_length
        );
        assert_eq!(default.general.history_length, 1000);
        assert_eq!(
            parsed.general.save_absolute_paths_in_playlists,
            default.general.save_absolute_paths_in_playlists
        );
        assert_eq!(
            parsed.general.metadata_to_use,
            default.general.metadata_to_use
        );
        assert_eq!(
            format!("{:?}", parsed.network),
            format!("{:?}", default.network)
        );
        assert_eq!(
            format!("{:?}", parsed.audio),
            format!("{:?}", default.audio)
        );
        assert_eq!(
            format!("{:?}", parsed.database),
            format!("{:?}", default.database)
        );
        assert_eq!(
            format!("{:?}", parsed.playlist),
            format!("{:?}", default.playlist)
        );
        assert_eq!(
            format!("{:?}", parsed.stream),
            format!("{:?}", default.stream)
        );
    }

    #[test]
    fn misspelled_key_produces_single_suggestion() {
        let diagnostics = Config::lint(
            r#"
[general]
msic_directory = "/srv/music"
"#,
        );
        assert_eq!(diagnostics.len(), 1, "got: {diagnostics:?}");
        assert_eq!(diagnostics[0].level, DiagLevel::Warn);
        assert!(
            diagnostics[0]
                .message
                .contains("unknown config key `general.msic_directory`")
        );
        assert!(
            diagnostics[0]
                .message
                .contains("did you mean `music_directory`?")
        );
    }

    #[test]
    fn unknown_section_produces_suggestion() {
        let diagnostics = Config::lint(
            r#"
[netwrk]
port = 6600
"#,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("unknown config section `[netwrk]`")
                    && d.message.contains("did you mean `[network]`?"))
        );
    }

    #[test]
    fn removed_key_gets_specific_removal_message() {
        let diagnostics = Config::lint(
            r#"
[audio]
gapless = true
"#,
        );
        assert_eq!(diagnostics.len(), 1, "got: {diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "config key `audio.gapless` was removed: gapless playback is always enabled"
        );
    }

    #[test]
    fn removed_decoder_section_gets_specific_message() {
        let diagnostics = Config::lint(
            r#"
[decoder]
enabled = ["symphonia"]
"#,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("`[decoder]` was removed"))
        );
    }

    #[test]
    fn removed_database_keys_get_specific_messages() {
        let diagnostics = Config::lint(
            r#"
[database]
cache_size = 64
fts_enabled = true
"#,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message
                    == "config key `database.cache_size` was removed: it had no effect")
        );
        assert!(diagnostics.iter().any(
            |d| d.message == "config key `database.fts_enabled` was removed: it had no effect"
        ));
    }

    #[test]
    fn mpd_conf_bare_key_produces_migration_hint() {
        let diagnostics = Config::lint("bind_to_address = \"0.0.0.0\"\n");
        assert_eq!(diagnostics.len(), 1, "got: {diagnostics:?}");
        assert_eq!(
            diagnostics[0].message,
            "`bind_to_address` is mpd.conf syntax; rmpd uses `bind_address` in the `[network]` section"
        );
    }

    #[test]
    fn output_table_missing_name_or_type_warns() {
        let diagnostics = Config::lint(
            r#"
[[output]]
type = "alsa"
"#,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("missing a non-empty `name`"))
        );
    }

    #[test]
    fn output_table_flattened_keys_not_flagged() {
        let diagnostics = Config::lint(
            r#"
[[output]]
name = "DAC"
type = "alsa"
device = "hw:CARD=1,DEV=0"
some_backend_specific_key = 1
"#,
        );
        assert!(diagnostics.is_empty(), "got: {diagnostics:?}");
    }

    #[test]
    fn discover_explicit_missing_path_is_hard_error() {
        let base = unique_temp_dir("explicit-missing");
        let missing = base.join("does-not-exist.toml");
        let result = Config::discover(Some(missing.as_std_path()), DiscoverOptions::default());
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_explicit_unparseable_path_is_hard_error() {
        let base = unique_temp_dir("explicit-badtoml");
        let bad = base.join("bad.toml");
        std::fs::write(&bad, "not = [valid toml").unwrap();
        let result = Config::discover(Some(bad.as_std_path()), DiscoverOptions::default());
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_no_config_skips_search_and_uses_defaults() {
        let load = Config::discover(
            None,
            DiscoverOptions {
                generate_if_missing: false,
                no_config: true,
            },
        )
        .unwrap();
        assert_eq!(load.source, ConfigSource::Defaults);
    }

    #[test]
    fn write_template_then_discover_explicit_reports_file_source() {
        // Exercises the write_template -> load -> ConfigSource::File path
        // that backs discover(None, generate_if_missing). We drive it through
        // an explicit path rather than mutating process-global XDG/HOME env
        // vars, which would race other tests running concurrently in this
        // binary.
        let base = unique_temp_dir("generated");
        let target = base.join("rmpd.toml");
        assert!(!target.exists());

        Config::write_template(target.as_std_path()).unwrap();
        assert!(target.exists());

        // Writing again must fail: generation never clobbers an existing file.
        assert!(Config::write_template(target.as_std_path()).is_err());

        let load =
            Config::discover(Some(target.as_std_path()), DiscoverOptions::default()).unwrap();
        assert_eq!(load.source, ConfigSource::File(target.clone()));
        assert!(
            load.diagnostics
                .iter()
                // An existing pre-XDG-state state file on the machine running
                // the tests legitimately produces an Info notice.
                .all(|d| d.message.contains("music directory")
                    || (matches!(d.level, DiagLevel::Info) && d.message.contains("state file"))),
            "unexpected diagnostics from a freshly generated template: {:?}",
            load.diagnostics
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn max_connections_zero_is_hard_error() {
        let base = unique_temp_dir("maxconn0");
        let path = base.join("rmpd.toml");
        std::fs::write(&path, "[network]\nmax_connections = 0\n").unwrap();
        let result = Config::discover(Some(path.as_std_path()), DiscoverOptions::default());
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    fn load_str(content: &str) -> Result<(Config, Vec<Diagnostic>)> {
        let base = unique_temp_dir("load-str");
        let r = Config::load_content(content, "test", Some(base.as_std_path()));
        let _ = std::fs::remove_dir_all(&base);
        r
    }

    #[test]
    fn source_and_integration_names_are_validated() {
        let block =
            |section: &str, name: &str| format!("[[{section}]]\nname = \"{name}\"\ntype = \"x\"\n");
        for section in ["source", "integration"] {
            assert!(load_str(&block(section, "ok")).is_ok());
            for bad in ["", "a/b", ".", ".."] {
                assert!(load_str(&block(section, bad)).is_err(), "{section} {bad:?}");
            }
            let dup = format!("{}{}", block(section, "dup"), block(section, "dup"));
            assert!(load_str(&dup).is_err(), "duplicate {section}");
        }
    }

    #[test]
    fn host_permissions_accept_ip_and_cidr_only() {
        for host in ["192.168.1.0/24", "10.0.0.1", "::1", "fe80::/10"] {
            let toml = format!(
                "[[network.host_permissions]]\nhost = \"{host}\"\npermissions = [\"read\"]\n"
            );
            assert!(load_str(&toml).is_ok(), "{host} should be accepted");
        }
        for host in [
            "myhost.lan",
            "192.168.1.0/33",
            "::1/129",
            "1.2.3.4/x",
            "",
            "1.2.3.4/",
        ] {
            let toml = format!(
                "[[network.host_permissions]]\nhost = \"{host}\"\npermissions = [\"read\"]\n"
            );
            assert!(load_str(&toml).is_err(), "{host:?} should be rejected");
        }
    }

    #[test]
    fn misspelled_or_misplaced_auth_keys_are_hard_errors() {
        for toml in [
            "password = \"secret\"\n",
            "[network]\npasswrd = \"secret\"\n",
            "[network]\ndefualt_permissions = [\"read\"]\n",
            "bind_to_address = \"127.0.0.1\"\n",
            "[network]\nbind_adress = \"127.0.0.1\"\n",
            "[general]\npassword = \"x\"\n",
        ] {
            let err = load_str(toml).unwrap_err().to_string();
            assert!(err.contains("unprotected"), "{toml:?} -> {err}");
        }
        // Unrelated unknown keys stay warnings.
        let (_, diags) = load_str("[network]\nfoo = 1\n").unwrap();
        assert!(diags.iter().any(|d| d.message.contains("network.foo")));
    }

    #[test]
    fn relative_paths_resolve_against_config_dir() {
        let base = unique_temp_dir("relpaths");
        let (c, _) = Config::load_content(
            "[general]\ndb_file = \"db/rmpd.db\"\nstate_file = \"/abs/state\"\n[network]\nunix_socket = \"sock\"\n",
            "test",
            Some(base.as_std_path()),
        )
        .unwrap();
        assert_eq!(c.general.db_file, base.join("db/rmpd.db"));
        assert_eq!(c.general.state_file, "/abs/state");
        assert_eq!(
            c.network.unix_socket.as_deref(),
            Some(base.join("sock").as_path())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn port_zero_is_hard_error() {
        let base = unique_temp_dir("port0");
        let path = base.join("rmpd.toml");
        std::fs::write(&path, "[network]\nport = 0\n").unwrap();
        let result = Config::discover(Some(path.as_std_path()), DiscoverOptions::default());
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn connection_timeout_zero_is_hard_error() {
        let base = unique_temp_dir("timeout0");
        let path = base.join("rmpd.toml");
        std::fs::write(&path, "[network]\nconnection_timeout = 0\n").unwrap();
        let result = Config::discover(Some(path.as_std_path()), DiscoverOptions::default());
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn invalid_log_level_normalizes_to_info_with_warning() {
        let base = unique_temp_dir("loglevel");
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let path = base.join("rmpd.toml");
        std::fs::write(
            &path,
            format!("[general]\nmusic_directory = \"{music}\"\nlog_level = \"verbose\"\n",),
        )
        .unwrap();

        let load = Config::discover(Some(path.as_std_path()), DiscoverOptions::default()).unwrap();
        assert_eq!(load.config.general.log_level, "info");
        assert!(
            load.diagnostics
                .iter()
                .any(|d| d.level == DiagLevel::Warn && d.message.contains("log_level")),
            "got: {:?}",
            load.diagnostics
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deprecated_follow_symlinks_alias_sets_both_flags_and_warns() {
        let base = unique_temp_dir("followsymlinks-alias");
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let path = base.join("rmpd.toml");
        std::fs::write(
            &path,
            format!("[general]\nmusic_directory = \"{music}\"\nfollow_symlinks = false\n",),
        )
        .unwrap();

        let load = Config::discover(Some(path.as_std_path()), DiscoverOptions::default()).unwrap();
        assert!(!load.config.general.follow_inside_symlinks);
        assert!(!load.config.general.follow_outside_symlinks);
        assert!(
            load.diagnostics
                .iter()
                .any(|d| d.level == DiagLevel::Warn && d.message.contains("follow_symlinks")),
            "got: {:?}",
            load.diagnostics
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn database_proxy_needs_a_host_and_hides_its_password() {
        let content = "[database]\nmode = \"proxy\"\n\n[database.proxy]\nhost = \"nas\"\npassword = \"s3cret\"\n";
        assert!(Config::lint(content).is_empty());
        let (cfg, _) = load_str(content).unwrap();
        assert_eq!(cfg.database.mode, DatabaseMode::Proxy);
        let proxy = cfg.database.proxy.as_ref().unwrap();
        assert_eq!((proxy.host.as_str(), proxy.port), ("nas", 6600));
        assert!(!format!("{:?}", cfg.database).contains("s3cret"));
        assert!(load_str("[database]\nmode = \"proxy\"\n").is_err());
    }

    #[test]
    fn stream_section_parses_and_lints_clean() {
        let content = "[stream]\ntimeout_ms = 1500\nmetadata_blacklist = [\"*://ads.example/*\"]\n\n[stream.proxy]\nurl = \"http://p:3128\"\nusername = \"u\"\npassword = \"s3cret\"\n";
        assert!(Config::lint(content).is_empty());
        let cfg: Config = toml::from_str(content).unwrap();
        assert_eq!(cfg.stream.timeout_ms, 1500);
        assert_eq!(cfg.stream.metadata_blacklist, vec!["*://ads.example/*"]);
        let proxy = cfg.stream.proxy.as_ref().unwrap();
        assert_eq!(proxy.url, "http://p:3128");
        assert_eq!(proxy.username.as_deref(), Some("u"));
        // Debug must not leak secrets.
        let dbg = format!("{:?}", cfg.stream);
        assert!(!dbg.contains("s3cret") && !dbg.contains("p:3128"));
    }

    #[test]
    fn stream_unknown_keys_are_reported_with_hint() {
        let diags = Config::lint(
            "[stream]\ntimeout = 1\nmetadata_blacklst = []\n\n[stream.proxy]\nusr = \"x\"\n",
        );
        let msgs: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert!(
            msgs.iter().any(|m| m.contains("stream.timeout")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("did you mean `metadata_blacklist`")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("stream.proxy.usr")),
            "{msgs:?}"
        );
    }

    #[test]
    fn stream_defaults() {
        let cfg = StreamConfig::default();
        assert_eq!(cfg.timeout_ms, 5000);
        assert!(cfg.metadata_blacklist.is_empty());
        assert!(cfg.proxy.is_none());
    }

    #[test]
    fn stream_soulseek_section_parses_lints_clean_and_hides_the_key() {
        let content = "[stream.soulseek]\nurl = \"http://127.0.0.1:5030\"\napi_key = \"k3y\"\n";
        assert!(Config::lint(content).is_empty());
        let cfg: Config = toml::from_str(content).unwrap();
        let soulseek = cfg.stream.soulseek.as_ref().unwrap();
        assert_eq!(soulseek.url, "http://127.0.0.1:5030");
        assert_eq!(soulseek.api_key.as_deref(), Some("k3y"));
        assert!(!format!("{:?}", cfg.stream).contains("k3y"));
        assert!(!Config::lint("[stream.soulseek]\nurls = 1\n").is_empty());
    }

    #[test]
    fn filter_blocks_and_global_chain_parse() {
        let content = r#"
[audio]
filters = ["eq"]

[[filter]]
name = "eq"
type = "equalizer"
preamp_db = -3.0
bands = [{ freq = 60, gain_db = 4.0, q = 0.7 }]

[[output]]
name = "A"
type = "null"
filters = ["eq"]
"#;
        assert!(Config::lint(content).is_empty());
        let cfg: Config = toml::from_str(content).unwrap();
        assert_eq!(cfg.audio.filters, vec!["eq"]);
        assert_eq!(cfg.filter.len(), 1);
        assert_eq!(cfg.filter[0].name, "eq");
        assert_eq!(cfg.filter[0].filter_type, "equalizer");
        assert!(cfg.filter[0].enabled);
        assert!(cfg.filter[0].settings.contains_key("bands"));
        assert!(Config::default().filter.is_empty());
        assert!(Config::default().audio.filters.is_empty());
    }
}
