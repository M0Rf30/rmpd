// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native DSD output using PipeWire's `audio/dsd` format negotiation.

use crate::bounded_send::{POLL, STALL_TIMEOUT};
use crate::dsd_stream::{DsdSourceFormat, interleave, normalize_packet_into};
use crate::pipewire_target::{PipeWireTarget, node_name_for};
use parking_lot::Mutex;
use pipewire as pw;
use playcore::control::OutputControl;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::pod::{Property, Value};
use rmpd_core::error::{Result, RmpdError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, LazyLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::ChannelDataLayout;

/// Default queue sizing when `buffer_time_ms` is unset.
const DEFAULT_BUFFER_TIME_MS: u32 = 500;
const NEGOTIATE_TIMEOUT_MS: u64 = 2_000;
const NEGOTIATE_TIMEOUT: Duration = Duration::from_millis(NEGOTIATE_TIMEOUT_MS);
/// The outer startup wait exceeds [`NEGOTIATE_TIMEOUT`] so `run_stream` can
/// report why negotiation failed instead of the caller timing out first.
const START_TIMEOUT: Duration = Duration::from_millis(NEGOTIATE_TIMEOUT_MS + 500);
/// DSD idle pattern (`0x69`, alternating ones and zeros), matching DoP idle
/// silence. Pauses and underruns emit this rather than all zero bits so the
/// DAC stays locked to the DSD stream.
const SILENCE: u8 = 0x69;
const MAX_INTERLEAVE: i32 = 8;
const MAX_CHANNELS: usize = 64;
/// One complete interleave group: `MAX_CHANNELS` channels times
/// `MAX_INTERLEAVE` bytes each.
const MAX_GROUP: usize = MAX_CHANNELS * MAX_INTERLEAVE as usize;
/// Standard DSF block size per channel and DFF packet size across channels.
const DSD_PACKET_BYTES: usize = 4096;
const MIN_QUEUE_DEPTH: usize = 4;
const MAX_QUEUE_DEPTH: usize = 512;
/// Upper bound on packet payload held in the queue, keeping the slot clamp
/// independent of channel count and DSD rate.
const MAX_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Retry a sink that rejected DSD after this interval so a hot-plugged DSD
/// DAC is picked up without a restart, while consecutive tracks still skip
/// the negotiation probe.
const REJECTION_TTL: Duration = Duration::from_secs(600);

struct DsdChunk {
    generation: u64,
    packet: Vec<u8>,
}

enum QueueOutcome {
    Sent,
    Stale(DsdChunk),
    Failed(RmpdError, DsdChunk),
}

/// Result of handing a decoded DSD packet to the output.
pub(crate) struct DsdWriteOutcome {
    /// Caller buffer returned for the next decoded packet.
    pub(crate) recycle: Vec<u8>,
    /// False when a flush advanced the generation before the packet entered
    /// the queue, so the packet was dropped and never reaches the device.
    pub(crate) queued: bool,
}

/// Queues `chunk`, waiting for room while the stream is healthy. Time spent
/// paused does not count toward the stall timeout.
fn queue_packet(
    sender: &SyncSender<DsdChunk>,
    mut chunk: DsdChunk,
    control: &OutputControl,
    shared: &Shared,
    stall_timeout: Duration,
) -> QueueOutcome {
    let mut stalled = Duration::ZERO;
    loop {
        if shared.failed.load(Ordering::Acquire) {
            return QueueOutcome::Failed(
                RmpdError::Player("PipeWire DSD stream failed".into()),
                chunk,
            );
        }
        if chunk.generation != control.generation() {
            return QueueOutcome::Stale(chunk);
        }
        match sender.try_send(chunk) {
            Ok(()) => return QueueOutcome::Sent,
            Err(TrySendError::Disconnected(returned)) => {
                return QueueOutcome::Failed(
                    RmpdError::Player("PipeWire DSD stream closed".into()),
                    returned,
                );
            }
            Err(TrySendError::Full(returned)) => {
                chunk = returned;
                let paused = control.is_paused() || shared.paused.load(Ordering::Acquire);
                if !paused {
                    stalled += POLL;
                    if stalled >= stall_timeout {
                        return QueueOutcome::Failed(
                            RmpdError::Player("PipeWire DSD output stopped consuming audio".into()),
                            chunk,
                        );
                    }
                }
                std::thread::sleep(POLL);
            }
        }
    }
}

struct StartupError {
    message: String,
    /// True when the sink rejected or failed to negotiate DSD for the offered
    /// format, so later tracks can skip the probe.
    rejected: bool,
}

/// Typical packet length for the source layout: DSF blocks are 4096 bytes per
/// channel, while DFF interleaves a 4096-byte packet across channels.
fn nominal_packet_bytes(format: DsdSourceFormat) -> usize {
    let channels = usize::from(format.channels).max(1);
    match format.layout {
        ChannelDataLayout::Planar => DSD_PACKET_BYTES * channels,
        ChannelDataLayout::Interleaved => (DSD_PACKET_BYTES / channels).max(1) * channels,
    }
}

/// Number of packet slots needed to hold about `buffer_time_ms` of DSD audio.
///
/// Packets get shorter in wall-clock time as the DSD rate rises, so the slot
/// count follows the byte rate instead of a fixed chunk duration. Packets are
/// variable length, making this a nominal estimate bounded by
/// [`MAX_QUEUE_BYTES`] and a minimum of [`MIN_QUEUE_DEPTH`] slots so the queue
/// neither starves on a cold start nor scales memory with channel count.
fn queue_depth(
    buffer_time_ms: u32,
    byte_rate: u32,
    channels: u8,
    nominal_packet_bytes: usize,
) -> usize {
    let buffer_ms = if buffer_time_ms == 0 {
        DEFAULT_BUFFER_TIME_MS
    } else {
        buffer_time_ms
    };
    let bytes = u64::from(buffer_ms)
        .saturating_mul(u64::from(byte_rate))
        .saturating_mul(u64::from(channels))
        / 1000;
    let packet = nominal_packet_bytes.max(1) as u64;
    let depth = bytes.div_ceil(packet);
    let byte_cap = (MAX_QUEUE_BYTES as u64 / packet).max(MIN_QUEUE_DEPTH as u64);
    let max_depth = MAX_QUEUE_DEPTH.min(byte_cap as usize) as u64;
    depth.clamp(MIN_QUEUE_DEPTH as u64, max_depth) as usize
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RejectionKey {
    target: Option<PipeWireTarget>,
    node_name: String,
    rate: u32,
    channels: u8,
}

#[derive(Default)]
struct RejectionCache {
    entries: Vec<(RejectionKey, Instant)>,
}

impl RejectionCache {
    fn is_rejected(&mut self, key: &RejectionKey, now: Instant) -> bool {
        self.purge(now);
        self.entries.iter().any(|(cached, _)| cached == key)
    }

    fn record(&mut self, key: RejectionKey, now: Instant) {
        self.purge(now);
        match self.entries.iter_mut().find(|(cached, _)| *cached == key) {
            Some((_, at)) => *at = now,
            None => self.entries.push((key, now)),
        }
    }

    fn purge(&mut self, now: Instant) {
        self.entries
            .retain(|(_, at)| now.saturating_duration_since(*at) < REJECTION_TTL);
    }
}

static REJECTION_CACHE: LazyLock<Mutex<RejectionCache>> =
    LazyLock::new(|| Mutex::new(RejectionCache::default()));

fn is_rejection_cached(key: &RejectionKey) -> bool {
    REJECTION_CACHE.lock().is_rejected(key, Instant::now())
}

fn record_rejection(key: RejectionKey) {
    REJECTION_CACHE.lock().record(key, Instant::now());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Negotiation {
    interleave: usize,
    reverse_bits: bool,
}

struct Shared {
    negotiation: Mutex<Option<Negotiation>>,
    failed: AtomicBool,
    streaming: AtomicBool,
    /// Pause hold owned by this output. The engine also flips `OutputControl`
    /// pause at the command boundary; this flag mirrors `pause()`/`resume()`
    /// for callers that drive the output directly.
    paused: AtomicBool,
}

impl Shared {
    /// Clear per-stream negotiation state so a restarted output negotiates
    /// from scratch instead of inheriting the previous stream's result.
    fn reset(&self) {
        *self.negotiation.lock() = None;
        self.failed.store(false, Ordering::Release);
        self.streaming.store(false, Ordering::Release);
        self.paused.store(false, Ordering::Release);
    }
}

struct ProcessState {
    rx: Receiver<DsdChunk>,
    recycle: SyncSender<Vec<u8>>,
    control: Arc<OutputControl>,
    shared: Arc<Shared>,
    negotiation: Negotiation,
    channels: usize,
    current: Vec<u8>,
    current_offset: usize,
    current_generation: u64,
    carry: [u8; MAX_GROUP],
    carry_len: usize,
    /// A packet buffer rejected by the full recycle channel. Holding it here
    /// keeps `try_send` failure from freeing memory on the real-time thread.
    spare: Option<Vec<u8>>,
}

impl ProcessState {
    fn process(&mut self, stream: &pw::stream::Stream) {
        let Some(mut buffer) = stream.dequeue_buffer() else {
            return;
        };
        let datas = buffer.datas_mut();
        let Some(data) = datas.first_mut() else {
            return;
        };
        let group = self.channels * self.negotiation.interleave;
        let usable = (1..=self.carry.len()).contains(&group);
        let paused = self.control.is_paused() || self.shared.paused.load(Ordering::Acquire);
        let generation = self.control.generation();
        self.flush_spare();
        if self.current_generation < generation {
            self.recycle_current();
            self.carry_len = 0;
        }
        let mut written = 0;
        let capacity;
        if let Some(output) = data.data() {
            capacity = if usable {
                output.len() / group * group
            } else {
                0
            };
            if usable && !paused {
                while written + group <= capacity {
                    if self.carry_len < group {
                        self.fill_group(generation);
                    }
                    if self.carry_len < group {
                        break;
                    }
                    interleave(
                        &self.carry[..group],
                        &mut output[written..written + group],
                        self.channels,
                        self.negotiation.interleave,
                        self.negotiation.reverse_bits,
                    );
                    self.carry_len = 0;
                    written += group;
                    self.control.add_played_frames(
                        self.current_generation,
                        self.negotiation.interleave as u64,
                    );
                }
            }
            output[written..capacity].fill(SILENCE);
        } else {
            capacity = 0;
        }
        let chunk = data.chunk_mut();
        *chunk.offset_mut() = 0;
        *chunk.stride_mut() = if usable { group as i32 } else { 0 };
        *chunk.size_mut() = capacity as u32;
    }

    /// Buffers one complete interleave group from queued packets. Never
    /// allocates or frees on the real-time thread.
    fn fill_group(&mut self, generation: u64) {
        let group = self.channels * self.negotiation.interleave;
        if group == 0 || group > self.carry.len() {
            return;
        }
        while self.carry_len < group {
            if self.current_offset >= self.current.len() {
                self.recycle_current();
                match self.rx.try_recv() {
                    Ok(chunk) if chunk.generation < generation => {
                        self.recycle_buffer(chunk.packet);
                        continue;
                    }
                    Ok(chunk) => {
                        self.current = chunk.packet;
                        self.current_generation = chunk.generation;
                        self.current_offset = 0;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
                }
            }
            if self.current_generation < generation {
                self.recycle_current();
                continue;
            }
            let count = (group - self.carry_len)
                .min(self.current.len().saturating_sub(self.current_offset));
            if count == 0 {
                self.recycle_current();
                continue;
            }
            self.carry[self.carry_len..self.carry_len + count]
                .copy_from_slice(&self.current[self.current_offset..self.current_offset + count]);
            self.carry_len += count;
            self.current_offset += count;
        }
    }

    fn recycle_current(&mut self) {
        let current = std::mem::take(&mut self.current);
        if current.capacity() > 0 {
            self.recycle_buffer(current);
        }
        self.current_offset = 0;
    }

    /// Returns a packet buffer to the producer. The recycle channel is sized
    /// for every packet buffer the producer can allocate, so `try_send` should
    /// always succeed; the spare slot absorbs a rejection without freeing on
    /// the real-time thread if that sizing invariant is ever broken.
    fn recycle_buffer(&mut self, buffer: Vec<u8>) {
        if buffer.capacity() == 0 {
            return;
        }
        self.flush_spare();
        match self.recycle.try_send(buffer) {
            Ok(()) => {}
            Err(TrySendError::Full(buffer) | TrySendError::Disconnected(buffer)) => {
                if self.spare.is_none() {
                    self.spare = Some(buffer);
                } else {
                    // Leaking the excess buffer is preferable to freeing on
                    // the real-time thread and should be unreachable with the
                    // channel sized for the producer's live buffer count.
                    std::mem::forget(buffer);
                }
            }
        }
    }

    fn flush_spare(&mut self) {
        let Some(spare) = self.spare.take() else {
            return;
        };
        match self.recycle.try_send(spare) {
            Ok(()) => {}
            Err(TrySendError::Full(spare) | TrySendError::Disconnected(spare)) => {
                self.spare = Some(spare);
            }
        }
    }
}

/// A PipeWire output fed with raw DSD packets by the playback thread.
pub(crate) struct PipeWireDsdOutput {
    format: DsdSourceFormat,
    buffer_time_ms: u32,
    control: Arc<OutputControl>,
    shared: Arc<Shared>,
    sender: Option<SyncSender<DsdChunk>>,
    recycle: Option<Receiver<Vec<u8>>>,
    terminate: Option<pw::channel::Sender<()>>,
    loop_thread: Option<JoinHandle<()>>,
    target: Option<PipeWireTarget>,
    node_name: String,
    scratch: Vec<u8>,
    spare: Vec<u8>,
}

impl PipeWireDsdOutput {
    pub(crate) fn new(
        format: DsdSourceFormat,
        buffer_time_ms: u32,
        control: Arc<OutputControl>,
        target: Option<PipeWireTarget>,
        node_name: String,
    ) -> Result<Self> {
        if format.channels == 0
            || format.rate == 0
            || !format.rate.is_multiple_of(8)
            || usize::from(format.channels) > MAX_CHANNELS
        {
            return Err(RmpdError::Player("invalid native DSD source format".into()));
        }
        Ok(Self {
            format,
            buffer_time_ms,
            control,
            shared: Arc::new(Shared {
                negotiation: Mutex::new(None),
                failed: AtomicBool::new(false),
                streaming: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            }),
            sender: None,
            recycle: None,
            terminate: None,
            loop_thread: None,
            target,
            node_name,
            scratch: Vec::new(),
            spare: Vec::new(),
        })
    }

    fn rejection_key(&self) -> RejectionKey {
        RejectionKey {
            target: self.target.clone(),
            node_name: self.node_name.clone(),
            rate: self.format.rate,
            channels: self.format.channels,
        }
    }

    /// Whether the sink rejected this format within [`REJECTION_TTL`], so
    /// starting would only repeat a failed negotiation.
    pub(crate) fn recently_rejected(&self) -> bool {
        is_rejection_cached(&self.rejection_key())
    }

    pub(crate) fn start(&mut self) -> Result<()> {
        if self.loop_thread.is_some() {
            return Ok(());
        }
        self.shared.reset();
        let rejection_key = self.rejection_key();
        let depth = queue_depth(
            self.buffer_time_ms,
            self.format.byte_rate(),
            self.format.channels,
            nominal_packet_bytes(self.format),
        );
        let (tx, rx) = sync_channel::<DsdChunk>(depth);
        let (recycle_tx, recycle_rx) = sync_channel::<Vec<u8>>(depth + 2);
        let format = self.format;
        let shared = self.shared.clone();
        let (term_tx, term_rx) = pw::channel::channel::<()>();
        let (startup_tx, startup_rx) = sync_channel::<std::result::Result<(), StartupError>>(1);
        let control = self.control.clone();
        let target = self.target.clone();
        let node_name = self.node_name.clone();
        let handle = std::thread::Builder::new()
            .name("rmpd-pipewire-dsd".into())
            .spawn(move || {
                if let Err(error) = run_stream(
                    format,
                    node_name,
                    rx,
                    recycle_tx,
                    control,
                    shared,
                    term_rx,
                    &startup_tx,
                    target,
                ) {
                    let _ = startup_tx.send(Err(StartupError {
                        message: error,
                        rejected: false,
                    }));
                }
            })
            .map_err(|e| RmpdError::Player(format!("failed to spawn PipeWire DSD thread: {e}")))?;

        match startup_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) if self.is_native_dsd() => {
                self.sender = Some(tx);
                self.recycle = Some(recycle_rx);
                self.terminate = Some(term_tx);
                self.loop_thread = Some(handle);
                self.shared.paused.store(false, Ordering::Release);
                Ok(())
            }
            outcome => {
                let (message, rejected) = match outcome {
                    Ok(Ok(())) => ("PipeWire did not confirm native DSD".to_owned(), true),
                    Ok(Err(error)) => (error.message, error.rejected),
                    Err(_) => ("PipeWire DSD negotiation timed out".to_owned(), true),
                };
                if rejected {
                    record_rejection(rejection_key);
                }
                let _ = term_tx.send(());
                let _ = handle.join();
                Err(RmpdError::Player(message))
            }
        }
    }

    fn is_native_dsd(&self) -> bool {
        self.shared.streaming.load(Ordering::Acquire)
    }

    /// Normalizes `bytes` to interleave-1 MSB-first and queues them. Returns the
    /// recycled buffer to reuse for the next packet and whether the packet was
    /// actually queued.
    pub(crate) fn write(&mut self, mut bytes: Vec<u8>, generation: u64) -> Result<DsdWriteOutcome> {
        let Some(sender) = &self.sender else {
            return Err(RmpdError::Player("PipeWire DSD output not started".into()));
        };
        let mut packet = self
            .recycle
            .as_ref()
            .and_then(|recycle| recycle.try_recv().ok())
            .unwrap_or_else(|| std::mem::take(&mut self.spare));
        packet.resize(bytes.len(), 0);
        normalize_packet_into(self.format, &bytes, &mut self.scratch, &mut packet);
        let chunk = DsdChunk { generation, packet };
        match queue_packet(sender, chunk, &self.control, &self.shared, STALL_TIMEOUT) {
            QueueOutcome::Sent => {
                bytes.clear();
                Ok(DsdWriteOutcome {
                    recycle: bytes,
                    queued: true,
                })
            }
            QueueOutcome::Stale(chunk) => {
                self.spare = chunk.packet;
                Ok(DsdWriteOutcome {
                    recycle: bytes,
                    queued: false,
                })
            }
            QueueOutcome::Failed(error, chunk) => {
                self.spare = chunk.packet;
                Err(error)
            }
        }
    }

    pub(crate) fn pause(&mut self) -> Result<()> {
        self.shared.paused.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn resume(&mut self) -> Result<()> {
        self.shared.paused.store(false, Ordering::Release);
        Ok(())
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        self.sender = None;
        self.recycle = None;
        if let Some(terminate) = self.terminate.take() {
            let _ = terminate.send(());
        }
        if let Some(handle) = self.loop_thread.take() {
            let _ = handle.join();
        }
        self.shared.paused.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for PipeWireDsdOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

macro_rules! bail {
    ($value:expr, $what:literal) => {
        $value.map_err(|error| format!("{}: {}", $what, error))?
    };
}

#[allow(clippy::too_many_arguments)]
fn run_stream(
    format: DsdSourceFormat,
    node_name: String,
    rx: Receiver<DsdChunk>,
    recycle: SyncSender<Vec<u8>>,
    control: Arc<OutputControl>,
    shared: Arc<Shared>,
    term_rx: pw::channel::Receiver<()>,
    startup: &SyncSender<std::result::Result<(), StartupError>>,
    target: Option<PipeWireTarget>,
) -> std::result::Result<(), String> {
    pw::init();
    let mainloop = bail!(
        pw::main_loop::MainLoopRc::new(None),
        "create PipeWire main loop"
    );
    let context = bail!(
        pw::context::ContextRc::new(&mainloop, None),
        "create PipeWire context"
    );
    let core = bail!(context.connect_rc(None), "connect to PipeWire");
    let device_name = node_name_for(&node_name);
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::NODE_NAME => device_name.as_str(),
        *pw::keys::NODE_RATE => format!("1/{}", format.byte_rate()),
    };
    if let Some(target) = &target {
        target.apply(&mut props);
    }
    let stream = bail!(
        pw::stream::StreamBox::new(&core, &device_name, props),
        "create DSD stream"
    );

    let negotiation_shared = shared.clone();
    let streaming_shared = shared.clone();
    let process_shared = shared.clone();
    let error_shared = shared.clone();
    let _listener = bail!(
        stream
            .add_local_listener_with_user_data(ProcessState {
                rx,
                recycle,
                control,
                shared: shared.clone(),
                negotiation: Negotiation {
                    interleave: 1,
                    reverse_bits: false,
                },
                channels: usize::from(format.channels),
                current: Vec::new(),
                current_offset: 0,
                current_generation: 0,
                carry: [0; MAX_GROUP],
                carry_len: 0,
                spare: None,
            })
            .param_changed(move |_stream, state, id, param| {
                if id != pw::spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else { return };
                match parse_dsd_format(param) {
                    Ok(Some(value)) => {
                        state.negotiation = value;
                        *negotiation_shared.negotiation.lock() = Some(value);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!("native DSD format not usable: {error}");
                        negotiation_shared.failed.store(true, Ordering::Release);
                    }
                }
            })
            .state_changed(move |_stream, _, _, state| match state {
                pw::stream::StreamState::Error(error) => {
                    error_shared.failed.store(true, Ordering::Release);
                    tracing::warn!("native DSD PipeWire stream error: {error}");
                }
                pw::stream::StreamState::Streaming => {
                    if streaming_shared.negotiation.lock().is_some() {
                        process_shared.streaming.store(true, Ordering::Release);
                    } else {
                        process_shared.failed.store(true, Ordering::Release);
                    }
                }
                _ => {}
            })
            .process(|stream, state| state.process(stream))
            .register(),
        "register DSD listener"
    );

    let dsd_pod = make_dsd_format(format)?;
    let dsd = pw::spa::pod::Pod::from_bytes(&dsd_pod).expect("serialized DSD POD");
    let mut params = [dsd];
    let target_id = target.as_ref().and_then(PipeWireTarget::connect_id);
    bail!(
        stream.connect(
            pw::spa::utils::Direction::Output,
            target_id,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::INACTIVE
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        ),
        "connect DSD stream"
    );
    let _term = term_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });
    bail!(stream.set_active(true), "activate DSD stream");

    let deadline = Instant::now() + NEGOTIATE_TIMEOUT;
    while !shared.streaming.load(Ordering::Acquire)
        && !shared.failed.load(Ordering::Acquire)
        && Instant::now() < deadline
    {
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
    }
    if shared.failed.load(Ordering::Acquire) {
        let _ = startup.send(Err(StartupError {
            message: "PipeWire rejected native DSD".into(),
            rejected: true,
        }));
    } else if !shared.streaming.load(Ordering::Acquire) {
        let _ = startup.send(Err(StartupError {
            message: "PipeWire did not start the DSD stream".into(),
            rejected: true,
        }));
    } else {
        let _ = startup.send(Ok(()));
    }
    if shared.streaming.load(Ordering::Acquire) {
        mainloop.run();
    }

    let _ = stream.set_active(false);
    let _ = stream.disconnect();
    Ok(())
}

fn make_dsd_format(format: DsdSourceFormat) -> std::result::Result<Vec<u8>, String> {
    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(pw::spa::utils::Id(MediaType::Audio.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(pw::spa::utils::Id(MediaSubtype::Dsd.as_raw())),
        ),
        Property::new(
            FormatProperties::AudioRate.as_raw(),
            Value::Int(format.byte_rate() as i32),
        ),
        Property::new(
            FormatProperties::AudioChannels.as_raw(),
            Value::Int(i32::from(format.channels)),
        ),
    ];
    if let Some(positions) = channel_positions(format.channels) {
        properties.push(Property::new(
            FormatProperties::AudioPosition.as_raw(),
            Value::ValueArray(pw::spa::pod::ValueArray::Id(positions)),
        ));
    }
    serialize_format(properties)
}

/// FLAC channel order, matching MPD. Channels beyond 8 are left unpositioned.
fn channel_positions(channels: u8) -> Option<Vec<pw::spa::utils::Id>> {
    use pw::spa::sys::{
        SPA_AUDIO_CHANNEL_FC, SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR, SPA_AUDIO_CHANNEL_LFE,
        SPA_AUDIO_CHANNEL_MONO, SPA_AUDIO_CHANNEL_RC, SPA_AUDIO_CHANNEL_RL, SPA_AUDIO_CHANNEL_RR,
        SPA_AUDIO_CHANNEL_SL, SPA_AUDIO_CHANNEL_SR,
    };
    let ids: &[u32] = match channels {
        1 => &[SPA_AUDIO_CHANNEL_MONO],
        2 => &[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR],
        3 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_FC,
        ],
        4 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_RL,
            SPA_AUDIO_CHANNEL_RR,
        ],
        5 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_FC,
            SPA_AUDIO_CHANNEL_RL,
            SPA_AUDIO_CHANNEL_RR,
        ],
        6 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_FC,
            SPA_AUDIO_CHANNEL_LFE,
            SPA_AUDIO_CHANNEL_RL,
            SPA_AUDIO_CHANNEL_RR,
        ],
        7 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_FC,
            SPA_AUDIO_CHANNEL_LFE,
            SPA_AUDIO_CHANNEL_RC,
            SPA_AUDIO_CHANNEL_SL,
            SPA_AUDIO_CHANNEL_SR,
        ],
        8 => &[
            SPA_AUDIO_CHANNEL_FL,
            SPA_AUDIO_CHANNEL_FR,
            SPA_AUDIO_CHANNEL_FC,
            SPA_AUDIO_CHANNEL_LFE,
            SPA_AUDIO_CHANNEL_RL,
            SPA_AUDIO_CHANNEL_RR,
            SPA_AUDIO_CHANNEL_SL,
            SPA_AUDIO_CHANNEL_SR,
        ],
        _ => return None,
    };
    Some(ids.iter().map(|id| pw::spa::utils::Id(*id)).collect())
}

fn serialize_format(properties: Vec<Property>) -> std::result::Result<Vec<u8>, String> {
    let object = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(object),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|error| format!("serialize PipeWire format: {error:?}"))
}

/// Reads the fixated value of an `Id` or `Int` property. PipeWire returns
/// these as `Choice` PODs with the selected value first.
fn pod_default_u32(pod: &pw::spa::pod::Pod) -> Option<u32> {
    let bytes = pod.as_bytes();
    let read = |offset: usize| {
        bytes
            .get(offset..offset + 4)
            .map(|chunk| u32::from_ne_bytes(chunk.try_into().expect("four bytes")))
    };
    match pod.type_().0 {
        value if value == pw::spa::sys::SPA_TYPE_Id || value == pw::spa::sys::SPA_TYPE_Int => {
            read(8)
        }
        value if value == pw::spa::sys::SPA_TYPE_Choice => {
            let child_size = read(16)?;
            let child_type = read(20)?;
            if child_size < 4 {
                return None;
            }
            if child_type == pw::spa::sys::SPA_TYPE_Id || child_type == pw::spa::sys::SPA_TYPE_Int {
                read(24)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_dsd_format(param: &pw::spa::pod::Pod) -> std::result::Result<Option<Negotiation>, String> {
    let object = param
        .as_object()
        .map_err(|_| "PipeWire DSD format is not an object")?;
    let media_type = object
        .find_prop(pw::spa::utils::Id(FormatProperties::MediaType.as_raw()))
        .and_then(|property| pod_default_u32(property.value()));
    let media_subtype = object
        .find_prop(pw::spa::utils::Id(FormatProperties::MediaSubtype.as_raw()))
        .and_then(|property| pod_default_u32(property.value()));
    if media_type != Some(MediaType::Audio.as_raw())
        || media_subtype != Some(MediaSubtype::Dsd.as_raw())
    {
        return Ok(None);
    }
    let interleave = object
        .find_prop(pw::spa::utils::Id(
            FormatProperties::AudioInterleave.as_raw(),
        ))
        .and_then(|property| {
            property
                .value()
                .get_int()
                .ok()
                .or_else(|| pod_default_u32(property.value()).map(|value| value as i32))
        })
        .unwrap_or(1);
    if !(0..=MAX_INTERLEAVE).contains(&interleave) {
        return Err(format!("unsupported DSD interleave {interleave}"));
    }
    let reverse_bits = object
        .find_prop(pw::spa::utils::Id(FormatProperties::AudioBitorder.as_raw()))
        .and_then(|property| pod_default_u32(property.value()))
        == Some(pw::spa::sys::SPA_PARAM_BITORDER_lsb);
    Ok(Some(Negotiation {
        interleave: interleave.max(1) as usize,
        reverse_bits,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format() -> DsdSourceFormat {
        DsdSourceFormat {
            rate: 5_644_800,
            channels: 2,
            layout: symphonia::core::codecs::audio::ChannelDataLayout::Planar,
            bit_order: symphonia::core::codecs::audio::BitOrder::LsbFirst,
        }
    }

    fn choice_id(value: u32) -> Value {
        Value::Choice(pw::spa::pod::ChoiceValue::Id(pw::spa::utils::Choice(
            pw::spa::utils::ChoiceFlags::empty(),
            pw::spa::utils::ChoiceEnum::Enum {
                default: pw::spa::utils::Id(value),
                alternatives: vec![],
            },
        )))
    }

    fn choice_int(value: i32) -> Value {
        Value::Choice(pw::spa::pod::ChoiceValue::Int(pw::spa::utils::Choice(
            pw::spa::utils::ChoiceFlags::empty(),
            pw::spa::utils::ChoiceEnum::Enum {
                default: value,
                alternatives: vec![],
            },
        )))
    }

    fn dsd_pod(extra: Vec<Property>) -> Vec<u8> {
        let mut properties = vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                Value::Id(pw::spa::utils::Id(MediaType::Audio.as_raw())),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(pw::spa::utils::Id(MediaSubtype::Dsd.as_raw())),
            ),
        ];
        properties.extend(extra);
        serialize_format(properties).unwrap()
    }

    #[test]
    fn negotiated_format_contains_dsd_rate_and_channels() {
        let bytes = make_dsd_format(format()).unwrap();
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        let object = pod.as_object().unwrap();
        let subtype = object
            .find_prop(pw::spa::utils::Id(FormatProperties::MediaSubtype.as_raw()))
            .unwrap()
            .value()
            .get_id()
            .unwrap();
        assert_eq!(subtype.0, MediaSubtype::Dsd.as_raw());
        let rate = object
            .find_prop(pw::spa::utils::Id(FormatProperties::AudioRate.as_raw()))
            .unwrap()
            .value()
            .get_int()
            .unwrap();
        assert_eq!(rate, 705_600);
    }

    #[test]
    fn negotiated_dsd_reads_mpd_compatible_interleave_and_bitorder() {
        let bytes = serialize_format(vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                Value::Id(pw::spa::utils::Id(MediaType::Audio.as_raw())),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(pw::spa::utils::Id(MediaSubtype::Dsd.as_raw())),
            ),
            Property::new(
                FormatProperties::AudioBitorder.as_raw(),
                Value::Id(pw::spa::utils::Id(pw::spa::sys::SPA_PARAM_BITORDER_msb)),
            ),
            Property::new(FormatProperties::AudioInterleave.as_raw(), Value::Int(4)),
        ])
        .unwrap();
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: 4,
                reverse_bits: false,
            })
        );
    }

    #[test]
    fn fixated_choice_properties_are_unwrapped() {
        let bytes = serialize_format(vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                choice_id(MediaType::Audio.as_raw()),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                choice_id(MediaSubtype::Dsd.as_raw()),
            ),
            Property::new(
                FormatProperties::AudioBitorder.as_raw(),
                choice_id(pw::spa::sys::SPA_PARAM_BITORDER_lsb),
            ),
            Property::new(FormatProperties::AudioInterleave.as_raw(), Value::Int(4)),
        ])
        .unwrap();
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: 4,
                reverse_bits: true,
            })
        );
    }

    #[test]
    fn dsd_format_defaults_to_planar_msb_when_properties_are_absent() {
        let bytes = dsd_pod(Vec::new());
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: 1,
                reverse_bits: false,
            })
        );
    }

    #[test]
    fn zero_interleave_is_treated_as_planar() {
        let bytes = dsd_pod(vec![Property::new(
            FormatProperties::AudioInterleave.as_raw(),
            Value::Int(0),
        )]);
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: 1,
                reverse_bits: false,
            })
        );
    }

    #[test]
    fn choice_wrapped_interleave_is_unwrapped() {
        let bytes = dsd_pod(vec![Property::new(
            FormatProperties::AudioInterleave.as_raw(),
            choice_int(2),
        )]);
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: 2,
                reverse_bits: false,
            })
        );
    }

    #[test]
    fn negative_and_oversized_interleave_are_rejected() {
        for invalid in [-1, MAX_INTERLEAVE + 1] {
            let bytes = dsd_pod(vec![Property::new(
                FormatProperties::AudioInterleave.as_raw(),
                Value::Int(invalid),
            )]);
            let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
            let error = parse_dsd_format(pod).unwrap_err();
            assert!(
                error.contains(&invalid.to_string()),
                "unexpected error for interleave {invalid}: {error}"
            );
        }

        let bytes = dsd_pod(vec![Property::new(
            FormatProperties::AudioInterleave.as_raw(),
            Value::Int(MAX_INTERLEAVE),
        )]);
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(
            parse_dsd_format(pod).unwrap(),
            Some(Negotiation {
                interleave: MAX_INTERLEAVE as usize,
                reverse_bits: false,
            })
        );
    }

    #[test]
    fn pcm_format_is_not_mistaken_for_dsd() {
        let mut info = pw::spa::param::audio::AudioInfoRaw::new();
        info.set_format(pw::spa::param::audio::AudioFormat::F32LE);
        info.set_rate(44_100);
        info.set_channels(2);
        let bytes = serialize_format(info.into()).unwrap();
        let pod = pw::spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(parse_dsd_format(pod).unwrap(), None);
    }

    fn process_state(depth: usize) -> (ProcessState, SyncSender<DsdChunk>, Receiver<Vec<u8>>) {
        let (packet_tx, rx) = sync_channel(depth);
        let (recycle, recycle_rx) = sync_channel(depth);
        let state = ProcessState {
            rx,
            recycle,
            control: Arc::new(OutputControl::new()),
            shared: Arc::new(Shared {
                negotiation: Mutex::new(None),
                failed: AtomicBool::new(false),
                streaming: AtomicBool::new(true),
                paused: AtomicBool::new(false),
            }),
            negotiation: Negotiation {
                interleave: 1,
                reverse_bits: false,
            },
            channels: 2,
            current: Vec::new(),
            current_offset: 0,
            current_generation: 0,
            carry: [0; MAX_GROUP],
            carry_len: 0,
            spare: None,
        };
        (state, packet_tx, recycle_rx)
    }

    #[test]
    fn fill_group_consumes_packets_in_groups_and_recycles_buffers() {
        let (mut state, tx, recycle_rx) = process_state(4);
        tx.send(DsdChunk {
            generation: 3,
            packet: vec![1, 2, 3],
        })
        .unwrap();
        tx.send(DsdChunk {
            generation: 3,
            packet: vec![4, 5],
        })
        .unwrap();

        state.fill_group(3);
        assert_eq!(state.carry_len, 2);
        assert_eq!(&state.carry[..2], &[1, 2]);
        assert_eq!(state.current_offset, 2);
        assert!(recycle_rx.try_recv().is_err());

        state.carry_len = 0;
        state.fill_group(3);
        assert_eq!(&state.carry[..2], &[3, 4]);
        assert_eq!(state.carry_len, 2);
        assert_eq!(state.current_offset, 1);
        assert_eq!(recycle_rx.try_recv().unwrap(), vec![1, 2, 3]);

        state.carry_len = 0;
        state.fill_group(3);
        assert_eq!(&state.carry[..1], &[5]);
        assert_eq!(state.carry_len, 1);
        assert_eq!(state.current_offset, 0);
        assert_eq!(state.current.capacity(), 0);
        assert_eq!(recycle_rx.try_recv().unwrap(), vec![4, 5]);
        assert!(state.spare.is_none());
    }

    #[test]
    fn stale_generation_packets_are_recycled_without_entering_carry() {
        let (mut state, tx, recycle_rx) = process_state(4);
        state.carry_len = 0;
        let stale = vec![9, 9];
        let buffer = stale.as_ptr();
        tx.send(DsdChunk {
            generation: 1,
            packet: stale,
        })
        .unwrap();

        state.fill_group(3);
        assert_eq!(state.carry_len, 0);
        assert_eq!(state.current_offset, 0);
        let recycled = recycle_rx.try_recv().unwrap();
        assert_eq!(recycled, vec![9, 9]);
        assert_eq!(recycled.as_ptr(), buffer);
    }

    #[test]
    fn full_recycle_channel_holds_rejected_buffer_in_spare() {
        let (mut state, _tx, recycle_rx) = process_state(1);
        state.recycle_buffer(vec![1, 2]);
        state.recycle_buffer(vec![3, 4]);
        assert!(state.spare.is_some());
        assert_eq!(recycle_rx.try_recv().unwrap(), vec![1, 2]);

        state.flush_spare();
        assert!(state.spare.is_none());
        assert_eq!(recycle_rx.try_recv().unwrap(), vec![3, 4]);
    }

    fn shared() -> Shared {
        Shared {
            negotiation: Mutex::new(None),
            failed: AtomicBool::new(false),
            streaming: AtomicBool::new(true),
            paused: AtomicBool::new(false),
        }
    }

    #[test]
    fn queue_depth_holds_requested_buffer_time_for_every_dsd_rate() {
        let planar = |rate| DsdSourceFormat {
            rate,
            channels: 2,
            layout: ChannelDataLayout::Planar,
            bit_order: symphonia::core::codecs::audio::BitOrder::LsbFirst,
        };
        let dsd64 = queue_depth(
            500,
            planar(2_822_400).byte_rate(),
            2,
            nominal_packet_bytes(planar(2_822_400)),
        );
        let dsd128 = queue_depth(
            500,
            planar(5_644_800).byte_rate(),
            2,
            nominal_packet_bytes(planar(5_644_800)),
        );
        let dsd256 = queue_depth(
            500,
            planar(11_289_600).byte_rate(),
            2,
            nominal_packet_bytes(planar(11_289_600)),
        );
        let dsd512 = queue_depth(
            500,
            planar(22_579_200).byte_rate(),
            2,
            nominal_packet_bytes(planar(22_579_200)),
        );
        assert_eq!((dsd64, dsd128, dsd256, dsd512), (44, 87, 173, 345));
        assert!(
            dsd64 < dsd512,
            "higher DSD rates need more packets for the same time"
        );
    }

    #[test]
    fn queue_depth_clamps_and_defaults_zero_buffer_time() {
        assert_eq!(queue_depth(0, 352_800, 2, 8192), 44);
        assert_eq!(queue_depth(1, 352_800, 2, 8192), MIN_QUEUE_DEPTH);
        assert_eq!(queue_depth(60_000, 352_800, 2, 8192), MAX_QUEUE_DEPTH);
        assert_eq!(queue_depth(500, 3_528_000, 2, 64), MAX_QUEUE_DEPTH);
        // 64-channel DSD512 would need over 90 MB for 500 ms; the byte cap
        // limits the slot count instead of scaling memory with channels.
        assert_eq!(queue_depth(500, 2_822_400, 64, 4096 * 64), 64);
        assert_eq!(queue_depth(500, 352_800, 2, 0), MAX_QUEUE_DEPTH);
    }

    #[test]
    fn nominal_packet_bytes_matches_dsf_and_dff_layouts() {
        let dsf = DsdSourceFormat {
            rate: 5_644_800,
            channels: 2,
            layout: ChannelDataLayout::Planar,
            bit_order: symphonia::core::codecs::audio::BitOrder::LsbFirst,
        };
        let dff = DsdSourceFormat {
            layout: ChannelDataLayout::Interleaved,
            ..dsf
        };
        assert_eq!(nominal_packet_bytes(dsf), 8192);
        assert_eq!(nominal_packet_bytes(dff), 4096);
    }

    #[test]
    fn rejection_cache_expires_and_distinguishes_targets() {
        let mut cache = RejectionCache::default();
        let key = RejectionKey {
            target: Some(PipeWireTarget::Name("dac".into())),
            node_name: "rmpd".into(),
            rate: 2_822_400,
            channels: 2,
        };
        let other = RejectionKey {
            target: Some(PipeWireTarget::Name("other-dac".into())),
            ..key.clone()
        };
        let start = Instant::now();
        cache.record(key.clone(), start);
        assert!(cache.is_rejected(&key, start + Duration::from_secs(1)));
        assert!(!cache.is_rejected(&other, start + Duration::from_secs(1)));
        assert!(!cache.is_rejected(&key, start + REJECTION_TTL));

        // Node name, rate, and channel count are part of the key, so a new
        // format or renamed output retries negotiation instead of inheriting
        // another configuration's rejection.
        for changed in [
            RejectionKey {
                node_name: "other".into(),
                ..key.clone()
            },
            RejectionKey {
                rate: 5_644_800,
                ..key.clone()
            },
            RejectionKey {
                channels: 8,
                ..key.clone()
            },
        ] {
            assert!(!cache.is_rejected(&changed, start), "{changed:?}");
        }

        // Recording the same key again extends its lifetime from the new time.
        cache.record(key.clone(), start + Duration::from_secs(300));
        assert!(cache.is_rejected(&key, start + REJECTION_TTL));
        assert!(!cache.is_rejected(&key, start + Duration::from_secs(300) + REJECTION_TTL));
    }

    #[test]
    fn write_reports_stale_packets_as_not_queued_and_recycles_bytes() {
        let (mut output, rx) = started_output();
        let control = output.control.clone();
        control.flush();
        let bytes = vec![0x55; 8];
        let ptr = bytes.as_ptr();
        let outcome = output.write(bytes, 0).unwrap();
        assert!(!outcome.queued, "an older generation must not be counted");
        assert_eq!(outcome.recycle.as_ptr(), ptr);
        assert_eq!(outcome.recycle.len(), 8);
        assert!(rx.try_recv().is_err(), "the stale packet was not queued");
        assert!(output.spare.capacity() >= 8);
    }

    #[test]
    fn write_reports_queued_packets_and_clears_the_returned_buffer() {
        let (mut output, rx) = started_output();
        // Stereo planar LSB-first: L=[0x01, 0x02], R=[0x80, 0x40]. The queued
        // packet must already be interleaved MSB-first.
        let bytes = vec![0x01, 0x02, 0x80, 0x40];
        let outcome = output.write(bytes, output.control.generation()).unwrap();
        assert!(outcome.queued);
        assert!(outcome.recycle.is_empty());
        let chunk = rx.try_recv().unwrap();
        assert_eq!(chunk.generation, output.control.generation());
        assert_eq!(chunk.packet, vec![0x80, 0x01, 0x40, 0x02]);
    }

    fn started_output() -> (PipeWireDsdOutput, Receiver<DsdChunk>) {
        let mut output = PipeWireDsdOutput::new(
            format(),
            500,
            Arc::new(OutputControl::new()),
            None,
            "test".into(),
        )
        .unwrap();
        let (tx, rx) = sync_channel(4);
        output.sender = Some(tx);
        output.recycle = Some(sync_channel(4).1);
        (output, rx)
    }

    #[test]
    fn paused_queue_time_does_not_count_toward_stall() {
        let (tx, _rx) = sync_channel::<DsdChunk>(1);
        let sender = tx.clone();
        tx.try_send(DsdChunk {
            generation: 0,
            packet: vec![0; 4],
        })
        .unwrap();
        let control = Arc::new(OutputControl::new());
        let shared = Arc::new(shared());
        shared.paused.store(true, Ordering::Release);
        let thread_control = control.clone();
        let thread_shared = shared.clone();
        let handle = std::thread::spawn(move || {
            queue_packet(
                &sender,
                DsdChunk {
                    generation: 0,
                    packet: vec![1; 4],
                },
                &thread_control,
                &thread_shared,
                Duration::from_millis(40),
            )
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !handle.is_finished(),
            "paused wait must not count toward the stall timeout"
        );
        shared.paused.store(false, Ordering::Release);
        let outcome = handle.join().unwrap();
        assert!(matches!(outcome, QueueOutcome::Failed(_, _)));
    }

    #[test]
    fn queue_packet_reports_stale_when_flushed_while_waiting() {
        let (tx, _rx) = sync_channel::<DsdChunk>(1);
        tx.try_send(DsdChunk {
            generation: 0,
            packet: vec![0; 4],
        })
        .unwrap();
        let control = Arc::new(OutputControl::new());
        let shared = Arc::new(shared());
        let thread_control = control.clone();
        let thread_shared = shared.clone();
        let handle = std::thread::spawn(move || {
            queue_packet(
                &tx,
                DsdChunk {
                    generation: 0,
                    packet: vec![7; 4],
                },
                &thread_control,
                &thread_shared,
                Duration::from_secs(5),
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        control.flush();
        match handle.join().unwrap() {
            QueueOutcome::Stale(chunk) => {
                assert_eq!(chunk.generation, 0);
                assert_eq!(chunk.packet, vec![7; 4]);
            }
            _ => panic!("a flushed generation must surface the chunk as stale"),
        }
    }

    #[test]
    fn queue_packet_reports_stream_failure_and_disconnect() {
        let (tx, rx) = sync_channel::<DsdChunk>(1);
        let control = OutputControl::new();
        let failed = shared();
        failed.failed.store(true, Ordering::Release);
        assert!(matches!(
            queue_packet(
                &tx,
                DsdChunk {
                    generation: 0,
                    packet: vec![1; 4],
                },
                &control,
                &failed,
                Duration::from_secs(5),
            ),
            QueueOutcome::Failed(_, _)
        ));

        drop(rx);
        let healthy = shared();
        assert!(matches!(
            queue_packet(
                &tx,
                DsdChunk {
                    generation: 0,
                    packet: vec![2; 4],
                },
                &control,
                &healthy,
                Duration::from_secs(5),
            ),
            QueueOutcome::Failed(_, _)
        ));
    }

    #[test]
    fn pause_and_resume_toggle_the_shared_pause_flag() {
        let mut output = started_output().0;
        output.pause().unwrap();
        assert!(output.shared.paused.load(Ordering::Acquire));
        output.resume().unwrap();
        assert!(!output.shared.paused.load(Ordering::Acquire));
        output.pause().unwrap();
        output.stop().unwrap();
        assert!(
            !output.shared.paused.load(Ordering::Acquire),
            "stop must clear the pause hold for the next stream"
        );
    }
}
