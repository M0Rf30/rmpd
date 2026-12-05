// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Non-blocking fan-out to N simultaneous audio outputs.
//!
//! `MultiOutput` owns one worker thread per backend.  The PRIMARY output
//! (index 0) drives back-pressure: `write` blocks until it accepts a chunk,
//! preserving the real-time clock.  Every secondary output receives chunks
//! via `try_send`; if its channel is full the chunk is dropped so a stalled
//! secondary can never block the primary.
//!
//! Chunks are shared as `Arc<[f32]>` — a single ref-count bump per secondary,
//! no deep copies. Each chunk carries the [`OutputControl`] flush generation
//! it was produced under.
//!
//! ## Pause / flush responsiveness
//!
//! Every output constructed for this `MultiOutput` shares the SAME
//! `Arc<OutputControl>` as the engine, so `pause()`/`seek()`/`stop()` are
//! visible here (and in every backend's own real-time callback) the instant
//! the engine sets them — no round trip through the decode thread required.
//!
//! A backend that reports [`AudioOutput::self_managed`] owns a real-time
//! callback (cpal, PipeWire) that itself holds position on pause and drops
//! stale-generation audio (including a partially-consumed chunk); its
//! worker here just forwards every chunk unconditionally (subject to normal
//! backpressure/drop-on-full for secondaries). A backend WITHOUT its own
//! real-time callback (null/fifo/pipe/recorder/httpd) has pause-hold and
//! flush-drop applied right here: the worker skips (does not call
//! `AudioOutput::write`) a dequeued chunk while `control.is_paused()` or
//! once its generation is stale — draining the backlog in one recv-loop
//! pass rather than in real time, and still gets the legacy write-time
//! [`VolumeFilter`].

use crate::audio_output::AudioOutput;
use playcore::control::OutputControl;
use playcore::filter::{AudioFilter, FilterChain, VolumeFilter};
use rmpd_core::error::{Result, RmpdError};
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

enum OutputMsg {
    /// `(flush_generation, samples)`.
    Samples(u64, Arc<[f32]>),
    Pause,
    Resume,
    Stop,
}

struct Worker {
    tx: SyncSender<OutputMsg>,
    handle: Option<JoinHandle<()>>,
    primary: bool,
}

pub struct MultiOutput {
    workers: Vec<Worker>,
    /// Rate of the frames counted into `played_frames` when it is not the
    /// decoded rate (see [`AudioOutput::played_frame_rate`]).
    played_frame_rate: Option<u32>,
    /// Shared with the engine and every backend's own callback. `write()`
    /// tags outgoing chunks with the live generation.
    control: Arc<OutputControl>,
}

impl MultiOutput {
    /// Spawn one worker thread per output.
    ///
    /// `outputs[0]` is the primary (clock-bearing).  `depth` is the bounded
    /// channel capacity for each worker; `channels` is the decoded stream's
    /// channel count (used to count played frames).  Workers call `start()` on
    /// their own thread; if the primary fails to start, `spawn` returns that
    /// error.  A secondary that fails to start is logged and dropped.
    pub fn spawn(
        outputs: Vec<Box<dyn AudioOutput>>,
        depth: usize,
        volume: Arc<AtomicU8>,
        channels: u8,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        let outputs = outputs
            .into_iter()
            .map(|out| (out, volume.clone()))
            .collect();
        Self::spawn_per_output(outputs, depth, channels, control)
    }

    /// Like [`Self::spawn`], but every output carries its own write-time
    /// volume atomic (used by non-self-managed backends). Software-mixer
    /// outputs share the engine's software volume; hardware / `none` ones get
    /// a private atomic fixed at 100 so they are never attenuated digitally.
    pub fn spawn_per_output(
        outputs: Vec<(Box<dyn AudioOutput>, Arc<AtomicU8>)>,
        depth: usize,
        channels: u8,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        Self::spawn_with_filters(outputs, Vec::new(), depth, channels, control)
    }

    /// Like [`Self::spawn_per_output`], plus one DSP [`FilterChain`] per
    /// output (same order; a missing entry means no filtering). The chain runs
    /// in the output's worker thread on every chunk, before the write-time
    /// volume and for self-managed backends as well.
    pub fn spawn_with_filters(
        outputs: Vec<(Box<dyn AudioOutput>, Arc<AtomicU8>)>,
        chains: Vec<FilterChain>,
        depth: usize,
        channels: u8,
        control: Arc<OutputControl>,
    ) -> Result<Self> {
        let channels = usize::from(channels).max(1);
        // Nothing with a real-time callback to advance `played_frames`: the
        // primary's worker does it itself after each completed write, so the
        // audible position (and the end-of-song drain) still works with only
        // null/httpd/fifo/pipe/recorder outputs.
        let worker_counts_played = !outputs.iter().any(|(out, _)| out.self_managed());
        // The first output with a real-time callback is the one whose
        // callback advances `played_frames`.
        let played_frame_rate = outputs
            .iter()
            .find(|(out, _)| out.self_managed())
            .and_then(|(out, _)| out.played_frame_rate());
        let mut chains = chains.into_iter();
        let mut workers = Vec::with_capacity(outputs.len());

        for (idx, (mut out, vol_arc)) in outputs.into_iter().enumerate() {
            let primary = idx == 0;
            let (tx, rx) = sync_channel::<OutputMsg>(depth);
            let worker_control = control.clone();
            let mut chain = chains.next().unwrap_or_default();
            let counts_played = primary && worker_counts_played;
            let (start_tx, start_rx) = std::sync::mpsc::channel::<Result<()>>();

            let handle = thread::Builder::new()
                .name(if primary {
                    "rmpd-primary-out".to_owned()
                } else {
                    format!("rmpd-secondary-out-{idx}")
                })
                .spawn(move || {
                    if let Err(e) = out.start() {
                        warn!(
                            "{} output worker failed to start: {}",
                            if primary { "primary" } else { "secondary" },
                            e
                        );
                        // The primary's caller is waiting for the verdict.
                        if primary {
                            let _ = start_tx.send(Err(e));
                        }
                        return;
                    }
                    if primary {
                        let _ = start_tx.send(Ok(()));
                    }
                    debug!(
                        "{} output worker started",
                        if primary { "primary" } else { "secondary" }
                    );
                    let self_managed = out.self_managed();
                    let mut vol = VolumeFilter::new(vol_arc);
                    loop {
                        match rx.recv() {
                            Ok(OutputMsg::Samples(generation, arc)) => {
                                // Stale (pre-flush) audio must never reach
                                // ANY backend, self-managed or not — a
                                // self-managed backend's own write() re-tags
                                // outgoing chunks with WHATEVER generation is
                                // current AT WRITE TIME (it has no way to
                                // know this chunk's original one), which
                                // would otherwise "revive" a stale chunk
                                // sitting in this worker's queue as if it
                                // were fresh once forwarded after a flush —
                                // silently leaking up to `depth` chunks of
                                // pre-flush audio back in (this was
                                // measurable as ~680ms of the seek latency:
                                // exactly this channel's depth-16 backlog).
                                if generation != worker_control.generation() {
                                    continue;
                                }
                                // Pause-hold: only a non-self-managed
                                // backend (no real-time callback of its own)
                                // needs the worker to skip here. A
                                // self-managed backend must keep receiving
                                // current-generation audio while paused so
                                // it is queued and ready the instant its own
                                // callback resumes draining it.
                                if !self_managed && worker_control.is_paused() {
                                    // Paused: discard rather than play out a
                                    // chunk queued before the transition —
                                    // see module docs. Keeps the backlog
                                    // drain instantaneous instead of
                                    // real-time-paced.
                                    continue;
                                }
                                let mut buf = arc.to_vec();
                                if !chain.is_empty() {
                                    chain.apply(&mut buf);
                                }
                                if !self_managed {
                                    vol.apply(&mut buf);
                                }
                                if let Err(e) = out.write(&buf) {
                                    // A persistent write failure (device
                                    // disconnected) must stop the worker so
                                    // the channel disconnects and `write`
                                    // starts returning `Err` — otherwise the
                                    // decode thread races through the rest
                                    // of the queue at full CPU speed instead
                                    // of real-time pace (PLAY-03).
                                    warn!(
                                        "{} output write failed, stopping worker: {}",
                                        if primary { "primary" } else { "secondary" },
                                        e
                                    );
                                    let _ = out.stop();
                                    break;
                                }
                                if counts_played {
                                    worker_control.add_played_frames(
                                        generation,
                                        (buf.len() / channels) as u64,
                                    );
                                }
                            }
                            Ok(OutputMsg::Pause) => {
                                let _ = out.pause();
                            }
                            Ok(OutputMsg::Resume) => {
                                let _ = out.resume();
                            }
                            Ok(OutputMsg::Stop) => {
                                let _ = out.stop();
                                break;
                            }
                            Err(_) => {
                                // Sender side dropped — clean up and exit.
                                let _ = out.stop();
                                break;
                            }
                        }
                    }
                    debug!(
                        "{} output worker stopped",
                        if primary { "primary" } else { "secondary" }
                    );
                })
                .map_err(|e| RmpdError::Player(format!("failed to spawn output thread: {e}")))?;

            if primary {
                // Report the real start error ("cannot open …", "bind failed")
                // instead of letting the first write fail with a generic
                // "output disconnected".
                match start_rx.recv() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = handle.join();
                        return Err(e);
                    }
                    Err(_) => {
                        let _ = handle.join();
                        return Err(RmpdError::Player(
                            "output worker exited before it started".to_owned(),
                        ));
                    }
                }
            }

            workers.push(Worker {
                tx,
                handle: Some(handle),
                primary,
            });
        }

        Ok(MultiOutput {
            workers,
            played_frame_rate,
            control,
        })
    }

    /// Fan one chunk to all outputs, tagged with the live flush generation.
    ///
    /// Waits on the primary for back-pressure; uses `try_send` (drop-on-full)
    /// for every secondary.  The wait gives up (dropping the chunk) once a
    /// flush makes it stale, so `stop`/`play`/seek never hang behind a stalled
    /// device.  Returns `Err` only if the primary worker is gone.
    pub fn write(&self, chunk: Arc<[f32]>) -> Result<()> {
        let generation = self.control.generation();
        for w in &self.workers {
            if w.primary {
                self.send_primary(w, OutputMsg::Samples(generation, chunk.clone()), generation)?;
            } else {
                // Best-effort: silently drop on Full or Disconnected.
                let _ = w.tx.try_send(OutputMsg::Samples(generation, chunk.clone()));
            }
        }
        Ok(())
    }

    fn send_primary(&self, w: &Worker, mut msg: OutputMsg, generation: u64) -> Result<()> {
        loop {
            match w.tx.try_send(msg) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err(RmpdError::Player("primary output stopped".into()));
                }
                Err(TrySendError::Full(returned)) => {
                    if self.control.generation() != generation {
                        return Ok(());
                    }
                    msg = returned;
                    thread::sleep(SEND_POLL);
                }
            }
        }
    }

    /// Rate (Hz) of the frames in `control().played_frames()` when it differs
    /// from the decoded stream's rate (an output resampling to its device).
    pub fn played_frame_rate(&self) -> Option<u32> {
        self.played_frame_rate
    }

    /// Whether the primary worker is still running (it exits on a write
    /// failure or `Stop`). A dead `MultiOutput` must not be reused.
    pub fn is_alive(&self) -> bool {
        self.workers
            .iter()
            .find(|w| w.primary)
            .and_then(|w| w.handle.as_ref())
            .is_some_and(|h| !h.is_finished())
    }

    /// The shared control block (pause / flush-generation / gain / played-frames).
    pub fn control(&self) -> &Arc<OutputControl> {
        &self.control
    }

    /// Pause all outputs: sets the shared control flag (instant, read
    /// directly by every self-managed backend's real-time callback and by
    /// non-self-managed workers above) and best-effort notifies the
    /// hardware layer (e.g. `cpal::Stream::pause`).
    pub fn pause(&self) {
        self.control.set_paused(true);
        for w in &self.workers {
            let _ = w.tx.try_send(OutputMsg::Pause);
        }
    }

    /// Resume all outputs (instant control flag + best-effort hardware call).
    pub fn resume(&self) {
        self.control.set_paused(false);
        for w in &self.workers {
            let _ = w.tx.try_send(OutputMsg::Resume);
        }
    }

    /// Stop all workers: sends `Stop` and joins the primary (bounded).
    ///
    /// The primary is joined so the caller knows it has fully drained.
    /// Secondaries are sent `Stop` on a best-effort basis (the channel may be
    /// full if the secondary is stalled) and their threads are detached — they
    /// will exit on their own once any blocking write returns.
    pub fn stop(self) {
        drop(self);
    }
}

/// Poll interval while waiting for room in the primary's queue.
const SEND_POLL: Duration = Duration::from_millis(2);
/// How long `Drop` waits to queue `Stop` on a full primary queue.
const STOP_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// How long `Drop` waits for the primary worker to exit before detaching it.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

impl Drop for MultiOutput {
    fn drop(&mut self) {
        // A flush just before this (engine-side, on seek/stop/song-change)
        // already makes self-managed callbacks silence almost instantly; this
        // still sends Stop so workers exit promptly. Nothing here may block
        // forever on a stalled device: a worker stuck inside a write is
        // abandoned after the timeouts (dropping the sender also makes it
        // exit once the write returns).
        for w in &self.workers {
            if w.primary {
                let deadline = Instant::now() + STOP_SEND_TIMEOUT;
                let mut msg = OutputMsg::Stop;
                loop {
                    match w.tx.try_send(msg) {
                        Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                        Err(TrySendError::Full(returned)) => {
                            if Instant::now() >= deadline {
                                break;
                            }
                            msg = returned;
                            thread::sleep(SEND_POLL);
                        }
                    }
                }
            } else {
                let _ = w.tx.try_send(OutputMsg::Stop);
            }
        }
        for w in &mut self.workers {
            let Some(handle) = w.handle.take() else {
                continue;
            };
            if !w.primary {
                continue; // detach
            }
            let deadline = Instant::now() + JOIN_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(SEND_POLL);
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                warn!("primary output worker did not stop in time; detaching it");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_output::PauseState;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn control() -> Arc<OutputControl> {
        Arc::new(OutputControl::new())
    }

    // ── Test outputs ──────────────────────────────────────────────────────────

    struct CountingOutput {
        count: Arc<AtomicUsize>,
        state: PauseState,
    }

    impl AudioOutput for CountingOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32]) -> rmpd_core::error::Result<()> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// Records the first sample of every buffer it's asked to write, so a
    /// test can distinguish "old" from "new" generation audio by content.
    /// The first `write()` blocks until `gate` fires, which holds the worker
    /// off the queue until the test has set up the scenario it wants to
    /// observe.
    struct RecordingOutput {
        log: Arc<Mutex<Vec<f32>>>,
        state: PauseState,
        gate: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl AudioOutput for RecordingOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, samples: &[f32]) -> rmpd_core::error::Result<()> {
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            if let Some(&first) = samples.first() {
                self.log.lock().push(first);
            }
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// An output whose `write` blocks for ~1 hour, simulating a stalled sink.
    struct BlockingOutput {
        state: PauseState,
    }

    impl AudioOutput for BlockingOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32]) -> rmpd_core::error::Result<()> {
            std::thread::sleep(Duration::from_secs(3600));
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// An output whose `write` takes a fixed, non-trivial time — simulates
    /// real-time playback pacing so a test can tell "played out" apart from
    /// "discarded".
    struct SlowOutput {
        count: Arc<AtomicUsize>,
        delay: Duration,
        state: PauseState,
    }

    impl AudioOutput for SlowOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32]) -> rmpd_core::error::Result<()> {
            std::thread::sleep(self.delay);
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// An output whose `write` always fails, simulating a disconnected
    /// device.
    struct FailingOutput {
        state: PauseState,
    }

    impl AudioOutput for FailingOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32]) -> rmpd_core::error::Result<()> {
            Err(RmpdError::Player("device disconnected".into()))
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    /// The primary output must receive every chunk even when the secondary is
    /// completely stalled.  `write` must never block on the secondary.
    #[test]
    fn fan_out_does_not_block_on_stalled_secondary() {
        let count = Arc::new(AtomicUsize::new(0));

        let primary = CountingOutput {
            count: Arc::clone(&count),
            state: PauseState::new(),
        };
        let secondary = BlockingOutput {
            state: PauseState::new(),
        };

        // depth=4: secondary's channel fills after 4 chunks; try_send drops the rest.
        let multi = MultiOutput::spawn(
            vec![Box::new(primary), Box::new(secondary)],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        )
        .expect("spawn failed");

        // 100 writes should all succeed and complete quickly regardless of the
        // stalled secondary.
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..100 {
            assert!(
                multi.write(Arc::clone(&chunk)).is_ok(),
                "write must not fail"
            );
        }

        // Let the primary worker drain its channel before we join it via stop().
        std::thread::sleep(Duration::from_millis(100));

        // stop() joins the primary (not the stalled secondary) so it returns fast.
        multi.stop();

        // Primary processed exactly 100 chunks.
        assert_eq!(
            count.load(Ordering::SeqCst),
            100,
            "primary must have received all 100 chunks"
        );
    }

    /// Pausing must not wait for already-queued chunks to be *played*: it
    /// should discard them so the audible effect is near-instant instead of
    /// paced out over `depth` chunks worth of real time.
    #[test]
    fn pause_discards_queued_backlog_instead_of_playing_it_out() {
        let count = Arc::new(AtomicUsize::new(0));
        let depth = 16;

        let primary = SlowOutput {
            count: Arc::clone(&count),
            delay: Duration::from_millis(50),
            state: PauseState::new(),
        };

        let multi = MultiOutput::spawn(
            vec![Box::new(primary)],
            depth,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        )
        .expect("spawn failed");

        // Fill the channel to capacity, then pause immediately. If pause
        // waited for the backlog to be *played*, draining `depth` chunks at
        // 50ms each would take ~800ms.
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..depth {
            multi
                .write(Arc::clone(&chunk))
                .expect("write must not fail");
        }
        multi.pause();

        // Give the worker enough time to drain the backlog if it's discarding
        // (near-instant) but nowhere near enough to have played it all out
        // for real (~800ms).
        std::thread::sleep(Duration::from_millis(150));

        let played = count.load(Ordering::SeqCst);
        assert!(
            played < depth,
            "pause should have discarded most of the backlog instead of playing it \
             out (played {played} of {depth} queued chunks within 150ms at 50ms/chunk)"
        );

        multi.stop();
    }

    /// A flush (generation bump) must drop chunks tagged with the OLD
    /// generation still sitting in a non-self-managed output's queue, even
    /// though it isn't paused — the same mechanism seek/stop/song-change
    /// relies on for backends with no real-time callback of their own.
    #[test]
    fn flush_drops_stale_generation_chunks_for_non_self_managed_outputs() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let ctl = control();

        // Hold the worker off the queue until the flush has happened: without
        // this it may legitimately play some stale chunks *before* the flush
        // (they were current when played), which made the test racy on fast
        // runners.
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let primary = RecordingOutput {
            log: Arc::clone(&log),
            state: PauseState::new(),
            gate: Some(gate_rx),
        };

        let multi = MultiOutput::spawn(
            vec![Box::new(primary)],
            16,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");

        // A first chunk parks the worker inside `write` until the gate opens
        // (FIFO order: it is always the first one the worker takes).
        multi
            .write(Arc::from(vec![0.0f32; 64].as_slice()))
            .expect("write must not fail");

        // Queue a batch of old-generation ("stale") chunks, each starting
        // with a distinctive 1.0 sample.
        for _ in 0..8 {
            let chunk: Arc<[f32]> = Arc::from(vec![1.0f32; 64].as_slice());
            multi.write(chunk).expect("write must not fail");
        }

        // Flush: bump the generation as the engine does before a
        // seek/stop/song-change, THEN queue fresh audio (2.0-tagged).
        ctl.flush();
        for _ in 0..2 {
            let chunk: Arc<[f32]> = Arc::from(vec![2.0f32; 64].as_slice());
            multi.write(chunk).expect("write must not fail");
        }

        // Let the worker run: everything queued is now either stale (must be
        // dropped) or fresh (must be played).
        gate_tx.send(()).expect("worker gone");
        multi.stop();

        let seen = log.lock();
        assert!(
            !seen.contains(&1.0),
            "stale (pre-flush) chunks must never reach the backend, saw: {seen:?}"
        );
        assert_eq!(
            seen.iter().filter(|&&s| s == 2.0).count(),
            2,
            "the fresh post-flush chunks must all reach the backend, saw: {seen:?}"
        );
    }

    /// A persistent `write()` failure (disconnected device) must stop the
    /// worker rather than loop forever discarding chunks — otherwise the
    /// decode thread races through the queue at full CPU speed instead of
    /// real-time pace (PLAY-03), with nothing pinning the contract (PLAY-11).
    #[test]
    fn persistent_write_failure_stops_the_worker() {
        let primary = FailingOutput {
            state: PauseState::new(),
        };

        let multi = MultiOutput::spawn(
            vec![Box::new(primary)],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        )
        .expect("spawn failed");

        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        // First write may or may not observe the worker exit yet (channel
        // send can succeed before the worker processes it); keep writing
        // until the primary channel disconnects.
        let mut saw_err = false;
        for _ in 0..depth_iters() {
            if multi.write(Arc::clone(&chunk)).is_err() {
                saw_err = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            saw_err,
            "MultiOutput::write must start returning Err once the worker exits \
             after a persistent write failure"
        );
    }

    fn depth_iters() -> usize {
        50
    }

    struct FailingStartOutput {
        state: PauseState,
    }

    impl AudioOutput for FailingStartOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Err(RmpdError::Player("cannot open the device".into()))
        }
        fn write(&mut self, _samples: &[f32]) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// The primary's real start error reaches the caller of `spawn`, not a
    /// generic "output disconnected" from the first write.
    #[test]
    fn primary_start_failure_is_returned_by_spawn() {
        let result = MultiOutput::spawn(
            vec![Box::new(FailingStartOutput {
                state: PauseState::new(),
            })],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        );
        let err = result.err().expect("start failure must fail spawn");
        assert_eq!(err.player_message(), Some("cannot open the device"));
    }

    /// A primary stuck inside `write` must not wedge the decode thread or the
    /// teardown: a flush releases the blocked `write`, and dropping gives up on
    /// the stuck worker after a bounded wait.
    #[test]
    fn stalled_primary_never_hangs_write_or_drop() {
        let ctl = control();
        let multi = MultiOutput::spawn(
            vec![Box::new(BlockingOutput {
                state: PauseState::new(),
            })],
            2,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        // One chunk in the stuck worker's hands plus two queued fills it up.
        for _ in 0..3 {
            multi.write(Arc::clone(&chunk)).unwrap();
        }
        let flusher = {
            let ctl = Arc::clone(&ctl);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                ctl.flush();
            })
        };
        let started = std::time::Instant::now();
        multi
            .write(Arc::clone(&chunk))
            .expect("a flush must release a blocked write");
        assert!(started.elapsed() < Duration::from_secs(2));
        flusher.join().unwrap();

        let started = std::time::Instant::now();
        drop(multi);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "drop must not wait for a stuck worker forever"
        );
    }

    /// With only non-callback outputs the worker itself advances the played
    /// frame counter, so elapsed time and the end-of-song drain still work.
    #[test]
    fn non_self_managed_primary_advances_played_frames() {
        let ctl = control();
        let multi = MultiOutput::spawn(
            vec![Box::new(CountingOutput {
                count: Arc::new(AtomicUsize::new(0)),
                state: PauseState::new(),
            })],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..3 {
            multi.write(Arc::clone(&chunk)).unwrap();
        }
        multi.stop(); // drains the queue before the worker exits
        assert_eq!(ctl.played_frames(), 96);
    }
}
