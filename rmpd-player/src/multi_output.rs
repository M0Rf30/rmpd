// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Non-blocking fan-out to N simultaneous audio outputs.
//!
//! `MultiOutput` owns one worker thread per backend.  The PRIMARY output
//! (index 0) drives back-pressure: `write` blocks until it accepts a chunk,
//! preserving the real-time clock.  Every secondary output receives chunks
//! via `try_send`; if its channel is full the chunk is dropped so a stalled
//! secondary can never block the primary. Secondary queues are sized to hold
//! the primary's whole lead (see `secondary_depth`), so the burst a decoder
//! makes after a start or a seek is absorbed instead of dropped.
//!
//! Chunks are shared as `Arc<[f32]>` — a single ref-count bump per secondary,
//! no deep copies. Each chunk carries the [`OutputControl`] flush generation
//! it was produced under (sampled by the caller BEFORE decoding it, so a
//! flush that lands while the chunk is in flight makes it stale on arrival).
//!
//! ## Pause / flush responsiveness
//!
//! Every output constructed for this `MultiOutput` shares the SAME
//! `Arc<OutputControl>` as the engine, so `pause()`/`seek()`/`stop()` are
//! visible here (and in every backend's own real-time callback) the instant
//! the engine sets them — no round trip through the decode thread required.
//!
//! Each worker derives the backend's own pause state ([`AudioOutput::pause`] /
//! [`AudioOutput::resume`]) from `control.is_paused()` whenever it wakes
//! (a chunk, or the best-effort wake-up message sent by `pause`/`resume`),
//! so a lost wake-up on a full queue is harmless and a reused output whose
//! backend was left paused by the previous song is resumed by its first chunk.
//!
//! A backend that reports [`AudioOutput::self_managed`] owns a real-time
//! callback (cpal, PipeWire) that itself holds position on pause and drops
//! stale-generation audio (including a partially-consumed chunk); its
//! worker here just forwards every chunk unconditionally (subject to normal
//! backpressure/drop-on-full for secondaries). A backend WITHOUT its own
//! real-time callback (null/fifo/pipe/recorder/httpd) has pause-hold and
//! flush-drop applied right here: while `control.is_paused()` the worker
//! HOLDS the dequeued chunk (and with it the queued backlog, so nothing is
//! lost and the played-frame counters stay exact) until playback resumes, or
//! drops it once its generation is stale; it still gets the legacy
//! write-time [`VolumeFilter`].

use crate::audio_output::AudioOutput;
use playcore::control::OutputControl;
use playcore::filter::{AudioFilter, FilterChain, VolumeFilter};
use rmpd_core::error::{Result, RmpdError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

enum OutputMsg {
    /// `(flush_generation, samples)`.
    Samples(u64, Arc<[f32]>),
    /// Nudge an idle worker to re-read `control.is_paused()` (sent by
    /// `pause`/`resume`). Losing it on a full queue is harmless: a busy worker
    /// syncs before its next chunk anyway.
    Wake,
    /// The stream of this flush generation ended (see [`AudioOutput::finish`]).
    Finish(u64),
    /// Finish everything queued before this, then exit.
    Stop,
}

struct Worker {
    tx: SyncSender<OutputMsg>,
    handle: Option<JoinHandle<()>>,
    primary: bool,
    /// Abort now: the worker exits at its next chance without playing the
    /// rest of its queue (set by `Drop` when a graceful `Stop` is not enough).
    abort: Arc<AtomicBool>,
}

/// Poll interval while a non-self-managed worker holds a chunk during pause.
const HOLD_POLL: Duration = Duration::from_millis(5);
/// How many times a secondary retries a failed `start()` (the previous
/// `MultiOutput` may still be releasing the same port or file).
const SECONDARY_START_ATTEMPTS: u32 = 10;
/// Pause between secondary `start()` attempts.
const SECONDARY_START_RETRY: Duration = Duration::from_millis(200);

/// Bring the backend's own pause state in line with `control`.
fn sync_pause(out: &mut dyn AudioOutput, control: &OutputControl, backend_paused: &mut bool) {
    let want = control.is_paused();
    if want == *backend_paused {
        return;
    }
    let _ = if want { out.pause() } else { out.resume() };
    *backend_paused = want;
}

/// Non-self-managed pause-hold: block (holding the chunk, so the queued
/// backlog stays intact) until playback resumes. Returns `false` when the
/// chunk must be skipped instead: the worker is being aborted or a flush made
/// the chunk stale.
fn hold_while_paused(
    out: &mut dyn AudioOutput,
    control: &OutputControl,
    backend_paused: &mut bool,
    abort: &AtomicBool,
    generation: u64,
) -> bool {
    loop {
        sync_pause(out, control, backend_paused);
        if !control.is_paused() {
            return true;
        }
        if abort.load(Ordering::Acquire) || control.generation() != generation {
            return false;
        }
        thread::sleep(HOLD_POLL);
    }
}

/// Start a secondary output, retrying while a previous owner releases its
/// resource. `false` if it never started or the worker was told to abort.
fn start_secondary(out: &mut dyn AudioOutput, abort: &AtomicBool) -> bool {
    for attempt in 1..=SECONDARY_START_ATTEMPTS {
        match out.start() {
            Ok(()) => return true,
            Err(e) => {
                warn!(
                    "secondary output failed to start (attempt {attempt}/{SECONDARY_START_ATTEMPTS}): {e}"
                );
                if attempt == SECONDARY_START_ATTEMPTS {
                    break;
                }
                let deadline = Instant::now() + SECONDARY_START_RETRY;
                while Instant::now() < deadline {
                    if abort.load(Ordering::Acquire) {
                        return false;
                    }
                    thread::sleep(SEND_POLL);
                }
            }
        }
    }
    false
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
        Self::spawn_with_filters(outputs, Vec::new(), depth, depth, channels, control)
    }

    /// Like [`Self::spawn_per_output`], plus one DSP [`FilterChain`] per
    /// output (same order; a missing entry means no filtering). The chain runs
    /// in the output's worker thread on every chunk, before the write-time
    /// volume and for self-managed backends as well.
    ///
    /// `secondary_depth` is the queue capacity of every secondary. A paced
    /// secondary drains at real time while the decoder runs ahead by the
    /// primary's whole lead (its queue plus the device buffer), so it must hold
    /// at least that much or the start-up / post-seek burst is dropped.
    pub fn spawn_with_filters(
        outputs: Vec<(Box<dyn AudioOutput>, Arc<AtomicU8>)>,
        chains: Vec<FilterChain>,
        depth: usize,
        secondary_depth: usize,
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
            let (tx, rx) = sync_channel::<OutputMsg>(if primary {
                depth
            } else {
                secondary_depth.max(depth)
            });
            let abort = Arc::new(AtomicBool::new(false));
            let worker_abort = abort.clone();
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
                    if primary {
                        if let Err(e) = out.start() {
                            warn!("primary output worker failed to start: {e}");
                            // The caller is waiting for the verdict.
                            let _ = start_tx.send(Err(e));
                            return;
                        }
                        let _ = start_tx.send(Ok(()));
                    } else if !start_secondary(out.as_mut(), &worker_abort) {
                        warn!("secondary output worker gave up starting");
                        return;
                    }
                    debug!(
                        "{} output worker started",
                        if primary { "primary" } else { "secondary" }
                    );
                    let self_managed = out.self_managed();
                    let mut vol = VolumeFilter::new(vol_arc);
                    // The backend's own pause state, kept in line with
                    // `worker_control` by `sync_pause`.
                    let mut backend_paused = false;
                    loop {
                        if worker_abort.load(Ordering::Acquire) {
                            let _ = out.stop();
                            break;
                        }
                        match rx.recv() {
                            Ok(OutputMsg::Samples(generation, arc)) => {
                                // Stale (pre-flush) audio is dropped here, as
                                // early as possible (this was measurable as
                                // ~680ms of the seek latency: exactly this
                                // channel's depth-16 backlog). A flush can
                                // still land between this check and the
                                // backend's write, so the chunk's own
                                // generation travels into `write`: a
                                // self-managed backend stamps it on the chunk
                                // it queues, and its callback drops it if stale.
                                if generation != worker_control.generation() {
                                    continue;
                                }
                                if self_managed {
                                    // A self-managed backend must keep
                                    // receiving current-generation audio
                                    // while paused so it is queued and ready
                                    // the instant its own callback resumes
                                    // draining it.
                                    sync_pause(out.as_mut(), &worker_control, &mut backend_paused);
                                } else {
                                    // No real-time callback of its own: hold
                                    // the chunk (and the backlog behind it)
                                    // until playback resumes.
                                    if !hold_while_paused(
                                        out.as_mut(),
                                        &worker_control,
                                        &mut backend_paused,
                                        &worker_abort,
                                        generation,
                                    ) || generation != worker_control.generation()
                                    {
                                        continue;
                                    }
                                }
                                let mut buf = arc.to_vec();
                                if !chain.is_empty() {
                                    chain.apply(&mut buf);
                                }
                                if !self_managed {
                                    vol.apply(&mut buf);
                                }
                                if let Err(e) = out.write(&buf, generation) {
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
                            Ok(OutputMsg::Finish(generation)) => {
                                if generation == worker_control.generation()
                                    && let Err(e) = out.finish(generation)
                                {
                                    warn!("output could not play its last samples: {e}");
                                }
                            }
                            Ok(OutputMsg::Wake) => {
                                sync_pause(out.as_mut(), &worker_control, &mut backend_paused);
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
                abort,
            });
        }

        Ok(MultiOutput {
            workers,
            played_frame_rate,
            control,
        })
    }

    /// Fan one chunk to all outputs, tagged with `generation`: the flush
    /// generation the caller sampled BEFORE it started decoding the chunk, so
    /// a flush that lands while the chunk is in flight (a seek, a stop) makes
    /// it stale instead of stamping pre-flush audio with the new generation.
    ///
    /// Waits on the primary for back-pressure; uses `try_send` (drop-on-full)
    /// for every secondary.  The wait gives up (dropping the chunk) once a
    /// flush makes it stale, so `stop`/`play`/seek never hang behind a stalled
    /// device.  Returns `Err` only if the primary worker is gone.
    pub fn write(&self, chunk: Arc<[f32]>, generation: u64) -> Result<()> {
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

    /// Tell every output that the stream of `generation` ended, so the audio
    /// it holds back is queued behind the chunks already written. Call before
    /// waiting for the outputs to play out.
    pub fn finish(&self, generation: u64) -> Result<()> {
        for w in &self.workers {
            if w.primary {
                self.send_primary(w, OutputMsg::Finish(generation), generation)?;
            } else {
                let _ = w.tx.try_send(OutputMsg::Finish(generation));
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
    /// non-self-managed workers above) and wakes the workers so they pause
    /// their backend (e.g. `cpal::Stream::pause`). The wake-up is best-effort;
    /// a worker whose queue is full is busy and syncs before its next chunk.
    pub fn pause(&self) {
        self.control.set_paused(true);
        self.wake_workers();
    }

    /// Resume all outputs (instant control flag + worker wake-up).
    pub fn resume(&self) {
        self.control.set_paused(false);
        self.wake_workers();
    }

    fn wake_workers(&self) {
        for w in &self.workers {
            let _ = w.tx.try_send(OutputMsg::Wake);
        }
    }

    /// Stop all workers and join them (bounded, see `Drop`).
    ///
    /// The primary is asked to finish what is queued first; secondaries are
    /// aborted right away, so none of them can still hold a port or file when
    /// the caller builds a replacement.
    pub fn stop(self) {
        drop(self);
    }
}

/// Poll interval while waiting for room in the primary's queue.
const SEND_POLL: Duration = Duration::from_millis(2);
/// How long `Drop` waits to queue `Stop` on a full primary queue.
const STOP_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// How long `Drop` lets the primary play out its queue before aborting it.
const JOIN_GRACE: Duration = Duration::from_millis(500);
/// How long `Drop` waits for the workers to exit before detaching them.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

impl Drop for MultiOutput {
    fn drop(&mut self) {
        // A flush just before this (engine-side, on seek/stop/song-change)
        // already makes self-managed callbacks silence almost instantly.
        // Nothing here may block forever on a stalled device: a worker stuck
        // inside a write is abandoned after the timeouts (dropping the sender
        // also makes it exit once the write returns).
        let mut joinable = Vec::with_capacity(self.workers.len());
        for w in std::mem::take(&mut self.workers) {
            if w.primary {
                // Graceful: `Stop` queues behind the remaining chunks.
                let deadline = Instant::now() + STOP_SEND_TIMEOUT;
                let mut msg = OutputMsg::Stop;
                loop {
                    match w.tx.try_send(msg) {
                        Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                        Err(TrySendError::Full(returned)) => {
                            if Instant::now() >= deadline {
                                w.abort.store(true, Ordering::Release);
                                break;
                            }
                            msg = returned;
                            thread::sleep(SEND_POLL);
                        }
                    }
                }
            } else {
                // A secondary's backlog can be seconds of paced audio: abort.
                w.abort.store(true, Ordering::Release);
                let _ = w.tx.try_send(OutputMsg::Stop);
            }
            // Dropping the sender wakes a worker idle in `recv`.
            let Worker {
                handle,
                primary,
                abort,
                tx,
            } = w;
            drop(tx);
            if let Some(handle) = handle {
                joinable.push((handle, abort, primary));
            }
        }

        let start = Instant::now();
        let grace = start + JOIN_GRACE;
        let deadline = start + JOIN_TIMEOUT;
        let mut aborted = false;
        while !joinable.is_empty() {
            let mut i = 0;
            while i < joinable.len() {
                if joinable[i].0.is_finished() {
                    let _ = joinable.swap_remove(i).0.join();
                } else {
                    i += 1;
                }
            }
            if joinable.is_empty() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                for (_, _, primary) in &joinable {
                    warn!(
                        "{} output worker did not stop in time; detaching it",
                        if *primary { "primary" } else { "secondary" }
                    );
                }
                break;
            }
            if !aborted && now >= grace {
                // The primary is not draining in time (held while paused, or
                // a long paced backlog): stop waiting for the queue to play.
                for (_, abort, _) in &joinable {
                    abort.store(true, Ordering::Release);
                }
                aborted = true;
            }
            thread::sleep(SEND_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_output::PauseState;
    use parking_lot::Mutex;
    use std::sync::atomic::AtomicUsize;

    fn control() -> Arc<OutputControl> {
        Arc::new(OutputControl::new())
    }

    /// Write a chunk tagged with the live generation (what an engine that has
    /// just sampled it does).
    fn put(multi: &MultiOutput, chunk: Arc<[f32]>) -> rmpd_core::error::Result<()> {
        multi.write(chunk, multi.control().generation())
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
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
        fn write(&mut self, samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
                put(&multi, Arc::clone(&chunk)).is_ok(),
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

    /// Pausing keeps the queued backlog: nothing is played (or counted as
    /// played) while paused, and resuming plays every queued chunk, so the
    /// audible position stays exact.
    #[test]
    fn pause_holds_queued_backlog_and_resume_plays_it() {
        let count = Arc::new(AtomicUsize::new(0));
        let ctl = control();
        let queued = 8;

        let primary = SlowOutput {
            count: Arc::clone(&count),
            delay: Duration::from_millis(30),
            state: PauseState::new(),
        };
        let multi = MultiOutput::spawn(
            vec![Box::new(primary)],
            16,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");

        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..queued {
            put(&multi, Arc::clone(&chunk)).expect("write must not fail");
        }
        multi.pause();
        // Let a chunk that was already inside `write` finish.
        std::thread::sleep(Duration::from_millis(100));
        let while_paused = count.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            count.load(Ordering::SeqCst),
            while_paused,
            "nothing may be played while paused"
        );
        assert!(while_paused < queued, "the backlog must still be queued");
        assert_eq!(ctl.played_frames(), while_paused as u64 * 32);

        multi.resume();
        let deadline = Instant::now() + Duration::from_secs(3);
        while count.load(Ordering::SeqCst) < queued && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            queued,
            "resume must play the whole held backlog"
        );
        assert_eq!(ctl.played_frames(), queued as u64 * 32);
        multi.stop();
    }

    /// Backend that records its pause state and whether it was paused at
    /// each write.
    struct PauseTrackingOutput {
        paused: Arc<AtomicBool>,
        writes_while_paused: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
        gate: Option<std::sync::mpsc::Receiver<()>>,
        state: PauseState,
    }

    impl AudioOutput for PauseTrackingOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            if self.paused.load(Ordering::SeqCst) {
                self.writes_while_paused.fetch_add(1, Ordering::SeqCst);
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn pause(&mut self) -> rmpd_core::error::Result<()> {
            self.paused.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn resume(&mut self) -> rmpd_core::error::Result<()> {
            self.paused.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A cached output whose backend was paused by the previous song is
    /// resumed by its first chunk when the engine merely cleared the shared
    /// pause flag (as `stop_internal` does) without calling `resume()`.
    #[test]
    fn reused_output_left_paused_resumes_with_the_control_flag() {
        let paused = Arc::new(AtomicBool::new(false));
        let writes_while_paused = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let ctl = control();
        let multi = MultiOutput::spawn(
            vec![Box::new(PauseTrackingOutput {
                paused: Arc::clone(&paused),
                writes_while_paused: Arc::clone(&writes_while_paused),
                writes: Arc::clone(&writes),
                gate: None,
                state: PauseState::new(),
            })],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");

        multi.pause();
        wait_until("the backend to pause", || paused.load(Ordering::SeqCst));

        // The next song: the flag is cleared behind MultiOutput's back.
        ctl.set_paused(false);
        ctl.flush();
        put(&multi, Arc::from(vec![0.0f32; 64].as_slice())).unwrap();
        wait_until("the chunk to be written", || {
            writes.load(Ordering::SeqCst) == 1
        });
        assert_eq!(
            writes_while_paused.load(Ordering::SeqCst),
            0,
            "the backend must be resumed before it gets the chunk"
        );
        multi.stop();
    }

    /// A pause whose wake-up cannot be queued (the worker's queue is full)
    /// still reaches the backend, and the following resume does too.
    #[test]
    fn pause_and_resume_are_not_lost_on_a_full_queue() {
        let paused = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let multi = MultiOutput::spawn(
            vec![Box::new(PauseTrackingOutput {
                paused: Arc::clone(&paused),
                writes_while_paused: Arc::new(AtomicUsize::new(0)),
                writes: Arc::clone(&writes),
                gate: Some(gate_rx),
                state: PauseState::new(),
            })],
            2,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        )
        .expect("spawn failed");

        // One chunk parks the worker in `write`; two more fill the queue.
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..3 {
            put(&multi, Arc::clone(&chunk)).unwrap();
        }
        multi.pause(); // the wake-up finds the queue full
        gate_tx.send(()).unwrap();
        wait_until("the backend to pause", || paused.load(Ordering::SeqCst));

        multi.resume();
        wait_until("the backend to resume", || !paused.load(Ordering::SeqCst));
        wait_until("the held backlog to play", || {
            writes.load(Ordering::SeqCst) == 3
        });
        multi.stop();
    }

    /// A chunk stamped with a generation that a flush has since replaced
    /// (decoded before the flush) never reaches the backend.
    #[test]
    fn chunk_decoded_before_a_flush_is_stale_on_arrival() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let ctl = control();
        let multi = MultiOutput::spawn(
            vec![Box::new(RecordingOutput {
                log: Arc::clone(&log),
                state: PauseState::new(),
                gate: None,
            })],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            Arc::clone(&ctl),
        )
        .expect("spawn failed");

        let sampled = ctl.generation();
        ctl.flush();
        multi
            .write(Arc::from(vec![1.0f32; 64].as_slice()), sampled)
            .unwrap();
        put(&multi, Arc::from(vec![2.0f32; 64].as_slice())).unwrap();
        multi.stop();
        assert_eq!(*log.lock(), vec![2.0], "only the post-flush chunk plays");
    }

    /// A paced secondary gets the decoder's whole start-up burst when its
    /// queue is sized for it.
    #[test]
    fn deep_secondary_queue_absorbs_the_startup_burst() {
        let count = Arc::new(AtomicUsize::new(0));
        let chunks = 30;
        let outputs: Vec<(Box<dyn AudioOutput>, Arc<AtomicU8>)> = vec![
            (
                Box::new(CountingOutput {
                    count: Arc::new(AtomicUsize::new(0)),
                    state: PauseState::new(),
                }),
                Arc::new(AtomicU8::new(100)),
            ),
            (
                Box::new(SlowOutput {
                    count: Arc::clone(&count),
                    delay: Duration::from_millis(5),
                    state: PauseState::new(),
                }),
                Arc::new(AtomicU8::new(100)),
            ),
        ];
        let multi = MultiOutput::spawn_with_filters(outputs, Vec::new(), 4, 40, 2, control())
            .expect("spawn failed");
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..chunks {
            put(&multi, Arc::clone(&chunk)).unwrap();
        }
        wait_until("the secondary to play every chunk", || {
            count.load(Ordering::SeqCst) == chunks
        });
        multi.stop();
    }

    /// Output that records when it has been stopped, with a slow `write`.
    struct StopFlagOutput {
        stopped: Arc<AtomicBool>,
        state: PauseState,
    }

    impl AudioOutput for StopFlagOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            Ok(())
        }
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        }
        fn stop(&mut self) -> rmpd_core::error::Result<()> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn pause_state(&self) -> &PauseState {
            &self.state
        }
        fn pause_state_mut(&mut self) -> &mut PauseState {
            &mut self.state
        }
    }

    /// Dropping a `MultiOutput` releases its secondaries before returning, so
    /// a replacement can claim the same port or file, even with a backlog.
    #[test]
    fn drop_releases_secondaries_before_returning() {
        let stopped = Arc::new(AtomicBool::new(false));
        let outputs: Vec<(Box<dyn AudioOutput>, Arc<AtomicU8>)> = vec![
            (
                Box::new(CountingOutput {
                    count: Arc::new(AtomicUsize::new(0)),
                    state: PauseState::new(),
                }),
                Arc::new(AtomicU8::new(100)),
            ),
            (
                Box::new(StopFlagOutput {
                    stopped: Arc::clone(&stopped),
                    state: PauseState::new(),
                }),
                Arc::new(AtomicU8::new(100)),
            ),
        ];
        let multi = MultiOutput::spawn_with_filters(outputs, Vec::new(), 4, 16, 2, control())
            .expect("spawn failed");
        let chunk: Arc<[f32]> = Arc::from(vec![0.0f32; 64].as_slice());
        for _ in 0..16 {
            put(&multi, Arc::clone(&chunk)).unwrap();
        }
        drop(multi); // the secondary still has ~0.8 s of backlog queued
        assert!(
            stopped.load(Ordering::SeqCst),
            "the secondary must be stopped when the MultiOutput is dropped"
        );
    }

    /// Output whose `start` fails a few times first.
    struct FlakyStartOutput {
        failures_left: usize,
        count: Arc<AtomicUsize>,
        state: PauseState,
    }

    impl AudioOutput for FlakyStartOutput {
        fn start(&mut self) -> rmpd_core::error::Result<()> {
            if self.failures_left > 0 {
                self.failures_left -= 1;
                return Err(RmpdError::Player("address in use".into()));
            }
            Ok(())
        }
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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

    /// A secondary that cannot start at first (its port is still being
    /// released) is retried instead of staying dead.
    #[test]
    fn secondary_start_failure_is_retried() {
        let count = Arc::new(AtomicUsize::new(0));
        let multi = MultiOutput::spawn(
            vec![
                Box::new(CountingOutput {
                    count: Arc::new(AtomicUsize::new(0)),
                    state: PauseState::new(),
                }),
                Box::new(FlakyStartOutput {
                    failures_left: 2,
                    count: Arc::clone(&count),
                    state: PauseState::new(),
                }),
            ],
            4,
            Arc::new(AtomicU8::new(100)),
            2,
            control(),
        )
        .expect("spawn failed");
        put(&multi, Arc::from(vec![0.0f32; 64].as_slice())).unwrap();
        wait_until("the retried secondary to play the chunk", || {
            count.load(Ordering::SeqCst) == 1
        });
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
        put(&multi, Arc::from(vec![0.0f32; 64].as_slice())).expect("write must not fail");

        // Queue a batch of old-generation ("stale") chunks, each starting
        // with a distinctive 1.0 sample.
        for _ in 0..8 {
            let chunk: Arc<[f32]> = Arc::from(vec![1.0f32; 64].as_slice());
            put(&multi, chunk).expect("write must not fail");
        }

        // Flush: bump the generation as the engine does before a
        // seek/stop/song-change, THEN queue fresh audio (2.0-tagged).
        ctl.flush();
        for _ in 0..2 {
            let chunk: Arc<[f32]> = Arc::from(vec![2.0f32; 64].as_slice());
            put(&multi, chunk).expect("write must not fail");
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
            if put(&multi, Arc::clone(&chunk)).is_err() {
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
        fn write(&mut self, _samples: &[f32], _generation: u64) -> rmpd_core::error::Result<()> {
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
            put(&multi, Arc::clone(&chunk)).unwrap();
        }
        let flusher = {
            let ctl = Arc::clone(&ctl);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                ctl.flush();
            })
        };
        let started = std::time::Instant::now();
        put(&multi, Arc::clone(&chunk)).expect("a flush must release a blocked write");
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
            put(&multi, Arc::clone(&chunk)).unwrap();
        }
        multi.stop(); // drains the queue before the worker exits
        assert_eq!(ctl.played_frames(), 96);
    }
}
