// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::bounded_send::{
    ChunkPool, STALL_TIMEOUT, StreamError, drain_channel, new_stream_error, send_chunk,
};
/// DoP-specific audio output using integer samples
/// DoP requires exact bit patterns, so we use I32 format instead of F32
use crate::cpal_utils::CpalDeviceConfig;
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use playcore::control::OutputControl;
use playcore::convert::{Chunk, SampleBuffer};
use rmpd_core::error::{Result, RmpdError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

/// Depth of the sample channel between the decode thread and the device.
const CHANNEL_DEPTH: usize = 32;

/// Upper bound on how long [`DopOutput::stop`] waits for the channel to
/// drain (~the buffered audio, 32 chunks of a few ms each, plus slack).
const DRAIN_TIMEOUT: Duration = Duration::from_millis(600);

/// Outcome of a bounded send on the DoP sample channel.
enum SendOutcome {
    Sent,
    TimedOut,
    Disconnected,
}

/// Send on the bounded channel, waiting up to `timeout` for space via
/// non-blocking `try_send` retries. `std::sync::mpsc` has no stable timed send,
/// and a plain blocking `send` would hang forever if the output callback stalls
/// (device xrun/disconnect) — leaking the exclusive ALSA device.
fn send_bounded(
    sender: &SyncSender<Chunk<i32>>,
    mut payload: Chunk<i32>,
    timeout: Duration,
    stop_flag: Option<&AtomicBool>,
) -> SendOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        match sender.try_send(payload) {
            Ok(()) => return SendOutcome::Sent,
            Err(TrySendError::Disconnected(_)) => return SendOutcome::Disconnected,
            Err(TrySendError::Full(returned)) => {
                if Instant::now() >= deadline
                    || stop_flag.is_some_and(|flag| flag.load(Ordering::Acquire))
                {
                    return SendOutcome::TimedOut;
                }
                payload = returned;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// Wait until the real-time callback has played `primer_frames` of priming
/// silence, then zero the played-frame counter so the primer does not count
/// as playback. Only valid before any song audio was written (nothing else
/// can be counted then). Returns `false`, leaving the counter alone, when the
/// primer was not fully consumed within `timeout`.
fn settle_primer(control: &OutputControl, primer_frames: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while control.played_frames() < primer_frames {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    control.reset_played_frames();
    true
}

pub struct DopOutput {
    device: Device,
    stream: Option<Stream>,
    sample_sender: Option<SyncSender<Chunk<i32>>>,
    /// Spent chunk buffers coming back from the real-time callback.
    pool: Option<ChunkPool<i32>>,
    config: StreamConfig,
    is_paused: bool,
    /// Shared, lock-free pause/flush state read directly by the real-time
    /// callback — see [`playcore::convert::SampleBuffer`]. DoP is a bit-exact
    /// passthrough so `control.gain()` is intentionally NOT applied here
    /// (matches the pre-existing behaviour of not attenuating DoP streams).
    control: Arc<OutputControl>,
    /// Latest error reported by the stream's error callback, so a dead DAC fails
    /// the write instead of silently swallowing audio.
    stream_error: StreamError,
    /// The engine's stop flag (see [`Self::set_stop_flag`]): skips draining
    /// the buffered tail in [`Self::stop`] when the engine is stopping on
    /// purpose.
    stop_flag: Option<Arc<AtomicBool>>,
}

impl DopOutput {
    pub fn new(sample_rate: u32, channels: u8, control: Arc<OutputControl>) -> Result<Self> {
        let device_config = CpalDeviceConfig::new_dop(sample_rate, channels as u16)?;

        tracing::warn!(
            "DoP requires direct hardware access at {} Hz, ensure PipeWire/PulseAudio isn't resampling",
            sample_rate
        );

        Ok(Self {
            device: device_config.device,
            stream: None,
            sample_sender: None,
            pool: None,
            config: device_config.config,
            is_paused: false,
            control,
            stream_error: new_stream_error(),
            stop_flag: None,
        })
    }

    /// Wire the engine's stop flag. While it is set, [`Self::stop`] skips
    /// draining the buffered tail and gives up on the reset burst when the
    /// callback is not draining.
    pub fn set_stop_flag(&mut self, stop_flag: Arc<AtomicBool>) {
        self.stop_flag = Some(stop_flag);
    }

    pub fn start(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }

        let mut device_config = CpalDeviceConfig {
            device: self.device.clone(),
            config: self.config,
            sample_format: SampleFormat::I32,
        };
        let sample_format = device_config.find_dop_format()?;
        tracing::info!("requested sample rate: {:?} Hz", self.config.sample_rate);
        tracing::info!("requested channels: {}", self.config.channels);

        let (tx, rx) = sync_channel::<Chunk<i32>>(CHANNEL_DEPTH);
        let (recycle_tx, pool) = ChunkPool::new(CHANNEL_DEPTH + 2);
        let channels = self.config.channels as usize;
        let control = self.control.clone();
        *self.stream_error.lock() = None;

        let stream = match sample_format {
            SampleFormat::I32 | SampleFormat::I24 => {
                let mut buf = SampleBuffer::new(rx, control, channels).with_recycler(recycle_tx);
                self.device
                    .build_output_stream(
                        self.config,
                        move |data: &mut [i32], _: &cpal::CallbackInfo| {
                            for sample in data.iter_mut() {
                                *sample = buf.next_sample();
                            }
                        },
                        {
                            let stream_error = self.stream_error.clone();
                            move |err| {
                                tracing::error!("DoP output error: {}", err);
                                *stream_error.lock() = Some(err.to_string());
                            }
                        },
                        None,
                    )
                    .map_err(|e| RmpdError::Player(format!("Failed to build DoP stream: {e}")))?
            }
            _ => {
                tracing::warn!("no I32 format available, using fallback conversion");
                let mut buf = SampleBuffer::new(rx, control, channels).with_recycler(recycle_tx);
                self.device
                    .build_output_stream(
                        self.config,
                        move |data: &mut [f32], _: &cpal::CallbackInfo| {
                            for sample in data.iter_mut() {
                                let val = buf.next_sample();
                                *sample = (val as f32) / 2147483648.0;
                            }
                        },
                        {
                            let stream_error = self.stream_error.clone();
                            move |err| {
                                tracing::error!("DoP output error: {}", err);
                                *stream_error.lock() = Some(err.to_string());
                            }
                        },
                        None,
                    )
                    .map_err(|e| RmpdError::Player(format!("Failed to build DoP stream: {e}")))?
            }
        };

        stream
            .start()
            .map_err(|e| RmpdError::Player(format!("Failed to start DoP stream: {e}")))?;

        self.stream = Some(stream);
        self.sample_sender = Some(tx.clone());
        self.pool = Some(pool);
        self.is_paused = false;

        tracing::info!("DoP output started");

        std::thread::sleep(std::time::Duration::from_millis(50));

        tracing::info!("priming DAC with DoP-marked silence for format detection");

        let sample_rate_hz = self.config.sample_rate as usize;
        let primer_duration_ms = if sample_rate_hz <= 200000 {
            200
        } else if sample_rate_hz <= 400000 {
            100
        } else {
            50
        };
        let primer_frames = (sample_rate_hz * primer_duration_ms) / 1000;
        let mut primer_samples = Vec::with_capacity(primer_frames * self.config.channels as usize);

        for frame in 0..primer_frames {
            let marker = if frame % 2 == 0 { 0x05 } else { 0xFA };
            for _ in 0..self.config.channels {
                let dop_silence = marker << 24;
                primer_samples.push(dop_silence);
            }
        }

        let generation = self.control.generation();
        let chunk_size = self.config.sample_rate as usize / 50 * self.config.channels as usize;
        let channels = self.config.channels as usize;
        let mut primer_sent_frames: u64 = 0;
        for chunk in primer_samples.chunks(chunk_size) {
            // Bounded wait so a stalled callback can't hang priming forever.
            if !matches!(
                send_bounded(
                    &tx,
                    Chunk::new(generation, chunk.to_vec()),
                    Duration::from_millis(500),
                    None,
                ),
                SendOutcome::Sent
            ) {
                tracing::warn!("DoP primer send stalled; continuing");
                break;
            }
            primer_sent_frames += (chunk.len() / channels.max(1)) as u64;
        }

        // The callback counts the primer's silence as played audio; take it
        // back out so elapsed time and the end-of-song wait start at the song.
        if !settle_primer(
            &self.control,
            primer_sent_frames,
            Duration::from_millis(primer_duration_ms as u64 + 500),
        ) {
            tracing::warn!("DoP primer was not fully played; elapsed time may run ahead");
        }

        tracing::info!(
            "DoP primer sent ({} frames = {}ms)",
            primer_frames,
            (primer_frames * 1000) / self.config.sample_rate as usize
        );

        Ok(())
    }

    pub fn write(&mut self, samples: &[i32], generation: u64) -> Result<usize> {
        // Pause is handled entirely in the real-time callback (it holds
        // position and does not drain the channel); writes must keep
        // flowing so post-seek/pre-fill audio decoded while paused is ready
        // the instant playback resumes.
        let Some(sender) = &self.sample_sender else {
            return Err(RmpdError::Player("DoP output not started".to_owned()));
        };

        // Stop-aware send: normally returns quickly (backpressure paces the decoder to
        // playback rate). A flush drops the chunk; a callback that stays stalled (xrun,
        // unplugged DAC) or a stream error fails the write, so the playback loop reports the
        // dead output instead of playing on silently.
        let chunk = Chunk::new(
            generation,
            self.pool
                .as_ref()
                .map_or_else(|| samples.to_vec(), |p| p.filled(samples)),
        );
        send_chunk(
            sender,
            chunk,
            &self.control,
            Some(&self.stream_error),
            STALL_TIMEOUT,
            "DoP output",
        )
        .map(|()| samples.len())
        .map_err(|failure| failure.error)
    }

    pub fn pause(&mut self) -> Result<()> {
        // No hardware pause: the callback plays silence while
        // `control.paused` is set (see `CpalOutput::pause`, issue #52).
        self.is_paused = true;
        Ok(())
    }

    pub fn resume(&mut self) -> Result<()> {
        self.is_paused = false;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        // Let the device play out what is still buffered before the reset
        // burst and the stream drop discard it (the last ~370 ms of the
        // track otherwise). Skipped when the engine is stopping on purpose,
        // while paused (a paused stream never drains), and when the device
        // is gone (nothing will ever drain).
        let stop_requested = self
            .stop_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire));
        if let Some(sender) = &self.sample_sender
            && self.stream.is_some()
            && !self.is_paused
            && !stop_requested
            && self.stream_error.lock().is_none()
        {
            drain_channel(
                sender,
                None,
                CHANNEL_DEPTH,
                DRAIN_TIMEOUT,
                self.stop_flag.as_deref(),
            );
        }

        tracing::info!("sending PCM reset sequence to switch DAC back to PCM mode");

        if let Some(sender) = &self.sample_sender
            && self.stream_error.lock().is_none()
        {
            let reset_frames = self.config.sample_rate as usize / 10;
            let reset_samples = vec![0; reset_frames * self.config.channels as usize];

            // Best-effort: the drain above leaves up to `CHANNEL_DEPTH` empty
            // chunks queued (each consumed within one sample), so wait
            // briefly for room, but never block shutdown if the callback
            // isn't draining.
            let _ = send_bounded(
                sender,
                Chunk::new(self.control.generation(), reset_samples),
                Duration::from_millis(200),
                self.stop_flag.as_deref(),
            );

            std::thread::sleep(std::time::Duration::from_millis(150));

            tracing::info!("PCM reset sequence sent");
        }

        if let Some(stream) = self.stream.take() {
            drop(stream);
            // Let ALSA/USB fully release the exclusive device before any
            // subsequent open, avoiding spurious "busy" on rapid track switches.
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        self.sample_sender = None;
        self.pool = None;
        self.is_paused = false;
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.is_paused
    }
}

impl Drop for DopOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The primer's frames are consumed progressively by the callback; once
    /// they are, the counter starts from zero, and later song frames count.
    #[test]
    fn primer_frames_do_not_count_as_played() {
        let control = Arc::new(OutputControl::new());
        let callback = {
            let control = Arc::clone(&control);
            std::thread::spawn(move || {
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(5));
                    control.add_played_frames(control.generation(), 10);
                }
            })
        };
        assert!(settle_primer(&control, 100, Duration::from_secs(5)));
        callback.join().unwrap();
        assert_eq!(control.played_frames(), 0);
        control.add_played_frames(control.generation(), 48);
        assert_eq!(control.played_frames(), 48);
    }

    #[test]
    fn unplayed_primer_is_left_counted() {
        let control = OutputControl::new();
        control.add_played_frames(control.generation(), 30);
        assert!(!settle_primer(&control, 100, Duration::from_millis(30)));
        assert_eq!(control.played_frames(), 30);
    }
}
