// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::audio_output::{AudioOutput, PauseState};
use crate::bounded_send::{
    ChunkPool, DrainGuard, DrainSpec, ReopenGuard, STALL_TIMEOUT, SendFailure, StreamError,
    drain_before_close, generation_is_stale, new_stream_error, send_chunk,
};
use crate::cpal_utils::CpalDeviceConfig;
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use playcore::control::OutputControl;
use playcore::convert::{self, Chunk, GainRamp, SampleBuffer};
use playcore::resample::StreamResampler;
use rmpd_core::config::ResamplerQuality;
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::AudioFormat;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};

/// PCM sync-channel depth (in chunks) for a requested buffer time. Each chunk
/// the engine sends holds ~4096 interleaved samples; the channel is sized to
/// hold `buffer_time_ms` worth of audio and clamped to a minimum of 4 so the
/// realtime callback never starves on a cold start. A `buffer_time_ms` of 0
/// falls back to a safe default depth.
pub(crate) fn channel_depth(buffer_time_ms: u32, sample_rate: u32, channels: usize) -> usize {
    const SAMPLES_PER_CHUNK: u64 = 4096;
    if buffer_time_ms == 0 {
        return 32;
    }
    let samples_needed =
        u64::from(buffer_time_ms) * u64::from(sample_rate) * channels as u64 / 1000;
    samples_needed.div_ceil(SAMPLES_PER_CHUNK).max(4) as usize
}

pub struct CpalOutput {
    device: Device,
    stream: Option<Stream>,
    sample_sender: Option<SyncSender<Chunk<f32>>>,
    /// Spent chunk buffers coming back from the real-time callback.
    pool: Option<ChunkPool<f32>>,
    config: StreamConfig,
    pause_state: PauseState,
    resampler: Option<StreamResampler>,
    /// Channel count of the decoded stream; differs from `config.channels`
    /// when the device only offers another layout (see [`remap_channels`]).
    source_channels: usize,
    /// Last error reported by the stream's error callback; a dead stream
    /// fails `write` instead of letting it wait on a channel nobody drains.
    stream_error: StreamError,
    /// Limits reopening a stream that stopped taking audio (see `write`).
    reopen: ReopenGuard,
    /// Output buffer time in milliseconds; sizes the sync-channel depth.
    buffer_time_ms: u32,
    /// Depth of the live sample channel (set by [`Self::start`]); [`Self::stop`]
    /// needs it to wait for the channel to drain.
    channel_depth: usize,
    /// Length (samples, device rate) of the last chunk sent: the device
    /// callback may still be playing it when the channel reads as empty.
    last_chunk_len: usize,
    /// Largest chunk sent since [`Self::start`]; sizes the drain timeout.
    max_chunk_len: usize,
    /// Flush generation of the audio last handed to the resampler/channel.
    /// Teardown compares it with the live generation: a flush since then means
    /// the buffered audio and resampler tail belong to a discarded stream.
    last_queued_generation: Option<u64>,
    /// The engine's stop flag (see [`Self::set_stop_flag`]): aborts the wait in
    /// [`Self::stop`] so a deliberate stop does not drain the queued tail.
    stop_flag: Option<Arc<AtomicBool>>,
    /// Shared, lock-free pause/flush/gain state. The real-time callback
    /// reads this directly — see module docs on [`playcore::convert::SampleBuffer`].
    control: Arc<OutputControl>,
}

impl CpalOutput {
    pub fn new(
        format: AudioFormat,
        quality: ResamplerQuality,
        buffer_time_ms: u32,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        Self::build(format, quality, buffer_time_ms, format.sample_rate, control)
    }

    /// Open the cpal stream at `target_device_rate` instead of
    /// `format.sample_rate`. The built-in resampler bridges the gap when they
    /// differ. Used by the DSD-to-PCM path to drive cpal at the device's native
    /// rate (e.g. 48000 Hz) rather than an advertised-but-resampled rate
    /// (e.g. 88200 Hz on a PipeWire 48 kHz graph), which prevents buffer
    /// underruns and keeps DSD ultrasonic shaped noise out of the audible band.
    pub fn with_target_rate(
        format: AudioFormat,
        quality: ResamplerQuality,
        buffer_time_ms: u32,
        target_device_rate: u32,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        Self::build(format, quality, buffer_time_ms, target_device_rate, control)
    }

    fn build(
        format: AudioFormat,
        quality: ResamplerQuality,
        buffer_time_ms: u32,
        requested_device_rate: u32,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        let device_config = CpalDeviceConfig::new(requested_device_rate, format.channels as u16)?;

        // If the device could not take the requested rate, CpalDeviceConfig
        // selected a supported one; resample to bridge the difference so the
        // file plays regardless of hardware constraints.
        let device_rate = device_config.config.sample_rate;
        let resampler = if device_rate != format.sample_rate {
            tracing::info!(
                "output device does not support {} Hz; resampling to {} Hz ({:?})",
                format.sample_rate,
                device_rate,
                quality
            );
            let rs = StreamResampler::new(
                format.sample_rate,
                device_rate,
                format.channels as usize,
                crate::audio_output::resampler_quality(quality),
            );
            // Playing without it would run at the wrong speed: fail the output.
            Some(rs.ok_or_else(|| {
                RmpdError::Player(format!(
                    "failed to build resampler {} -> {} Hz",
                    format.sample_rate, device_rate
                ))
            })?)
        } else {
            None
        };

        Ok(Self {
            device: device_config.device,
            stream: None,
            sample_sender: None,
            pool: None,
            config: device_config.config,
            pause_state: PauseState::new(),
            resampler,
            source_channels: format.channels as usize,
            stream_error: new_stream_error(),
            reopen: ReopenGuard::default(),
            buffer_time_ms,
            channel_depth: 0,
            last_chunk_len: 0,
            max_chunk_len: 0,
            last_queued_generation: None,
            stop_flag: None,
            control,
        })
    }

    /// Whether the default output device natively supports `rate`. Lets callers
    /// prefer a bit-exact rate before falling back to resampling.
    pub fn supports_rate(rate: u32) -> bool {
        CpalDeviceConfig::default_device_supports_rate(rate)
    }

    /// The default output device's preferred sample rate (Hz), if known.
    pub fn default_output_rate() -> Option<u32> {
        CpalDeviceConfig::default_output_rate()
    }

    #[cfg(feature = "jack")]
    pub fn new_jack(
        format: AudioFormat,
        buffer_time_ms: u32,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        let device_config = CpalDeviceConfig::new_jack(format.sample_rate, format.channels as u16)?;
        Ok(Self {
            device: device_config.device,
            stream: None,
            sample_sender: None,
            pool: None,
            config: device_config.config,
            pause_state: PauseState::new(),
            resampler: None,
            source_channels: format.channels as usize,
            stream_error: new_stream_error(),
            reopen: ReopenGuard::default(),
            buffer_time_ms,
            channel_depth: 0,
            last_chunk_len: 0,
            max_chunk_len: 0,
            last_queued_generation: None,
            stop_flag: None,
            control,
        })
    }

    #[cfg(all(feature = "asio", target_os = "windows"))]
    pub fn new_asio(
        format: AudioFormat,
        buffer_time_ms: u32,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        let device_config = CpalDeviceConfig::new_asio(format.sample_rate, format.channels as u16)?;
        Ok(Self {
            device: device_config.device,
            stream: None,
            sample_sender: None,
            pool: None,
            config: device_config.config,
            pause_state: PauseState::new(),
            resampler: None,
            source_channels: format.channels as usize,
            stream_error: new_stream_error(),
            reopen: ReopenGuard::default(),
            buffer_time_ms,
            channel_depth: 0,
            last_chunk_len: 0,
            max_chunk_len: 0,
            last_queued_generation: None,
            stop_flag: None,
            control,
        })
    }

    pub fn start(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }

        let mut device_config = CpalDeviceConfig {
            device: self.device.clone(),
            config: self.config,
            sample_format: SampleFormat::F32,
        };
        let sample_format = device_config.find_pcm_format()?;

        // Compute channel depth from buffer_time_ms.  Each chunk sent over the
        // channel holds ~4096 samples across all channels (the engine's decode
        // loop writes BUFFER_SIZE = 4096 samples per iteration).  We divide the
        // desired buffer by the chunk size and clamp to a minimum of 4 so the
        // device callback never starves on a cold start.
        let channel_depth = channel_depth(
            self.buffer_time_ms,
            self.config.sample_rate,
            self.config.channels as usize,
        );
        let (tx, rx) = sync_channel::<Chunk<f32>>(channel_depth);
        // Queue plus the chunk in the callback's hands and one being built.
        let (recycle_tx, pool) = ChunkPool::new(channel_depth + 2);
        let channels = self.config.channels as usize;
        let control = self.control.clone();
        *self.stream_error.lock() = None;
        let stream_error = self.stream_error.clone();

        let stream = match sample_format {
            SampleFormat::F32 => {
                let mut buf =
                    SampleBuffer::new(rx, control.clone(), channels).with_recycler(recycle_tx);
                let mut ramp = GainRamp::new(self.config.sample_rate, channels, control.gain());
                self.device
                    .build_output_stream(
                        self.config,
                        move |data: &mut [f32], _: &cpal::CallbackInfo| {
                            for sample in data.iter_mut() {
                                let raw = buf.next_sample();
                                *sample = ramp.apply(raw, control.gain());
                            }
                        },
                        move |err| {
                            tracing::error!("pcm output error: {}", err);
                            *stream_error.lock() = Some(err.to_string());
                        },
                        None,
                    )
                    .map_err(|e| RmpdError::Player(format!("Failed to build F32 stream: {e}")))?
            }
            SampleFormat::I16 => {
                let mut buf =
                    SampleBuffer::new(rx, control.clone(), channels).with_recycler(recycle_tx);
                let mut ramp = GainRamp::new(self.config.sample_rate, channels, control.gain());
                self.device
                    .build_output_stream(
                        self.config,
                        move |data: &mut [i16], _: &cpal::CallbackInfo| {
                            for sample in data.iter_mut() {
                                let raw = buf.next_sample();
                                *sample = convert::f32_to_i16(ramp.apply(raw, control.gain()));
                            }
                        },
                        move |err| {
                            tracing::error!("pcm output error: {}", err);
                            *stream_error.lock() = Some(err.to_string());
                        },
                        None,
                    )
                    .map_err(|e| RmpdError::Player(format!("Failed to build I16 stream: {e}")))?
            }
            SampleFormat::I32 => {
                let mut buf =
                    SampleBuffer::new(rx, control.clone(), channels).with_recycler(recycle_tx);
                let mut ramp = GainRamp::new(self.config.sample_rate, channels, control.gain());
                self.device
                    .build_output_stream(
                        self.config,
                        move |data: &mut [i32], _: &cpal::CallbackInfo| {
                            for sample in data.iter_mut() {
                                let raw = buf.next_sample();
                                *sample = convert::f32_to_i32(ramp.apply(raw, control.gain()));
                            }
                        },
                        move |err| {
                            tracing::error!("pcm output error: {}", err);
                            *stream_error.lock() = Some(err.to_string());
                        },
                        None,
                    )
                    .map_err(|e| RmpdError::Player(format!("Failed to build I32 stream: {e}")))?
            }
            _ => {
                return Err(RmpdError::Player(format!(
                    "Unsupported sample format: {sample_format:?}"
                )));
            }
        };

        stream
            .start()
            .map_err(|e| RmpdError::Player(format!("Failed to start stream: {e}")))?;

        self.stream = Some(stream);
        self.sample_sender = Some(tx);
        self.pool = Some(pool);
        self.channel_depth = channel_depth;
        self.last_chunk_len = 0;
        self.max_chunk_len = 0;
        self.last_queued_generation = None;
        self.pause_state.set_paused(false);

        tracing::info!(
            "pcm output started: {:?} format, {} Hz, {} channels",
            sample_format,
            self.config.sample_rate,
            self.config.channels
        );

        Ok(())
    }

    pub fn write(&mut self, samples: &[f32], generation: u64) -> Result<usize> {
        // Pause is handled entirely in the real-time callback (it holds
        // position and does not drain the channel); writes must keep
        // flowing so post-seek/pre-fill audio decoded while paused is ready
        // the instant playback resumes (see `SampleBuffer::next_sample`).

        // Resample to the device rate when required (bridges unsupported
        // rates), then map the decoded layout onto the device's when they
        // differ. Only the plain pass-through builds its chunk from a recycled
        // buffer; the others allocate theirs, so they still take (and free,
        // here, off the audio thread) one spent buffer to keep the pool from
        // filling up with buffers nothing reuses.
        let device_channels = self.config.channels as usize;
        let same_layout = self.source_channels == device_channels;
        let resampled = self.resampler.as_mut().map(|rs| rs.process(samples));
        let out = match (resampled, same_layout) {
            (None, true) => match &self.pool {
                Some(pool) => pool.filled(samples),
                None => samples.to_vec(),
            },
            (resampled, _) => {
                if let Some(pool) = &self.pool {
                    drop(pool.take());
                }
                let input = resampled.as_deref().unwrap_or(samples);
                if same_layout {
                    resampled.unwrap_or_default()
                } else {
                    remap_channels(input, self.source_channels, device_channels)
                }
            }
        };
        let n = out.len();

        if self.sample_sender.is_none() {
            return Err(RmpdError::Player("Output not started".to_owned()));
        }
        // Recorded even for a chunk the resampler buffers whole (n == 0): the
        // generation defines the stream that buffered input belongs to.
        self.last_queued_generation = Some(generation);
        if n == 0 {
            return Ok(0);
        }
        self.last_chunk_len = n;
        self.max_chunk_len = self.max_chunk_len.max(n);
        let chunk = Chunk::new(generation, out);
        // Stop-aware: a device that stopped draining must fail the write, not
        // hang the output worker (and with it `stop`).
        let Err(failure) = self.send(chunk) else {
            return Ok(n);
        };
        // The stream stopped taking audio or reported an error. A fresh
        // stream on the same device often plays again (as it does on the next
        // song): reopen it and keep playing. The audio still queued for the
        // old stream (up to `buffer_time`) is lost.
        if !self.reopen.allow(self.control.played_frames()) {
            return Err(failure.error);
        }
        tracing::warn!("{}; reopening the device", failure.error);
        self.stop_inner(false)?;
        self.start()?;
        self.send(failure.chunk).map_err(|f| f.error)?;
        self.last_chunk_len = n;
        self.max_chunk_len = n;
        self.last_queued_generation = Some(generation);
        Ok(n)
    }

    /// Queue the resampler's tail (a short final chunk plus its filter delay)
    /// at the end of the stream.
    fn finish(&mut self, generation: u64) -> Result<()> {
        let Some(tail) = prepare_resampler_tail(
            &mut self.resampler,
            true,
            generation,
            self.last_queued_generation,
            self.source_channels,
            usize::from(self.config.channels),
        ) else {
            return Ok(());
        };
        self.last_chunk_len = tail.samples.len();
        self.max_chunk_len = self.max_chunk_len.max(self.last_chunk_len);
        self.send(tail).map_err(|failure| failure.error)
    }

    /// Queue `chunk` for the real-time callback (see [`send_chunk`]).
    fn send(&self, chunk: Chunk<f32>) -> std::result::Result<(), SendFailure<f32>> {
        let Some(sender) = &self.sample_sender else {
            return Err(SendFailure {
                error: RmpdError::Player("Output not started".to_owned()),
                chunk,
            });
        };
        send_chunk(
            sender,
            chunk,
            &self.control,
            Some(&self.stream_error),
            STALL_TIMEOUT,
            "audio output",
        )
    }

    pub fn pause(&mut self) -> Result<()> {
        // The stream keeps running: the real-time callback plays silence
        // while `control.paused` is set. No hardware pause (`stream.pause()`):
        // on PipeWire's ALSA plugin the stream never runs again after
        // `start()`, stalling playback on resume (issue #52).
        self.pause_state.set_paused(true);
        Ok(())
    }

    pub fn resume(&mut self) -> Result<()> {
        self.pause_state.set_paused(false);
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        self.stop_inner(true)
    }

    fn stop_inner(&mut self, drain: bool) -> Result<()> {
        let generation = self.control.generation();
        let stale = generation_is_stale(self.last_queued_generation, generation);
        let stream_failed = self.stream_error.lock().is_some();
        let guard = DrainGuard {
            stream_open: self.stream.is_some(),
            paused: self.pause_state.is_paused(),
            stop_requested: self.stop_requested(),
            stream_failed,
            stale,
            stop: self.stop_flag.as_deref(),
            stream_error: Some(&self.stream_error),
        };
        let will_drain = drain && guard.should_drain();
        if !will_drain {
            if drain {
                if let Some(reason) = guard.skip_reason() {
                    tracing::debug!("teardown drain skipped: {reason:?}");
                }
            } else {
                tracing::debug!("teardown drain skipped: reopen");
            }
        }
        // The resampler tail (a short final chunk plus its filter delay) is
        // only flushed when the stream is actually ending: on a reopen the
        // next write continues the same stream, so discarding the buffered
        // input would drop audio. A stale generation drops it instead of
        // stamping pre-flush audio with the live generation; a teardown that
        // skips the drain (paused, stop requested, failed stream) discards the
        // tail with the stream instead of flushing it for nothing.
        let tail = prepare_resampler_tail(
            &mut self.resampler,
            will_drain,
            generation,
            self.last_queued_generation,
            self.source_channels,
            usize::from(self.config.channels),
        );
        // Dropping the stream discards whatever the device callback has not
        // played yet — up to the whole channel. At a queue end or a format
        // change that is the last half second of the track, so wait (bounded,
        // abortable) for the channel to drain first.
        if will_drain && let Some(sender) = &self.sample_sender {
            let spec = DrainSpec {
                depth: self.channel_depth,
                max_chunk_samples: self.max_chunk_len,
                last_chunk_samples: self.last_chunk_len,
                sample_rate: self.config.sample_rate,
                channels: usize::from(self.config.channels),
            };
            drain_before_close(sender, tail, &spec, guard);
        }
        if let Some(stream) = self.stream.take() {
            drop(stream);
        }
        self.sample_sender = None;
        self.pool = None;
        self.channel_depth = 0;
        self.last_chunk_len = 0;
        self.max_chunk_len = 0;
        self.last_queued_generation = None;
        self.pause_state.set_paused(false);
        Ok(())
    }

    /// Wire the engine's stop flag so teardown can skip the drain.
    pub fn set_stop_flag(&mut self, stop_flag: Arc<AtomicBool>) {
        self.stop_flag = Some(stop_flag);
    }

    fn stop_requested(&self) -> bool {
        self.stop_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    pub fn is_paused(&self) -> bool {
        self.pause_state.is_paused()
    }
}

/// Prepare the resampler for stream teardown. On a closing stream (`drain`)
/// flush the buffered tail, stamped with the generation the buffered input was
/// written under so a flush racing teardown still drops it in the callback. A
/// stale generation drops the buffered input without producing a tail, and a
/// reopen (`!drain`) leaves a live resampler untouched so the next write
/// continues the stream.
fn prepare_resampler_tail(
    resampler: &mut Option<StreamResampler>,
    drain: bool,
    live_generation: u64,
    last_queued_generation: Option<u64>,
    source_channels: usize,
    device_channels: usize,
) -> Option<Chunk<f32>> {
    let resampler = resampler.as_mut()?;
    if generation_is_stale(last_queued_generation, live_generation) {
        resampler.reset();
        return None;
    }
    if !drain {
        return None;
    }
    let tail = resampler.flush();
    if tail.is_empty() {
        return None;
    }
    let tail = if source_channels == device_channels {
        tail
    } else {
        remap_channels(&tail, source_channels, device_channels)
    };
    Some(Chunk::new(
        last_queued_generation.unwrap_or(live_generation),
        tail,
    ))
}

/// Convert interleaved `input` of `from` channels to `to` channels.
///
/// Mono is replicated to every output channel; 5.1 (SMPTE order) folds to
/// stereo with the ITU coefficients; anything else folds by averaging the
/// input channels that map onto each output channel (`i % to`), and widens by
/// copying the shared channels and leaving the extra ones silent.
pub(crate) fn remap_channels(input: &[f32], from: usize, to: usize) -> Vec<f32> {
    let from = from.max(1);
    let to = to.max(1);
    let frames = input.len() / from;
    let mut out = Vec::with_capacity(frames * to);
    for frame in input.chunks_exact(from) {
        if from == 1 {
            out.extend(std::iter::repeat_n(frame[0], to));
        } else if from == 6 && to == 2 {
            const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
            let norm = 1.0 + 2.0 * K;
            out.push((frame[0] + K * frame[2] + K * frame[4]) / norm);
            out.push((frame[1] + K * frame[2] + K * frame[5]) / norm);
        } else if from > to {
            for o in 0..to {
                let (sum, n) = frame
                    .iter()
                    .skip(o)
                    .step_by(to)
                    .fold((0.0f32, 0u32), |(s, n), &v| (s + v, n + 1));
                out.push(sum / n as f32);
            }
        } else {
            out.extend_from_slice(frame);
            out.extend(std::iter::repeat_n(0.0, to - from));
        }
    }
    out
}

impl Drop for CpalOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl AudioOutput for CpalOutput {
    fn start(&mut self) -> rmpd_core::error::Result<()> {
        CpalOutput::start(self)
    }
    fn write(&mut self, samples: &[f32], generation: u64) -> rmpd_core::error::Result<()> {
        CpalOutput::write(self, samples, generation).map(|_| ())
    }
    fn finish(&mut self, generation: u64) -> rmpd_core::error::Result<()> {
        CpalOutput::finish(self, generation)
    }
    fn stop(&mut self) -> rmpd_core::error::Result<()> {
        CpalOutput::stop(self)
    }
    fn pause_state(&self) -> &PauseState {
        &self.pause_state
    }
    fn pause_state_mut(&mut self) -> &mut PauseState {
        &mut self.pause_state
    }
    fn pause(&mut self) -> rmpd_core::error::Result<()> {
        CpalOutput::pause(self)
    }
    fn resume(&mut self) -> rmpd_core::error::Result<()> {
        CpalOutput::resume(self)
    }
    fn is_paused(&self) -> bool {
        CpalOutput::is_paused(self)
    }
    fn played_frame_rate(&self) -> Option<u32> {
        // The callback counts frames of the (possibly resampled) device stream.
        Some(self.config.sample_rate)
    }
    fn self_managed(&self) -> bool {
        // The real-time callback (via SampleBuffer + GainRamp) owns
        // pause-hold, flush-generation dropping, and gain directly from
        // `control`; MultiOutput must forward chunks unconditionally.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{channel_depth, prepare_resampler_tail, remap_channels};
    use playcore::resample::StreamResampler;
    use rmpd_core::config::ResamplerQuality;

    fn resampler() -> Option<StreamResampler> {
        StreamResampler::new(
            44_100,
            48_000,
            2,
            crate::audio_output::resampler_quality(ResamplerQuality::Linear),
        )
    }

    #[test]
    fn channel_depth_scales_with_buffer_time() {
        // 500 ms @ 48 kHz stereo = 48000 samples; 48000 / 4096 -> ceil = 12.
        assert_eq!(channel_depth(500, 48_000, 2), 12);
        // A larger buffer / higher rate scales up proportionally.
        // 1000 ms @ 96 kHz stereo = 192000 samples; / 4096 -> ceil = 47.
        assert_eq!(channel_depth(1_000, 96_000, 2), 47);
    }

    #[test]
    fn channel_depth_zero_uses_safe_default() {
        assert_eq!(channel_depth(0, 48_000, 2), 32);
    }

    #[test]
    fn channel_depth_clamps_to_minimum() {
        // Tiny buffer would round to 1 chunk, but we never go below 4.
        assert_eq!(channel_depth(1, 8_000, 1), 4);
    }

    #[test]
    fn mono_is_replicated_to_every_device_channel() {
        assert_eq!(
            remap_channels(&[0.5, -0.5], 1, 2),
            vec![0.5, 0.5, -0.5, -0.5]
        );
    }

    #[test]
    fn surround_folds_to_stereo_without_clipping() {
        // L R C LFE Ls Rs at full scale in every channel: the fold must stay
        // within [-1, 1] for the channels that feed each side.
        let out = remap_channels(&[1.0; 6], 6, 2);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|&v| (v - 1.0).abs() < 1e-5), "{out:?}");
        // Only the left channel set: right stays silent.
        let out = remap_channels(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], 6, 2);
        assert!(out[0] > 0.0 && out[1] == 0.0, "{out:?}");
    }

    #[test]
    fn resampler_tail_is_stamped_with_the_generation_it_was_written_under() {
        let mut rs = resampler();
        rs.as_mut().unwrap().process(&vec![0.1f32; 4096 * 2]);
        let tail = prepare_resampler_tail(&mut rs, true, 5, Some(5), 2, 2)
            .expect("a closing stream must flush its buffered tail");
        assert_eq!(tail.generation, 5);
        assert!(!tail.samples.is_empty());
    }

    #[test]
    fn resampler_tail_is_mapped_to_the_device_channels() {
        let tail_len = |device_channels| {
            let mut rs = StreamResampler::new(
                44_100,
                48_000,
                1,
                crate::audio_output::resampler_quality(ResamplerQuality::Linear),
            );
            rs.as_mut().unwrap().process(&vec![0.1f32; 4096]);
            prepare_resampler_tail(&mut rs, true, 5, Some(5), 1, device_channels)
                .expect("tail")
                .samples
                .len()
        };
        assert_eq!(tail_len(2), tail_len(1) * 2);
    }

    #[test]
    fn resampler_tail_is_dropped_after_a_flush() {
        let mut rs = resampler();
        rs.as_mut().unwrap().process(&vec![0.1f32; 4096 * 2]);
        // A flush bumped the live generation after audio was written: the
        // buffered pre-flush input must not be flushed into the new stream.
        assert!(
            prepare_resampler_tail(&mut rs, true, 6, Some(5), 2, 2).is_none(),
            "stale tail must be dropped, not queued"
        );
        // The resampler was reset, so nothing stale remains for later flushes.
        let stale = prepare_resampler_tail(&mut rs, true, 6, Some(5), 2, 2);
        assert!(stale.is_none());
        assert!(rs.as_mut().unwrap().flush().is_empty());
    }

    #[test]
    fn reopen_keeps_resampler_input_for_the_continued_stream() {
        let mut rs = resampler();
        rs.as_mut().unwrap().process(&vec![0.1f32; 4096 * 2]);
        // Reopen path: not closing the stream, so do not flush/discard input.
        assert!(prepare_resampler_tail(&mut rs, false, 5, Some(5), 2, 2).is_none());
        let tail = prepare_resampler_tail(&mut rs, true, 5, Some(5), 2, 2)
            .expect("buffered input survived the reopen");
        assert!(!tail.samples.is_empty());
    }

    #[test]
    fn generic_fold_and_widen_keep_frame_count() {
        // 4 -> 2: averages channels 0,2 and 1,3.
        assert_eq!(remap_channels(&[1.0, 0.0, 0.0, 1.0], 4, 2), vec![0.5, 0.5]);
        // 2 -> 4: extra channels silent.
        assert_eq!(
            remap_channels(&[0.25, 0.75], 2, 4),
            vec![0.25, 0.75, 0.0, 0.0]
        );
    }
}
