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

const POLL: Duration = Duration::from_millis(2);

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
/// on timeout, disconnect or when `stop` was raised.
///
/// The sender cannot observe the receiver's backlog, so this queues `tail`
/// (if any) and then `depth` empty chunks: the channel holds at most `depth`
/// chunks, so once the last empty one is accepted every chunk queued before
/// it has been consumed. An empty chunk plays back as a single silent
/// sample, which is harmless at a stream end.
pub(crate) fn drain_channel<T>(
    sender: &SyncSender<Chunk<T>>,
    tail: Option<Chunk<T>>,
    depth: usize,
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> bool {
    let deadline = Instant::now() + timeout;
    let chunks = tail
        .into_iter()
        .chain(std::iter::repeat_with(|| Chunk::new(0, Vec::new())).take(depth));
    for mut chunk in chunks {
        loop {
            match sender.try_send(chunk) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    if stop.is_some_and(|flag| flag.load(Ordering::Acquire))
                        || Instant::now() >= deadline
                    {
                        return false;
                    }
                    chunk = back;
                    std::thread::sleep(POLL);
                }
            }
        }
    }
    true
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
            Some(&stop)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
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
