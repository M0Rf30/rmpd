// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trait shared by all audio output backends.

use rmpd_core::config::ResamplerQuality;
use rmpd_core::error::Result;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// The playcore resampler quality for a configured one.
pub(crate) fn resampler_quality(quality: ResamplerQuality) -> playcore::resample::ResamplerQuality {
    use playcore::resample::ResamplerQuality as Q;
    match quality {
        ResamplerQuality::SincBest => Q::SincBest,
        ResamplerQuality::SincMedium => Q::SincMedium,
        ResamplerQuality::SincFast => Q::SincFast,
        ResamplerQuality::Linear => Q::Linear,
    }
}

/// Tracks pause state for output backends with simple flag-based pausing.
///
/// Backends that need hardware-level pause (e.g. cpal stream control) should
/// override the trait methods instead of relying on these defaults.
#[derive(Debug, Default)]
pub struct PauseState {
    paused: bool,
}

impl PauseState {
    pub fn new() -> Self {
        Self { paused: false }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
}

/// An audio output backend.
///
/// All methods are called from a blocking (non-async) thread.
pub trait AudioOutput: Send {
    /// Open the output device / file / pipe and prepare for playback.
    fn start(&mut self) -> Result<()>;

    /// Write interleaved f32 PCM samples (range −1.0 … +1.0).
    ///
    /// `generation` is the flush generation the chunk was decoded under. A backend that queues
    /// audio for a real-time callback must stamp the chunk with it, not with the current
    /// generation: a flush landing between the caller's staleness check and this call would
    /// otherwise revive pre-flush audio.
    fn write(&mut self, samples: &[f32], generation: u64) -> Result<()>;

    /// Stop playback and close the underlying resource.
    fn stop(&mut self) -> Result<()>;

    /// Access the embedded [`PauseState`].  Required for default
    /// `pause` / `resume` / `is_paused` implementations.
    fn pause_state(&self) -> &PauseState;

    /// Mutable access to the embedded [`PauseState`].
    fn pause_state_mut(&mut self) -> &mut PauseState;

    /// Whether this backend owns a real-time callback that itself applies
    /// pause-hold, flush-generation dropping, and gain (e.g. [`crate::output::CpalOutput`]
    /// via [`playcore::convert::SampleBuffer`]).
    ///
    /// `MultiOutput`'s worker uses this to decide how to treat a dequeued
    /// chunk: a self-managed backend gets every chunk forwarded unconditionally
    /// (its own callback decides what to do with pause/stale generations), while
    /// a non-self-managed backend (no real-time callback of its own — e.g. null,
    /// fifo, pipe, recorder, httpd) has pause-hold and flush-drop applied by the
    /// worker itself, and still gets the legacy write-time [`playcore::filter::VolumeFilter`].
    fn self_managed(&self) -> bool {
        false
    }

    /// Sample rate (Hz) of the frames this backend's real-time callback counts
    /// into `OutputControl::played_frames`, when it differs from the decoded
    /// stream's rate (an output that resamples to the device rate). `None`
    /// means the decoded rate.
    fn played_frame_rate(&self) -> Option<u32> {
        None
    }

    /// Wire the engine's stop flag. While it is set, teardown (a user stop)
    /// skips waiting for queued audio to play out instead of draining it.
    ///
    /// A song change does not rely on this flag alone: `play()` clears it
    /// before old outputs are dropped, so outputs also drop their queue when
    /// the flush generation moved past the audio they last queued.
    fn set_stop_flag(&mut self, _stop_flag: Arc<AtomicBool>) {}

    /// Pause: stop consuming samples (silence / no-op writes).
    fn pause(&mut self) -> Result<()> {
        self.pause_state_mut().set_paused(true);
        Ok(())
    }

    /// Resume after a pause.
    fn resume(&mut self) -> Result<()> {
        self.pause_state_mut().set_paused(false);
        Ok(())
    }

    /// Whether the output is currently paused.
    fn is_paused(&self) -> bool {
        self.pause_state().is_paused()
    }
}
