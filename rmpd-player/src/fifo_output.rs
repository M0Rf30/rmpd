// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Named FIFO (pipe) audio output — writes raw s16le PCM.
//!
//! Primarily used for Snapcast multi-room audio.
//!
//! Like MPD's fifo plugin the FIFO is opened non-blocking and the output keeps
//! its own end open for reading too, so opening never waits for a reader and
//! writes never fail with `EPIPE` when the reader goes away. Audio written
//! while nobody (or a too-slow reader) drains the FIFO is discarded rather
//! than stalling playback, and writes are paced to the playback rate.

use crate::audio_output::{AudioOutput, PauseState};
use crate::null_output::Pacer;
use playcore::convert;
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::AudioFormat;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use tracing::{info, warn};

pub struct FifoOutput {
    path: String,
    file: Option<File>,
    pause_state: PauseState,
    conversion_buf: Vec<u8>,
    pacer: Pacer,
    /// Bytes of one s16le frame (all channels).
    frame_bytes: usize,
}

impl FifoOutput {
    pub fn new(path: impl Into<String>, format: AudioFormat) -> Self {
        Self {
            path: path.into(),
            file: None,
            pause_state: PauseState::new(),
            conversion_buf: Vec::new(),
            pacer: Pacer::new(format),
            frame_bytes: 2 * usize::from(format.channels.max(1)),
        }
    }
}

/// Open `path` for non-blocking I/O in both directions: `O_RDWR` never waits
/// for a peer on a FIFO, and holding a read end keeps writes from failing
/// with `EPIPE` between readers.
fn open_nonblocking(path: &str) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    options.open(path)
}

/// Largest write POSIX makes atomic on a pipe (`PIPE_BUF`): such a write to a
/// non-blocking FIFO either transfers every byte or fails with `EAGAIN`.
const PIPE_ATOMIC: usize = 4096;

/// Write `bytes` to the non-blocking `out`, discarding whatever does not fit
/// while the FIFO is full (nobody is reading fast enough). Returns the number
/// of bytes actually written.
///
/// The data goes out in whole-frame pieces of at most [`PIPE_ATOMIC`] bytes, so a
/// full FIFO can only ever refuse a piece outright. One big write could stop
/// mid-frame, and the reader (raw s16le, no framing) would then play every
/// later sample on the wrong channel.
fn write_or_discard(
    out: &mut impl Write,
    bytes: &[u8],
    frame_bytes: usize,
) -> std::io::Result<usize> {
    let piece_len = (PIPE_ATOMIC / frame_bytes).max(1) * frame_bytes;
    let mut written = 0;
    for piece in bytes.chunks(piece_len) {
        let mut rest = piece;
        while !rest.is_empty() {
            match out.write(rest) {
                Ok(0) => return Ok(written),
                Ok(n) => {
                    written += n;
                    rest = &rest[n..];
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(written),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(written)
}

impl AudioOutput for FifoOutput {
    fn start(&mut self) -> Result<()> {
        let p = std::path::Path::new(&self.path);
        if !p.exists() {
            match std::process::Command::new("mkfifo")
                .arg(&self.path)
                .status()
            {
                Ok(s) if s.success() => info!("created FIFO at {}", self.path),
                _ => warn!("mkfifo failed for {}, opening anyway", self.path),
            }
        }
        let file = open_nonblocking(&self.path)
            .map_err(|e| RmpdError::Player(format!("cannot open FIFO {}: {e}", self.path)))?;
        self.file = Some(file);
        self.pause_state.set_paused(false);
        self.pacer.reset();
        info!("FIFO output started: {}", self.path);
        Ok(())
    }

    fn write(&mut self, samples: &[f32], _generation: u64) -> Result<()> {
        if self.is_paused() {
            return Ok(());
        }
        if let Some(file) = &mut self.file {
            convert::samples_to_s16le_into(samples, &mut self.conversion_buf);
            write_or_discard(file, &self.conversion_buf, self.frame_bytes)
                .map_err(|e| RmpdError::Player(format!("FIFO write error: {e}")))?;
        }
        self.pacer.add(samples.len());
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.file = None;
        self.pacer.reset();
        info!("FIFO output stopped");
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        self.pause_state.set_paused(true);
        self.pacer.pause();
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.pause_state.set_paused(false);
        self.pacer.resume();
        Ok(())
    }

    fn pause_state(&self) -> &PauseState {
        &self.pause_state
    }
    fn pause_state_mut(&mut self) -> &mut PauseState {
        &mut self.pause_state
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    fn format() -> AudioFormat {
        AudioFormat {
            sample_rate: 48_000,
            channels: 1,
            bits_per_sample: 16,
        }
    }

    /// With no reader at all, start and write must neither block nor fail,
    /// even once the kernel pipe buffer is full.
    #[test]
    fn writes_without_a_reader_neither_block_nor_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.fifo");
        let mut out = FifoOutput::new(path.to_str().unwrap(), format());
        out.start().expect("start must not wait for a reader");
        let chunk = vec![0.25_f32; 4800]; // 0.1 s per write
        let started = std::time::Instant::now();
        // 1 s of audio is more than a 64 KiB pipe holds (~0.68 s).
        for _ in 0..10 {
            out.write(&chunk, 0)
                .expect("a full FIFO discards, never fails");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        out.stop().unwrap();
    }

    /// A full FIFO must refuse whole frames: the 64 KiB pipe buffer is not a multiple of a
    /// 3-channel s16le frame, so a single oversized write would end mid-frame.
    #[test]
    fn a_full_fifo_never_splits_a_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.fifo");
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 3,
            bits_per_sample: 16,
        };
        let mut out = FifoOutput::new(path.to_str().unwrap(), format);
        out.start().unwrap();
        let mut reader = open_nonblocking(path.to_str().unwrap()).unwrap();
        let chunk = vec![0.25_f32; 3 * 4800];
        for _ in 0..10 {
            out.write(&chunk, 0).unwrap();
        }
        let mut got = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert!(!got.is_empty());
        assert_eq!(got.len() % 6, 0, "the FIFO holds a partial frame");
    }

    #[test]
    fn a_reader_receives_the_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.fifo");
        let mut out = FifoOutput::new(path.to_str().unwrap(), format());
        out.start().unwrap();
        let mut reader = open_nonblocking(path.to_str().unwrap()).unwrap();
        out.write(&[0.5_f32; 480], 0).unwrap();
        let mut buf = vec![0u8; 960];
        let mut got = 0;
        while got < buf.len() {
            match reader.read(&mut buf[got..]) {
                Ok(n) if n > 0 => got += n,
                _ => break,
            }
        }
        assert_eq!(got, 960);
        assert_eq!(&buf[..2], &convert::f32_to_i16(0.5).to_le_bytes());
    }
}
