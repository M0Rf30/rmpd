// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stop-aware send into a backend's bounded sample channel.
//!
//! A plain blocking `SyncSender::send` never returns when the device's
//! real-time callback stops draining the channel (unplugged USB DAC, sound
//! server restart): the output worker, and through it the decode thread and
//! `stop`/`play`, would hang forever. [`send_chunk`] instead waits for room in
//! short slices and gives up when the audio was flushed away, the stream
//! reported an error, or no slot freed up for [`STALL_TIMEOUT`] of unpaused
//! time. [`ReopenGuard`] lets a backend reopen such a stream once before it
//! reports the failure.

use parking_lot::Mutex;
use playcore::control::OutputControl;
use playcore::convert::Chunk;
use rmpd_core::error::RmpdError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

/// How long a send may wait for room, with the output running, before the
/// stream is considered dead.
pub(crate) const STALL_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const POLL: Duration = Duration::from_millis(2);

/// Latest error reported by a stream's error callback (`None` while healthy),
/// shared between the callback and the writing side.
pub(crate) type StreamError = Arc<Mutex<Option<String>>>;

#[must_use]
pub(crate) fn new_stream_error() -> StreamError {
    Arc::new(Mutex::new(None))
}

/// Chunk buffers handed back by the real-time callback.
///
/// The callback ([`playcore::convert::SampleBuffer::with_recycler`]) returns
/// every spent chunk `Vec` through a channel instead of freeing it on the
/// audio thread; the writing side takes them from here to build the next
/// chunk, so steady-state playback neither allocates on the producer nor frees
/// on the callback.
pub(crate) struct ChunkPool<T> {
    spent: Receiver<Vec<T>>,
}

impl<T: Copy> ChunkPool<T> {
    /// A pool for `in_flight` chunks (queue depth plus a couple, see
    /// `with_recycler`) and the sender to give the callback's `SampleBuffer`.
    pub(crate) fn new(in_flight: usize) -> (SyncSender<Vec<T>>, Self) {
        let (tx, spent) = sync_channel(in_flight.max(1));
        (tx, Self { spent })
    }

    /// An empty buffer, reusing a spent chunk's allocation when one is back.
    pub(crate) fn take(&self) -> Vec<T> {
        self.spent.try_recv().unwrap_or_default()
    }

    /// A buffer holding a copy of `samples`.
    pub(crate) fn filled(&self, samples: &[T]) -> Vec<T> {
        let mut buf = self.take();
        buf.extend_from_slice(samples);
        buf
    }
}

/// A [`send_chunk`] that gave up: why, and the chunk it could not queue, so
/// the caller can hand it to a reopened stream instead of losing it.
pub(crate) struct SendFailure<T> {
    pub(crate) error: RmpdError,
    pub(crate) chunk: Chunk<T>,
}

impl<T> std::fmt::Debug for SendFailure<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// Send `chunk`, waiting for room while the stream is alive.
///
/// * `Ok(())` — queued, or silently dropped because a flush made it stale.
/// * `Err` — the receiver is gone, the stream reported an error, or the
///   channel stayed full for `stall_timeout` of unpaused time.
///
/// Time spent paused is not counted: a paused callback intentionally stops
/// draining the channel.
pub(crate) fn send_chunk<T>(
    sender: &SyncSender<Chunk<T>>,
    mut chunk: Chunk<T>,
    control: &OutputControl,
    stream_error: Option<&StreamError>,
    stall_timeout: Duration,
    what: &str,
) -> Result<(), SendFailure<T>> {
    let mut stalled = Duration::ZERO;
    loop {
        if let Some(message) = stream_error.and_then(|e| e.lock().clone()) {
            return Err(SendFailure {
                error: RmpdError::Player(format!("{what} error: {message}")),
                chunk,
            });
        }
        if chunk.generation != control.generation() {
            return Ok(());
        }
        match sender.try_send(chunk) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(returned)) => {
                return Err(SendFailure {
                    error: RmpdError::Player(format!("{what} stream closed")),
                    chunk: returned,
                });
            }
            Err(TrySendError::Full(returned)) => {
                chunk = returned;
                if !control.is_paused() {
                    stalled += POLL;
                    if stalled >= stall_timeout {
                        return Err(SendFailure {
                            error: RmpdError::Player(format!(
                                "{what} stalled: the device stopped consuming audio"
                            )),
                            chunk,
                        });
                    }
                }
                std::thread::sleep(POLL);
            }
        }
    }
}

/// Wait until everything queued on `sender`'s channel has been taken by the
/// device callback, within `timeout`. Returns `true` when drained, `false`
/// on timeout, disconnect, when `stop` was raised, or when `stream_error`
/// reported a stream error.
///
/// The sender cannot observe the receiver's backlog, so this queues `tail`
/// (if any) and then `depth` empty chunks: the channel holds at most `depth`
/// chunks, so once the last empty one is accepted every chunk queued before
/// it has been consumed. Empty chunks carry no audio: `SampleBuffer` skips
/// them while refilling without advancing the output position, and falls
/// through to silence if the stream ends on one, which is harmless at a
/// stream end.
pub(crate) fn drain_channel<T>(
    sender: &SyncSender<Chunk<T>>,
    tail: Option<Chunk<T>>,
    depth: usize,
    timeout: Duration,
    stop: Option<&AtomicBool>,
    stream_error: Option<&StreamError>,
) -> bool {
    let deadline = Instant::now() + timeout;
    let chunks = tail
        .into_iter()
        .chain(std::iter::repeat_with(|| Chunk::new(0, Vec::new())).take(depth));
    for mut chunk in chunks {
        loop {
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire))
                || stream_error.is_some_and(|error| error.lock().is_some())
                || Instant::now() >= deadline
            {
                return false;
            }
            match sender.try_send(chunk) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    chunk = back;
                    std::thread::sleep(POLL);
                }
            }
        }
    }
    true
}

/// Queue geometry used to derive a teardown drain timeout and final-chunk wait.
pub(crate) struct DrainSpec {
    pub depth: usize,
    pub max_chunk_samples: usize,
    pub last_chunk_samples: usize,
    pub sample_rate: u32,
    pub channels: usize,
}

/// Why teardown may or may not wait for queued audio to play out.
pub(crate) struct DrainGuard<'a> {
    pub stream_open: bool,
    pub paused: bool,
    pub stop_requested: bool,
    pub stream_failed: bool,
    pub stale: bool,
    pub stop: Option<&'a AtomicBool>,
    pub stream_error: Option<&'a StreamError>,
}

/// Why teardown skipped waiting for queued audio to play out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    StreamClosed,
    Paused,
    StopRequested,
    StreamFailed,
    StaleGeneration,
}

impl DrainGuard<'_> {
    /// The first condition that forbids draining, if any. Deliberate stops,
    /// paused streams, failed streams and stale generations must not wait:
    /// nothing useful would play out.
    pub(crate) fn skip_reason(&self) -> Option<SkipReason> {
        if !self.stream_open {
            Some(SkipReason::StreamClosed)
        } else if self.paused {
            Some(SkipReason::Paused)
        } else if self.stop_requested {
            Some(SkipReason::StopRequested)
        } else if self.stream_failed {
            Some(SkipReason::StreamFailed)
        } else if self.stale {
            Some(SkipReason::StaleGeneration)
        } else {
            None
        }
    }

    pub(crate) fn should_drain(&self) -> bool {
        self.skip_reason().is_none()
    }
}

/// Bounded, abortable teardown drain shared by the PCM-style outputs.
///
/// Queues `tail` and the drain markers, waits up to a timeout derived from
/// [`DrainSpec`], then sleeps for the chunk the callback may still hold.
/// Returns `true` when the queue drained.
pub(crate) fn drain_before_close<T>(
    sender: &SyncSender<Chunk<T>>,
    tail: Option<Chunk<T>>,
    spec: &DrainSpec,
    guard: DrainGuard<'_>,
) -> bool {
    if let Some(reason) = guard.skip_reason() {
        tracing::debug!("teardown drain skipped: {reason:?}");
        return false;
    }
    let tail_len = tail.as_ref().map_or(0, |chunk| chunk.samples.len());
    let timeout = drain_timeout(
        spec.depth,
        spec.max_chunk_samples.max(tail_len),
        spec.sample_rate,
        spec.channels,
        Duration::from_millis(100),
    );
    if drain_channel(
        sender,
        tail,
        spec.depth,
        timeout,
        guard.stop,
        guard.stream_error,
    ) {
        // A fatal stream error that landed after the queue drained means the
        // chunk in the callback's hand was never heard: do not wait for it.
        if guard
            .stream_error
            .is_some_and(|error| error.lock().is_some())
        {
            return false;
        }
        let wait = final_chunk_wait(
            spec.last_chunk_samples.max(tail_len),
            spec.sample_rate,
            spec.channels,
        );
        sleep_unless_stopped(wait, guard.stop);
        true
    } else {
        false
    }
}

/// Lower bound for a derived teardown drain wait.
const MIN_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
/// Upper bound for a derived teardown drain wait: protects teardown from a
/// pathological chunk size while still covering multi-second low-rate chunks.
const MAX_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap on the extra wait for the chunk the callback had in hand at drain time.
pub(crate) const MAX_FINAL_CHUNK_WAIT: Duration = Duration::from_millis(250);

/// Time `chunks` chunks of up to `chunk_samples` interleaved samples need to
/// play at `sample_rate`/`channels`, plus `slack`, clamped to a sane range.
///
/// Derived from what the queue can actually hold (the post-resample chunk size
/// and the channel depth including its minimum) instead of the requested
/// buffer time, which understates small-buffer/low-rate queues.
pub(crate) fn drain_timeout(
    chunks: usize,
    chunk_samples: usize,
    sample_rate: u32,
    channels: usize,
    slack: Duration,
) -> Duration {
    let per_second = u128::from(sample_rate.max(1)) * channels.max(1) as u128;
    let nanos = (chunks as u128)
        .saturating_mul(chunk_samples as u128)
        .saturating_mul(1_000_000_000)
        / per_second.max(1);
    let duration =
        Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64).saturating_add(slack);
    duration.clamp(MIN_DRAIN_TIMEOUT, MAX_DRAIN_TIMEOUT)
}

/// How long the callback may still be playing a chunk of `samples` interleaved
/// samples after the channel reads empty, capped at [`MAX_FINAL_CHUNK_WAIT`].
pub(crate) fn final_chunk_wait(samples: usize, sample_rate: u32, channels: usize) -> Duration {
    let per_second = u64::from(sample_rate.max(1)) * (channels.max(1) as u64);
    let max_ms = MAX_FINAL_CHUNK_WAIT.as_millis();
    let ms = (samples as u128 * 1_000 / u128::from(per_second.max(1))).min(max_ms) as u64;
    Duration::from_millis(ms)
}

/// Whether a flush generation differs from the one an output last queued
/// audio under. When stale, queued audio and buffered resampler input belong
/// to a flushed stream: they must be dropped, not drained or re-stamped.
pub(crate) fn generation_is_stale(last_queued: Option<u64>, current: u64) -> bool {
    last_queued.is_some_and(|generation| generation != current)
}

/// Sleep for `duration` in short steps, returning early once `stop` is raised.
pub(crate) fn sleep_unless_stopped(duration: Duration, stop: Option<&AtomicBool>) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline && !stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        std::thread::sleep(POLL);
    }
}

/// Decides when a failed stream may be reopened.
///
/// A device can stop consuming audio and still work once reopened (a sound
/// server that does not restart a stream resumed after a long pause, a sink
/// that went away and came back): reopening is what playing another song
/// does. A device that is really gone fails again without playing anything,
/// so a reopen is allowed only when audio was played since the previous one;
/// the next failure is then reported instead of reopening forever.
#[derive(Debug, Default)]
pub(crate) struct ReopenGuard {
    /// `OutputControl::played_frames` at the last reopen.
    reopened_at: Option<u64>,
}

impl ReopenGuard {
    /// Whether to reopen now, given the current played-frames count; records
    /// the reopen when it is allowed.
    pub(crate) fn allow(&mut self, played_frames: u64) -> bool {
        if self.reopened_at == Some(played_frames) {
            return false;
        }
        self.reopened_at = Some(played_frames);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn spent_chunk_buffers_are_reused() {
        let (recycle, pool) = ChunkPool::<f32>::new(2);
        let first = pool.filled(&[1.0; 64]);
        let ptr = first.as_ptr();
        // The callback hands a spent chunk back cleared, capacity retained.
        let mut spent = first;
        spent.clear();
        recycle.try_send(spent).unwrap();
        let second = pool.filled(&[2.0; 32]);
        assert_eq!(second.as_ptr(), ptr, "allocation must be reused");
        assert_eq!(second, vec![2.0; 32]);
    }

    #[test]
    fn full_channel_with_a_dead_stream_fails_instead_of_blocking() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(1);
        let control = OutputControl::new();
        let error = new_stream_error();
        let chunk = |g| Chunk::new(g, vec![0.0f32; 4]);
        send_chunk(&tx, chunk(0), &control, Some(&error), STALL_TIMEOUT, "test").unwrap();
        // Channel now full and nothing drains it.
        let started = std::time::Instant::now();
        let err = send_chunk(
            &tx,
            chunk(0),
            &control,
            Some(&error),
            Duration::from_millis(50),
            "test",
        )
        .expect_err("a stalled stream must fail the send")
        .error;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(format!("{err}").contains("stalled"), "{err}");
    }

    #[test]
    fn reported_stream_error_aborts_a_blocked_send() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(1);
        let control = OutputControl::new();
        let error = new_stream_error();
        send_chunk(
            &tx,
            Chunk::new(0, vec![0.0f32]),
            &control,
            Some(&error),
            STALL_TIMEOUT,
            "test",
        )
        .unwrap();
        *error.lock() = Some("device lost".to_owned());
        let err = send_chunk(
            &tx,
            Chunk::new(0, vec![0.0f32]),
            &control,
            Some(&error),
            STALL_TIMEOUT,
            "test",
        )
        .expect_err("stream error")
        .error;
        assert!(format!("{err}").contains("device lost"), "{err}");
    }

    #[test]
    fn flushed_chunk_is_dropped_not_sent() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(1);
        let control = OutputControl::new();
        let error = new_stream_error();
        control.flush();
        send_chunk(
            &tx,
            Chunk::new(0, vec![0.0f32]),
            &control,
            Some(&error),
            STALL_TIMEOUT,
            "test",
        )
        .unwrap();
        assert!(rx.try_recv().is_err(), "stale chunk must not be queued");
    }

    #[test]
    fn paused_time_does_not_count_as_a_stall() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(1);
        let control = OutputControl::new();
        let error = new_stream_error();
        send_chunk(
            &tx,
            Chunk::new(0, vec![0.0f32]),
            &control,
            Some(&error),
            STALL_TIMEOUT,
            "test",
        )
        .unwrap();
        control.set_paused(true);
        // Blocked while paused: must still be waiting after well over the
        // stall timeout; unpausing makes it fail by stall.
        let control = Arc::new(control);
        let c2 = control.clone();
        let handle = std::thread::spawn(move || {
            let error = new_stream_error();
            send_chunk(
                &tx,
                Chunk::new(0, vec![0.0f32]),
                &c2,
                Some(&error),
                Duration::from_millis(40),
                "test",
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!handle.is_finished(), "paused wait must not time out");
        control.set_paused(false);
        assert!(handle.join().unwrap().is_err());
    }

    #[test]
    fn failed_send_hands_the_chunk_back() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(1);
        drop(rx);
        let control = OutputControl::new();
        let failure = send_chunk(
            &tx,
            Chunk::new(0, vec![1.0f32, 2.0]),
            &control,
            None,
            STALL_TIMEOUT,
            "test",
        )
        .expect_err("closed stream");
        assert_eq!(failure.chunk.samples, vec![1.0, 2.0]);
    }

    #[test]
    fn drain_channel_returns_once_consumer_took_everything() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(4);
        tx.send(Chunk::new(0, vec![1.0; 8])).unwrap();
        tx.send(Chunk::new(0, vec![2.0; 8])).unwrap();
        let consumer = std::thread::spawn(move || {
            let mut taken = 0;
            while let Ok(chunk) = rx.recv() {
                taken += chunk.samples.len();
                std::thread::sleep(Duration::from_millis(5));
            }
            taken
        });
        assert!(drain_channel(
            &tx,
            Some(Chunk::new(0, vec![3.0; 4])),
            4,
            Duration::from_secs(2),
            None,
            None
        ));
        drop(tx);
        assert_eq!(consumer.join().unwrap(), 20);
    }

    #[test]
    fn drain_channel_times_out_on_stalled_consumer() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(2);
        tx.send(Chunk::new(0, vec![0.0])).unwrap();
        tx.send(Chunk::new(0, vec![0.0])).unwrap();
        assert!(!drain_channel(
            &tx,
            None,
            2,
            Duration::from_millis(20),
            None,
            None
        ));
    }

    #[test]
    fn drain_channel_aborts_on_stop_flag() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(1);
        tx.send(Chunk::new(0, vec![0.0])).unwrap();
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        assert!(!drain_channel(
            &tx,
            None,
            1,
            Duration::from_secs(5),
            Some(&stop),
            None
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn drain_channel_report_true_stop_before_queuing_anything() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(4);
        let stop = AtomicBool::new(true);
        assert!(
            !drain_channel(&tx, None, 4, Duration::from_secs(5), Some(&stop), None),
            "a raised stop must abort even when the channel has room"
        );
        assert!(rx.try_recv().is_err(), "no drain markers may be queued");
    }

    #[test]
    fn drain_channel_aborts_on_stream_error() {
        let (tx, _rx) = sync_channel::<Chunk<f32>>(1);
        tx.send(Chunk::new(0, vec![0.0])).unwrap();
        let error = new_stream_error();
        *error.lock() = Some("device lost".to_owned());
        let started = Instant::now();
        assert!(!drain_channel(
            &tx,
            None,
            1,
            Duration::from_secs(5),
            None,
            Some(&error)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn drain_timeout_uses_queue_depth_not_requested_buffer_time() {
        // 4 chunks (the minimum depth) of 4096 samples at 8 kHz mono is 2.048 s:
        // a buffer_time-derived timeout of ~101 ms would have dropped the tail.
        let timeout = drain_timeout(4, 4096, 8_000, 1, Duration::from_millis(100));
        assert!(timeout >= Duration::from_secs(2), "{timeout:?}");
        assert!(timeout <= Duration::from_secs(3), "{timeout:?}");
    }

    #[test]
    fn drain_timeout_is_clamped_to_sane_bounds() {
        assert_eq!(
            drain_timeout(1, 1, 48_000, 2, Duration::ZERO),
            MIN_DRAIN_TIMEOUT
        );
        assert_eq!(
            drain_timeout(usize::MAX, usize::MAX, 1, 1, Duration::ZERO),
            MAX_DRAIN_TIMEOUT
        );
    }

    #[test]
    fn final_chunk_wait_is_capped() {
        // 4096 samples at 48 kHz stereo is ~42 ms.
        let wait = final_chunk_wait(4096, 48_000, 2);
        assert!(wait >= Duration::from_millis(40) && wait <= Duration::from_millis(45));
        assert_eq!(
            final_chunk_wait(10_000_000, 48_000, 2),
            MAX_FINAL_CHUNK_WAIT
        );
    }

    #[test]
    fn stale_generation_and_skip_reasons() {
        assert!(!generation_is_stale(Some(1), 1));
        assert!(generation_is_stale(Some(1), 2));
        assert!(!generation_is_stale(None, 2), "nothing queued yet");
        let guard = || DrainGuard {
            stream_open: true,
            paused: false,
            stop_requested: false,
            stream_failed: false,
            stale: false,
            stop: None,
            stream_error: None,
        };
        assert!(guard().should_drain());
        assert_eq!(guard().skip_reason(), None);
        assert_eq!(
            DrainGuard {
                stream_open: false,
                ..guard()
            }
            .skip_reason(),
            Some(SkipReason::StreamClosed)
        );
        assert_eq!(
            DrainGuard {
                paused: true,
                ..guard()
            }
            .skip_reason(),
            Some(SkipReason::Paused)
        );
        assert_eq!(
            DrainGuard {
                stop_requested: true,
                ..guard()
            }
            .skip_reason(),
            Some(SkipReason::StopRequested)
        );
        assert_eq!(
            DrainGuard {
                stream_failed: true,
                ..guard()
            }
            .skip_reason(),
            Some(SkipReason::StreamFailed)
        );
        assert_eq!(
            DrainGuard {
                stale: true,
                ..guard()
            }
            .skip_reason(),
            Some(SkipReason::StaleGeneration)
        );
    }

    #[test]
    fn drain_before_close_queues_tail_and_markers_then_sleeps_only_when_drained() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(2);
        let consumer = std::thread::spawn(move || {
            let mut tail_len = 0;
            let mut markers = 0;
            while let Ok(chunk) = rx.recv() {
                if chunk.samples.is_empty() {
                    markers += 1;
                } else {
                    tail_len += chunk.samples.len();
                }
            }
            (tail_len, markers)
        });
        let spec = DrainSpec {
            depth: 2,
            max_chunk_samples: 8,
            last_chunk_samples: 8,
            sample_rate: 48_000,
            channels: 2,
        };
        assert!(drain_before_close(
            &tx,
            Some(Chunk::new(1, vec![0.5; 4])),
            &spec,
            DrainGuard {
                stream_open: true,
                paused: false,
                stop_requested: false,
                stream_failed: false,
                stale: false,
                stop: None,
                stream_error: None,
            },
        ));
        drop(tx);
        assert_eq!(consumer.join().unwrap(), (4, 2));
    }

    #[test]
    fn drain_before_close_skips_on_guard_without_queuing() {
        let (tx, rx) = sync_channel::<Chunk<f32>>(2);
        let stop = AtomicBool::new(true);
        let error = new_stream_error();
        *error.lock() = Some("gone".to_owned());
        let spec = DrainSpec {
            depth: 2,
            max_chunk_samples: 8,
            last_chunk_samples: 8,
            sample_rate: 48_000,
            channels: 2,
        };
        let guard = |decide: &dyn Fn(&mut DrainGuard<'_>)| {
            let mut g = DrainGuard {
                stream_open: true,
                paused: false,
                stop_requested: false,
                stream_failed: false,
                stale: false,
                stop: Some(&stop),
                stream_error: Some(&error),
            };
            decide(&mut g);
            let started = Instant::now();
            assert!(!drain_before_close(&tx, None, &spec, g));
            assert!(started.elapsed() < Duration::from_millis(100));
        };
        guard(&|g| g.stop_requested = true);
        guard(&|g| g.paused = true);
        guard(&|g| g.stream_failed = true);
        guard(&|g| g.stale = true);
        guard(&|_| {});
        assert!(rx.try_recv().is_err(), "nothing may be queued when skipped");
    }

    #[test]
    fn drain_before_close_skips_the_final_wait_when_the_stream_fails_mid_drain() {
        // Depth 1 with the channel pre-filled: the drain's first marker send
        // blocks until the consumer takes the pre-filled chunk, which is when
        // the consumer reports the stream error. The drain must abort promptly
        // (never queue the marker) instead of proceeding to the final wait.
        let (tx, rx) = sync_channel::<Chunk<f32>>(1);
        tx.try_send(Chunk::new(1, vec![0.1; 4])).unwrap();
        let error = new_stream_error();
        let error_in_consumer = error.clone();
        let consumer = std::thread::spawn(move || {
            let first = rx.recv().unwrap();
            assert_eq!(first.samples.len(), 4);
            *error_in_consumer.lock() = Some("device lost".to_owned());
            // Nothing else must arrive after the error.
            while let Ok(chunk) = rx.recv() {
                assert!(chunk.samples.is_empty(), "no audio may follow the error");
            }
        });
        // Large last chunk: if the error check were missing the final wait
        // would sleep the full 250 ms cap.
        let spec = DrainSpec {
            depth: 1,
            max_chunk_samples: 1_000_000,
            last_chunk_samples: 1_000_000,
            sample_rate: 48_000,
            channels: 2,
        };
        let started = Instant::now();
        assert!(!drain_before_close(
            &tx,
            None,
            &spec,
            DrainGuard {
                stream_open: true,
                paused: false,
                stop_requested: false,
                stream_failed: false,
                stale: false,
                stop: None,
                stream_error: Some(&error),
            },
        ));
        assert!(started.elapsed() < Duration::from_millis(100));
        drop(tx);
        consumer.join().unwrap();
    }

    #[test]
    fn reopen_needs_playback_since_the_previous_one() {
        let mut guard = ReopenGuard::default();
        assert!(guard.allow(1000), "first failure reopens");
        assert!(
            !guard.allow(1000),
            "nothing played since: report the failure"
        );
        assert!(guard.allow(5000), "played again: a new failure reopens");
        assert!(!guard.allow(5000));
    }
}
