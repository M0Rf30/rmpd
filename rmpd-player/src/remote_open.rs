// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Opens the upcoming remote song on its own thread and decodes the audio a
//! crossfade needs from it, so a slow server cannot hold up the song that is
//! still playing.

use crate::engine::PlaybackEngine;
use playcore::SymphoniaDecoder;
use rmpd_core::error::Result;
use rmpd_core::playback::PlaybackSong;
use rmpd_core::song::{AudioFormat, Song};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use tracing::warn;

/// Samples decoded per step.
const CHUNK: usize = 4096;

/// A decoder together with samples already decoded from it, which
/// [`read`](Self::read) returns first.
pub(crate) struct PlaybackDecoder {
    inner: SymphoniaDecoder,
    decoded: Vec<f32>,
    /// Samples of `decoded` already read.
    taken: usize,
}

impl PlaybackDecoder {
    pub(crate) fn new(inner: SymphoniaDecoder) -> Self {
        Self {
            inner,
            decoded: Vec::new(),
            taken: 0,
        }
    }

    /// Samples that can be read without decoding.
    pub(crate) fn buffered(&self) -> usize {
        self.decoded.len() - self.taken
    }

    pub(crate) fn read(&mut self, buffer: &mut [f32]) -> Result<usize> {
        if self.buffered() == 0 {
            return Ok(self.inner.read(buffer)?);
        }
        let n = self.buffered().min(buffer.len());
        buffer[..n].copy_from_slice(&self.decoded[self.taken..self.taken + n]);
        self.taken += n;
        if self.buffered() == 0 {
            self.decoded = Vec::new();
            self.taken = 0;
        }
        Ok(n)
    }

    pub(crate) fn seek(&mut self, position: f64) -> Result<()> {
        self.inner.seek(position)?;
        self.decoded = Vec::new();
        self.taken = 0;
        Ok(())
    }

    /// Decode until `samples` are buffered, or until `enough` is set. `false`
    /// when the song ends, fails or changes its format before that.
    fn buffer(&mut self, samples: usize, enough: &AtomicBool) -> bool {
        let generation = self.inner.format_generation();
        let mut chunk = [0.0f32; CHUNK];
        while self.buffered() < samples && !enough.load(Ordering::Acquire) {
            match self.inner.read(&mut chunk) {
                Ok(n) if n > 0 && self.inner.format_generation() == generation => {
                    self.decoded.extend_from_slice(&chunk[..n]);
                }
                _ => return false,
            }
        }
        true
    }
}

impl Deref for PlaybackDecoder {
    type Target = SymphoniaDecoder;

    fn deref(&self) -> &SymphoniaDecoder {
        &self.inner
    }
}

impl DerefMut for PlaybackDecoder {
    fn deref_mut(&mut self) -> &mut SymphoniaDecoder {
        &mut self.inner
    }
}

/// Whether a decoder's output can follow audio of `format` on the same outputs.
pub(crate) fn matches_format(decoder: &SymphoniaDecoder, format: AudioFormat) -> bool {
    !decoder.is_dsd()
        && decoder.format().sample_rate == format.sample_rate
        && decoder.format().channels == format.channels
}

/// A remote song being opened. Dropping it does not wait: the thread ends once
/// its work succeeds, fails or is stopped.
pub(crate) struct RemoteOpen {
    song: Arc<Song>,
    result: mpsc::Receiver<Option<PlaybackDecoder>>,
    /// Set when the song is needed now, however little of it is decoded.
    enough: Arc<AtomicBool>,
    /// The outcome, once it has been received.
    done: Option<Option<PlaybackDecoder>>,
}

impl RemoteOpen {
    /// Whether opening `next` can wait on a server.
    pub(crate) fn is_remote(next: &PlaybackSong) -> bool {
        rmpd_stream::is_input_uri(next.resolved_path.as_str())
    }

    /// Start opening `next` at the start of its range and, if it can follow
    /// audio of `format`, decoding its first `samples`. Raising `stop` abandons
    /// it.
    pub(crate) fn start(
        next: &PlaybackSong,
        samples: usize,
        format: AudioFormat,
        stop: &Arc<AtomicBool>,
    ) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let enough = Arc::new(AtomicBool::new(false));
        let (path, range) = (next.resolved_path.clone(), next.range);
        let (thread_stop, thread_enough) = (Arc::clone(stop), Arc::clone(&enough));
        // Without a thread the sender is dropped, which reads as a failed open.
        if let Err(e) = std::thread::Builder::new()
            .name("rmpd-next-open".to_owned())
            .spawn(move || {
                let opened = crate::decoder::open_cancellable(path.as_std_path(), &thread_stop)
                    .inspect_err(|e| warn!("cannot open the next song: {e}"))
                    .ok()
                    .map(PlaybackDecoder::new)
                    .and_then(|mut decoder| {
                        PlaybackEngine::seek_to_range_start(&mut decoder, range);
                        let usable = !matches_format(&decoder, format)
                            || decoder.buffer(samples, &thread_enough);
                        usable.then_some(decoder)
                    });
                let _ = tx.send(opened);
            })
        {
            warn!("cannot start a thread to open the next song: {e}");
        }
        Self {
            song: Arc::clone(&next.song),
            result,
            enough,
            done: None,
        }
    }

    /// Whether this opens `next`.
    pub(crate) fn is_for(&self, next: &PlaybackSong) -> bool {
        Arc::ptr_eq(&self.song, &next.song)
    }

    /// Whether [`wait`](Self::wait) returns at once.
    pub(crate) fn is_done(&mut self) -> bool {
        if self.done.is_none() {
            self.done = match self.result.try_recv() {
                Ok(opened) => Some(opened),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            };
        }
        self.done.is_some()
    }

    /// The decoder, or `None` when the song could not be opened. Does not wait
    /// for the rest of the samples to be decoded.
    pub(crate) fn wait(self) -> Option<PlaybackDecoder> {
        self.enough.store(true, Ordering::Release);
        self.done
            .unwrap_or_else(|| self.result.recv().ok().flatten())
    }
}
