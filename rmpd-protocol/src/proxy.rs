// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `[database] mode = "proxy"`: use the database of another MPD server.
//!
//! Like MPD's `proxy` database plugin, only the server that owns the files
//! scans them. MPD's plugin forwards every query; rmpd copies the catalog into
//! its own database instead, so browsing and searching run locally and keep
//! working while the server is away. `idle database` tells when to copy again.
//! `update` and `rescan` are passed on to the server.

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use rmpd_core::config::DatabaseProxyConfig;
use rmpd_core::event::Event;
use rmpd_core::song::{Song, canonical_tag_name, intern_tag_key};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::commands::database::resolve_safe_music_path;
use crate::commands::utils::ACK_ERROR_NO_EXIST;
use crate::state::AppState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence accepted while the server answers a command.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How often an idle connection is probed. A connection that died silently
/// (laptop suspended, network changed) would otherwise never report anything.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// Directories listed per round trip. Bounded because a server buffers the
/// whole answer (MPD's `max_output_buffer_size` is 8 MiB).
const LSINFO_BATCH: usize = 16;

/// Why a request to the server failed.
#[derive(Debug)]
pub enum ProxyError {
    Io(std::io::Error),
    /// The server answered `ACK [code@index] {command} message`.
    Ack {
        code: i32,
        index: usize,
        message: String,
    },
    Protocol(String),
    Database(String),
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Ack { message, .. } => write!(f, "server error: {message}"),
            Self::Protocol(message) => write!(f, "unexpected answer: {message}"),
            Self::Database(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ProxyError {}

impl From<std::io::Error> for ProxyError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

type Result<T> = std::result::Result<T, ProxyError>;
type Pairs = Vec<(String, String)>;

/// Parse `ACK [50@0] {lsinfo} No such directory` (without the `ACK `).
fn parse_ack(rest: &str) -> ProxyError {
    let parsed = rest.strip_prefix('[').and_then(|r| {
        let (position, r) = r.split_once(']')?;
        let (code, index) = position.split_once('@')?;
        let message = r.split_once("} ").map_or(r, |(_, m)| m);
        Some(ProxyError::Ack {
            code: code.parse().ok()?,
            index: index.parse().ok()?,
            message: message.trim().to_owned(),
        })
    });
    parsed.unwrap_or_else(|| ProxyError::Protocol(rest.to_owned()))
}

/// Quote a command argument.
fn quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Another server's catalog, directories parents first.
#[derive(Debug, Default)]
struct Catalog {
    songs: Vec<Song>,
    dirs: Vec<(String, i64)>,
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    async fn connect(config: &DatabaseProxyConfig) -> Result<Self> {
        let address = (config.host.trim(), config.port);
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        stream.set_nodelay(true)?;
        let mut client = Self {
            stream: BufReader::new(stream),
        };
        let greeting = client.read_line().await?;
        if !greeting.starts_with("OK MPD ") {
            return Err(ProxyError::Protocol(greeting));
        }
        if let Some(password) = &config.password {
            client
                .command(&format!("password {}", quote(password)))
                .await?;
        }
        Ok(client)
    }

    async fn read_line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        let read = timeout(READ_TIMEOUT, self.stream.read_until(b'\n', &mut line))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        if read == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }

    async fn send(&mut self, commands: &str) -> Result<()> {
        self.stream.get_mut().write_all(commands.as_bytes()).await?;
        Ok(())
    }

    /// Read `key: value` pairs up to `end` (`OK` or `list_OK`).
    async fn read_pairs(&mut self, end: &str) -> Result<Pairs> {
        let mut pairs = Vec::new();
        loop {
            let line = self.read_line().await?;
            if line == end {
                return Ok(pairs);
            }
            if let Some(rest) = line.strip_prefix("ACK ") {
                return Err(parse_ack(rest));
            }
            match line.split_once(": ") {
                Some((key, value)) => pairs.push((key.to_owned(), value.to_owned())),
                None => return Err(ProxyError::Protocol(line)),
            }
        }
    }

    async fn command(&mut self, command: &str) -> Result<Pairs> {
        self.send(&format!("{command}\n")).await?;
        self.read_pairs("OK").await
    }

    /// Run `commands` in one round trip. Returns the answers up to the first
    /// failure, and that failure.
    async fn batch(&mut self, commands: &[String]) -> Result<(Vec<Pairs>, Option<ProxyError>)> {
        self.send(&format!(
            "command_list_ok_begin\n{}\ncommand_list_end\n",
            commands.join("\n")
        ))
        .await?;
        let mut answers = Vec::with_capacity(commands.len());
        for _ in commands {
            match self.read_pairs("list_OK").await {
                Ok(pairs) => answers.push(pairs),
                Err(e @ ProxyError::Ack { .. }) => return Ok((answers, Some(e))),
                Err(e) => return Err(e),
            }
        }
        self.read_pairs("OK").await?;
        Ok((answers, None))
    }

    /// Copy the whole catalog, one `lsinfo` per directory. (`listallinfo` is a
    /// single answer, which servers cut off for large libraries.)
    async fn catalog(&mut self) -> Result<Catalog> {
        // Tags are masked per connection; ask for all of them. Servers older
        // than MPD 0.21 do not know the command and send their default set.
        match self.command("tagtypes all").await {
            Ok(_) | Err(ProxyError::Ack { .. }) => {}
            Err(e) => return Err(e),
        }
        let mut catalog = Catalog::default();
        let root = self.command("lsinfo").await?;
        let top = catalog.collect(&root);

        // Skip top-level directories without database songs: on an rmpd
        // server these are on-demand sources (radio, podcasts), and listing
        // them recursively would crawl the services behind them.
        let mut pending = VecDeque::new();
        for chunk in top.chunks(LSINFO_BATCH) {
            let counts: Vec<String> = chunk
                .iter()
                .map(|(path, _)| format!("count base {}", quote(path)))
                .collect();
            let (answers, error) = self.batch(&counts).await?;
            if let Some(e) = error {
                return Err(e);
            }
            for (dir, answer) in chunk.iter().zip(answers) {
                if answer.iter().any(|(k, v)| k == "songs" && v != "0") {
                    pending.push_back(dir.clone());
                }
            }
        }

        while !pending.is_empty() {
            let mut batch: Vec<(String, i64)> =
                pending.drain(..pending.len().min(LSINFO_BATCH)).collect();
            let commands: Vec<String> = batch
                .iter()
                .map(|(path, _)| format!("lsinfo {}", quote(path)))
                .collect();
            let (answers, error) = self.batch(&commands).await?;
            let done = answers.len();
            if let Some(e) = error {
                match e {
                    // Deleted since its parent was listed: carry on after it.
                    ProxyError::Ack { code, index, .. }
                        if code == ACK_ERROR_NO_EXIST && index == done =>
                    {
                        for dir in batch.drain(done..).skip(1).rev() {
                            pending.push_front(dir);
                        }
                    }
                    e => return Err(e),
                }
            }
            for (dir, answer) in batch.into_iter().zip(&answers) {
                catalog.dirs.push(dir);
                pending.extend(catalog.collect(answer));
            }
        }
        Ok(catalog)
    }

    /// Wait until the server's database changes. Changes made since the last
    /// call are reported at once: the server queues events per connection.
    async fn wait_for_change(&mut self) -> Result<()> {
        loop {
            self.send("idle database\n").await?;
            // `fill_buf` consumes nothing, so giving up on it loses no data.
            if timeout(KEEPALIVE_INTERVAL, self.stream.fill_buf())
                .await
                .is_err()
            {
                // Either way exactly one answer arrives, with or without a
                // change that crossed the `noidle`.
                self.send("noidle\n").await?;
                timeout(KEEPALIVE_TIMEOUT, self.stream.fill_buf())
                    .await
                    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
            }
            if !self.read_pairs("OK").await?.is_empty() {
                return Ok(());
            }
        }
    }
}

impl Catalog {
    /// Add the songs of one `lsinfo` answer and return its directories.
    fn collect(&mut self, pairs: &[(String, String)]) -> Vec<(String, i64)> {
        let mut dirs: Vec<(String, i64)> = Vec::new();
        let is_entity = |key: &str| matches!(key, "file" | "directory" | "playlist");
        let mut rest = pairs;
        while let Some(((kind, uri), tail)) = rest.split_first() {
            let len = tail
                .iter()
                .position(|(k, _)| is_entity(k))
                .unwrap_or(tail.len());
            let (attributes, next) = tail.split_at(len);
            match kind.as_str() {
                "file" => self.songs.push(parse_song(uri, attributes)),
                "directory" => {
                    let mtime = attributes
                        .iter()
                        .find(|(k, _)| k == "Last-Modified")
                        .map_or(0, |(_, v)| parse_time(v));
                    dirs.push((uri.clone(), mtime));
                }
                _ => {}
            }
            rest = next;
        }
        dirs
    }
}

fn parse_time(value: &str) -> i64 {
    rmpd_core::filter::parse_timestamp(value).unwrap_or(0)
}

/// Inverse of `response::format_audio_format`: `rate:bits:channels`,
/// `rate:f:channels`, `dsdN:channels` or `byterate:dsd:channels`.
fn parse_format(value: &str) -> (Option<u32>, Option<u16>, Option<u8>) {
    let parts: Vec<&str> = value.split(':').collect();
    match parts[..] {
        [dsd, channels] => (
            dsd.strip_prefix("dsd")
                .and_then(|n| n.parse::<u32>().ok())
                .and_then(|n| n.checked_mul(44_100)),
            Some(1),
            channels.parse().ok(),
        ),
        [rate, "dsd", channels] => (
            rate.parse::<u32>().ok().and_then(|r| r.checked_mul(8)),
            Some(1),
            channels.parse().ok(),
        ),
        [rate, bits, channels] => (
            rate.parse().ok(),
            // `f` (float) and `*` have no bit depth.
            bits.parse().ok(),
            channels.parse().ok(),
        ),
        _ => (None, None, None),
    }
}

fn parse_song(uri: &str, attributes: &[(String, String)]) -> Song {
    let mut song = Song {
        id: 0,
        path: uri.into(),
        duration: None,
        sample_rate: None,
        channels: None,
        bits_per_sample: None,
        bitrate: None,
        replay_gain_track_gain: None,
        replay_gain_track_peak: None,
        replay_gain_album_gain: None,
        replay_gain_album_peak: None,
        added_at: 0,
        last_modified: 0,
        range: None,
        tags: Vec::new(),
    };
    let seconds = |value: &str| {
        value
            .parse::<f64>()
            .ok()
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
    };
    for (key, value) in attributes {
        match key.as_str() {
            "duration" => song.duration = seconds(value),
            // Whole seconds, for servers that predate `duration`.
            "Time" => song.duration = song.duration.or_else(|| seconds(value)),
            "Format" => {
                (song.sample_rate, song.bits_per_sample, song.channels) = parse_format(value);
            }
            "Last-Modified" => song.last_modified = parse_time(value),
            "Added" => song.added_at = parse_time(value),
            "Range" => {
                song.range = value.split_once('-').and_then(|(start, end)| {
                    let end = if end.is_empty() { "0" } else { end };
                    Some((start.parse().ok()?, end.parse().ok()?))
                });
            }
            _ => {
                let tag = intern_tag_key(key);
                if canonical_tag_name(&tag) != "Unknown" {
                    song.tags.push((tag, value.clone()));
                }
            }
        }
    }
    song
}

/// The audio file of `track` when it is a track of an external cue sheet, which
/// MPD lists as `<sheet>.cue/trackNNNN`, NNNN counting from 1. Only the sheet
/// knows the file. Blocking.
pub(crate) fn cue_audio(track: &Utf8Path, music_dir: &str) -> Option<Utf8PathBuf> {
    let sheet = track.parent()?;
    if !sheet.extension()?.eq_ignore_ascii_case("cue") {
        return None;
    }
    let number: usize = track.file_name()?.strip_prefix("track")?.parse().ok()?;
    let content = std::fs::read(resolve_safe_music_path(music_dir, sheet.as_str()).ok()?).ok()?;
    let tracks = rmpd_library::parse_cue(&String::from_utf8_lossy(&content));
    let file = &tracks.get(number.checked_sub(1)?)?.file;
    let audio = sheet.parent()?.join(file);
    Utf8PathBuf::from_path_buf(resolve_safe_music_path(music_dir, audio.as_str()).ok()?).ok()
}

/// Pass `update`/`rescan` on to the server and return its job id.
pub async fn forward_update(
    config: &DatabaseProxyConfig,
    command: &str,
    path: &str,
) -> Result<String> {
    let mut client = Client::connect(config).await?;
    let command = if path.is_empty() {
        command.to_owned()
    } else {
        format!("{command} {}", quote(path))
    };
    client
        .command(&command)
        .await?
        .into_iter()
        .find(|(key, _)| key == "updating_db")
        .map(|(_, job)| job)
        .ok_or_else(|| ProxyError::Protocol("no updating_db".to_owned()))
}

/// Mirror the server's catalog until the connection fails.
async fn session(state: &AppState, config: &DatabaseProxyConfig, synced: &mut bool) -> Result<()> {
    let Some(db_path) = state.db_path.clone() else {
        return Err(ProxyError::Database("database not configured".to_owned()));
    };
    let mut client = Client::connect(config).await?;
    loop {
        let catalog = client.catalog().await?;
        let total = catalog.songs.len();
        let db_path = db_path.clone();
        let stats = tokio::task::spawn_blocking(move || {
            rmpd_library::Database::open(&db_path)?
                .mirror_local_library(&catalog.songs, &catalog.dirs)
        })
        .await
        .map_err(|e| ProxyError::Database(format!("sync task panicked: {e}")))?
        .map_err(|e| ProxyError::Database(e.to_string()))?;
        if stats.changed() {
            state.event_bus.emit(Event::DatabaseUpdateFinished);
        }
        info!(
            "database synced from {}:{}: {total} songs ({} added, {} updated, {} removed)",
            config.host, config.port, stats.added, stats.updated, stats.removed
        );
        *synced = true;
        client.wait_for_change().await?;
    }
}

/// Keep the local database in step with the configured server until shutdown.
pub fn spawn(
    state: AppState,
    config: DatabaseProxyConfig,
    mut shutdown: broadcast::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mirror = async {
            let mut delay = RETRY_MIN;
            let mut reported = String::new();
            loop {
                let mut synced = false;
                if let Err(e) = session(&state, &config, &mut synced).await {
                    let message = e.to_string();
                    if synced {
                        delay = RETRY_MIN;
                    }
                    // Once per problem: a server that is off for a week must
                    // not fill the log.
                    if synced || message != reported {
                        warn!(
                            "database server {}:{}: {message}; retrying",
                            config.host, config.port
                        );
                    } else {
                        debug!("database server still failing: {message}");
                    }
                    reported = message;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        };
        tokio::select! {
            () = mirror => {}
            _ = shutdown.recv() => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_round_trip() {
        for (rate, bits, channels) in [
            (44_100, 16, 2),
            (96_000, 24, 6),
            (2_822_400, 1, 2),
            (3_072_000, 1, 2),
        ] {
            let text = crate::response::format_audio_format(rate, bits, channels);
            assert_eq!(
                parse_format(&text),
                (Some(rate), Some(bits), Some(channels)),
                "{text}"
            );
        }
        assert_eq!(parse_format("48000:f:2"), (Some(48_000), None, Some(2)));
        assert_eq!(parse_format("*:*:*"), (None, None, None));
    }

    #[test]
    fn ack_is_parsed() {
        assert!(matches!(
            parse_ack("[50@3] {lsinfo} No such directory"),
            ProxyError::Ack { code: 50, index: 3, message } if message == "No such directory"
        ));
    }
}
