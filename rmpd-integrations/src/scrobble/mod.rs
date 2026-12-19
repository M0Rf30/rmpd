// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared scrobbling machinery: the [`tracker::ListenTracker`] state machine,
//! the persistent offline [`queue::ListenQueue`], and [`run_scrobbler`], the
//! event loop that wires a [`ScrobbleBackend`] (ListenBrainz, Last.fm, ...)
//! to the player.

pub mod queue;
pub mod tracker;

use async_trait::async_trait;
use queue::{Backoff, DEFAULT_MAX_QUEUE, ListenQueue};
use rmpd_core::config::IntegrationConfig;
use rmpd_core::event::Event;
use rmpd_plugin::PluginError;
use rmpd_plugin::integration::{IntegrationContext, ShutdownSignal};
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tracker::{Action, Listen, ListenTracker, TrackMeta, TrackerSettings};

/// Setting keys common to every scrobbler.
pub const COMMON_SETTINGS: &[&str] = &["scrobble_streams", "max_queue"];

/// Timeout for each HTTP request to a scrobbling service.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Pause between single-listen submissions while isolating a rejected listen.
const ISOLATION_PACE: Duration = Duration::from_millis(100);
/// Consecutive permanent rejections after which a flush gives up and backs off.
const MAX_CONSECUTIVE_REJECTS: u32 = 8;

/// Why a submission failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    /// Retry later (network error, rate limit, server error, bad credentials
    /// that the user may still fix). The listens stay queued.
    Transient(String),
    /// The service rejected the payload for good; the listens are dropped.
    Permanent(String),
    /// The service refused the credentials. Retrying cannot succeed until the
    /// configuration is fixed, so the scrobbler stops submitting; the listens
    /// stay queued for the next run.
    Auth(String),
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubmitError::Transient(m) => write!(f, "temporary failure: {m}"),
            SubmitError::Permanent(m) => write!(f, "rejected: {m}"),
            SubmitError::Auth(m) => write!(f, "credentials refused: {m}"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// A scrobbling service. Error messages MUST NOT contain credentials.
#[async_trait]
pub trait ScrobbleBackend: Send + Sync + 'static {
    /// Largest number of listens accepted in one `submit` call.
    fn max_batch(&self) -> usize;
    /// Best-effort "now playing" update (never retried).
    async fn now_playing(&self, meta: &TrackMeta) -> Result<(), SubmitError>;
    /// Submit listens, oldest first.
    async fn submit(&self, listens: &[Listen]) -> Result<(), SubmitError>;
}

/// Options shared by all scrobblers.
#[derive(Debug, Clone, Copy)]
pub struct ScrobbleSettings {
    pub scrobble_streams: bool,
    pub max_queue: usize,
}

impl ScrobbleSettings {
    /// Parse `scrobble_streams` (default false) and `max_queue`
    /// (default 10000) from an `[[integration]]` block.
    pub fn from_config(cfg: &IntegrationConfig) -> Result<Self, PluginError> {
        let max_queue = match cfg.setting_str("max_queue") {
            None => DEFAULT_MAX_QUEUE,
            Some(s) => s
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| PluginError::Config(format!("invalid max_queue: {s}")))?,
        };
        Ok(Self {
            scrobble_streams: setting_bool(cfg, "scrobble_streams", false)?,
            max_queue,
        })
    }
}

/// Read a boolean setting (accepts TOML booleans and `true/false/yes/no/on/off/1/0`).
pub fn setting_bool(
    cfg: &IntegrationConfig,
    key: &str,
    default: bool,
) -> Result<bool, PluginError> {
    match cfg.setting_str(key) {
        None => Ok(default),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => Err(PluginError::Config(format!("{key} must be a boolean"))),
        },
    }
}

/// Build the shared HTTP client used by the scrobblers.
pub fn http_client() -> Result<reqwest::Client, PluginError> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("rmpd/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| PluginError::Runtime(format!("cannot build HTTP client: {}", e.without_url())))
}

/// Map a `reqwest` transport error to a transient [`SubmitError`] (URL
/// stripped so nothing sensitive can leak into logs).
pub fn transport_error(e: reqwest::Error) -> SubmitError {
    SubmitError::Transient(e.without_url().to_string())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Queue an action for the worker without blocking the event loop.
fn dispatch(tx: &mpsc::Sender<Action>, name: &str, actions: Vec<Action>) {
    for a in actions {
        if let Err(e) = tx.try_send(a) {
            tracing::warn!(%name, "scrobbler busy, dropping update: {e}");
        }
    }
}

/// Drive `backend` from the player until shutdown: track listens, send
/// now-playing, and submit completed listens through the offline queue.
pub async fn run_scrobbler<B: ScrobbleBackend>(
    name: String,
    backend: B,
    settings: ScrobbleSettings,
    ctx: IntegrationContext,
) -> Result<(), PluginError> {
    let IntegrationContext {
        mut events,
        player,
        state_dir,
        mut shutdown,
    } = ctx;
    let queue = ListenQueue::load(state_dir.join("queue.jsonl"), settings.max_queue);
    if !queue.is_empty() {
        tracing::info!(%name, pending = queue.len(), "resuming scrobble queue");
    }
    let (tx, rx) = mpsc::channel::<Action>(256);

    let worker = worker(name.clone(), backend, queue, rx, shutdown.clone());

    let front = async move {
        let mut tracker = ListenTracker::new(TrackerSettings {
            scrobble_streams: settings.scrobble_streams,
        });
        let snap = player.status().await;
        dispatch(
            &tx,
            &name,
            tracker.resync(snap.state, snap.song.as_deref(), Instant::now(), unix_now()),
        );
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let actions = tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => tracker.tick(Instant::now()),
                ev = events.recv() => match ev {
                    Ok(ev) => handle_event(&mut tracker, ev),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::debug!(%name, skipped = n, "event stream lagged, resyncing");
                        let snap = player.status().await;
                        tracker.resync(snap.state, snap.song.as_deref(), Instant::now(), unix_now())
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            dispatch(&tx, &name, actions);
        }
        // Dropping `tx` lets the worker drain and finish.
    };

    tokio::join!(front, worker);
    Ok(())
}

fn handle_event(tracker: &mut ListenTracker, ev: Event) -> Vec<Action> {
    let now = Instant::now();
    match ev {
        Event::SongChanged(song) => tracker.song_changed(song.as_ref(), now, unix_now()),
        Event::PlayerStateChanged(state) => tracker.state_changed(state, now),
        Event::PositionChanged(pos) => tracker.position(pos, now),
        // `AdvancedToNext` is followed by `SongChanged` for the new song.
        Event::SongFinished | Event::AdvancedToNext => {
            tracker.track_finished();
            Vec::new()
        }
        Event::StreamTitleChanged(title) => tracker.stream_title(title.as_deref(), now, unix_now()),
        _ => Vec::new(),
    }
}

/// What the worker does after a [`flush`].
#[derive(Debug, PartialEq, Eq)]
enum Flush {
    /// Nothing left to send (or the flush was stopped by shutdown).
    Done,
    /// Try again after this delay.
    Retry(Duration),
    /// The service refused the credentials: stop submitting until restart.
    AuthFailed,
}

/// Submit queued listens until the queue is empty, reporting whether and when
/// to try again.
///
/// With `stop` set, the flush returns after the batch in flight once shutdown
/// was requested; the remaining listens stay queued for the final bounded
/// drain (or the next run).
async fn flush<B: ScrobbleBackend>(
    name: &str,
    backend: &B,
    queue: &mut ListenQueue,
    backoff: &mut Backoff,
    stop: Option<&ShutdownSignal>,
) -> Flush {
    let max_batch = backend.max_batch().max(1);
    let mut batch_size = max_batch;
    let mut rejects = 0u32;
    while !queue.is_empty() {
        if stop.is_some_and(ShutdownSignal::is_shutdown) {
            return Flush::Done;
        }
        if batch_size < max_batch {
            // Isolating a bad listen: keep the request rate low.
            tokio::time::sleep(ISOLATION_PACE).await;
        }
        let batch = queue.peek_batch(batch_size);
        match backend.submit(&batch).await {
            Ok(()) => {
                tracing::debug!(%name, count = batch.len(), "scrobbled");
                queue.drop_front(batch.len());
                backoff.reset();
                rejects = 0;
            }
            Err(SubmitError::Transient(msg)) => {
                let delay = backoff.next_delay();
                tracing::warn!(
                    %name,
                    pending = queue.len(),
                    retry_in = ?delay,
                    "scrobble submission failed: {msg}"
                );
                return Flush::Retry(delay);
            }
            Err(SubmitError::Auth(msg)) => {
                tracing::error!(
                    %name,
                    pending = queue.len(),
                    "scrobbling disabled until restart, credentials refused: {msg}"
                );
                return Flush::AuthFailed;
            }
            Err(SubmitError::Permanent(msg)) => {
                tracing::warn!(%name, count = batch.len(), "scrobble rejected, dropping: {msg}");
                rejects += 1;
                if batch.len() > 1 {
                    // Isolate the offending listen.
                    batch_size = 1;
                } else {
                    queue.drop_front(1);
                    // The bad listen is gone; resume full batches.
                    batch_size = max_batch;
                }
                if rejects >= MAX_CONSECUTIVE_REJECTS && !queue.is_empty() {
                    // The service rejects everything: stop hammering it.
                    return Flush::Retry(backoff.next_delay());
                }
            }
        }
    }
    Flush::Done
}

async fn worker<B: ScrobbleBackend>(
    name: String,
    backend: B,
    mut queue: ListenQueue,
    mut rx: mpsc::Receiver<Action>,
    shutdown: ShutdownSignal,
) {
    let mut backoff = Backoff::new();
    // Set once the service refused the credentials: no further requests.
    let mut auth_failed = false;
    let mut retry_at: Option<tokio::time::Instant> =
        (!queue.is_empty()).then(tokio::time::Instant::now);
    loop {
        let deadline = retry_at;
        let wait = async move {
            match deadline {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            msg = rx.recv() => match msg {
                None => {
                    // Shutting down: one last bounded attempt to drain.
                    if !queue.is_empty() && !auth_failed {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            flush(&name, &backend, &mut queue, &mut backoff, None),
                        )
                        .await;
                    }
                    return;
                }
                Some(Action::NowPlaying(meta)) => {
                    // Skip while backing off: the service is unreachable.
                    if retry_at.is_none()
                        && !auth_failed
                        && let Err(e) = backend.now_playing(&meta).await
                    {
                        tracing::debug!(%name, "now-playing update failed: {e}");
                    }
                }
                Some(Action::Listen(listen)) => {
                    tracing::debug!(%name, artist = %listen.meta.artist, title = %listen.meta.title, "listen due");
                    queue.push(listen);
                    if retry_at.is_none() && !auth_failed {
                        retry_at = Some(tokio::time::Instant::now());
                    }
                }
            },
            () = wait => {
                retry_at = match flush(&name, &backend, &mut queue, &mut backoff, Some(&shutdown)).await {
                    Flush::Done => None,
                    Flush::Retry(d) => Some(tokio::time::Instant::now() + d),
                    Flush::AuthFailed => {
                        auth_failed = true;
                        None
                    }
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        fail_first: AtomicUsize,
        reject_title: Option<&'static str>,
        sent: Mutex<Vec<String>>,
        batches: Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl ScrobbleBackend for Fake {
        fn max_batch(&self) -> usize {
            3
        }
        async fn now_playing(&self, _meta: &TrackMeta) -> Result<(), SubmitError> {
            Ok(())
        }
        async fn submit(&self, listens: &[Listen]) -> Result<(), SubmitError> {
            if self.fail_first.load(Ordering::SeqCst) > 0 {
                self.fail_first.fetch_sub(1, Ordering::SeqCst);
                return Err(SubmitError::Transient("down".to_owned()));
            }
            self.batches.lock().expect("lock").push(listens.len());
            if let Some(bad) = self.reject_title
                && listens.iter().any(|l| l.meta.title == bad)
            {
                return Err(SubmitError::Permanent("bad".to_owned()));
            }
            let mut sent = self.sent.lock().expect("lock");
            sent.extend(listens.iter().map(|l| l.meta.title.clone()));
            Ok(())
        }
    }

    fn listen(t: &str) -> Listen {
        Listen {
            meta: TrackMeta {
                artist: "A".to_owned(),
                title: t.to_owned(),
                ..TrackMeta::default()
            },
            listened_at: 1,
        }
    }

    #[tokio::test]
    async fn flush_retries_then_drains_in_batches() {
        let fake = Fake {
            fail_first: AtomicUsize::new(1),
            reject_title: None,
            sent: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        let mut q = ListenQueue::in_memory(10);
        for t in ["1", "2", "3", "4", "5"] {
            q.push(listen(t));
        }
        let mut b = Backoff::new();
        let delay = flush("t", &fake, &mut q, &mut b, None).await;
        assert_eq!(delay, Flush::Retry(Duration::from_secs(30)));
        assert_eq!(q.len(), 5, "nothing lost on transient failure");
        assert_eq!(flush("t", &fake, &mut q, &mut b, None).await, Flush::Done);
        assert!(q.is_empty());
        assert_eq!(*fake.sent.lock().expect("lock"), ["1", "2", "3", "4", "5"]);
    }

    #[tokio::test]
    async fn permanent_failure_isolates_bad_listen() {
        let fake = Fake {
            fail_first: AtomicUsize::new(0),
            reject_title: Some("2"),
            sent: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        let mut q = ListenQueue::in_memory(10);
        for t in ["1", "2", "3"] {
            q.push(listen(t));
        }
        let mut b = Backoff::new();
        assert_eq!(flush("t", &fake, &mut q, &mut b, None).await, Flush::Done);
        assert!(q.is_empty());
        assert_eq!(*fake.sent.lock().expect("lock"), ["1", "3"]);
    }

    #[tokio::test]
    async fn full_batches_resume_after_bad_listen_dropped() {
        let fake = Fake {
            fail_first: AtomicUsize::new(0),
            reject_title: Some("2"),
            sent: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        let mut q = ListenQueue::in_memory(20);
        for t in ["1", "2", "3", "4", "5", "6", "7"] {
            q.push(listen(t));
        }
        let mut b = Backoff::new();
        assert_eq!(flush("t", &fake, &mut q, &mut b, None).await, Flush::Done);
        assert_eq!(
            *fake.sent.lock().expect("lock"),
            ["1", "3", "4", "5", "6", "7"]
        );
        // 3-batch rejected, singles "1" and "2" (rejected), then back to
        // batches of 3 for the rest.
        assert_eq!(*fake.batches.lock().expect("lock"), [3, 1, 1, 3, 2]);
    }

    #[tokio::test]
    async fn auth_failure_halts_without_losing_listens() {
        struct Denied(Mutex<usize>);
        #[async_trait]
        impl ScrobbleBackend for Denied {
            fn max_batch(&self) -> usize {
                3
            }
            async fn now_playing(&self, _meta: &TrackMeta) -> Result<(), SubmitError> {
                Ok(())
            }
            async fn submit(&self, _listens: &[Listen]) -> Result<(), SubmitError> {
                *self.0.lock().expect("lock") += 1;
                Err(SubmitError::Auth("bad key".to_owned()))
            }
        }
        let backend = Denied(Mutex::new(0));
        let mut q = ListenQueue::in_memory(10);
        for t in ["1", "2", "3", "4"] {
            q.push(listen(t));
        }
        let mut b = Backoff::new();
        assert_eq!(
            flush("t", &backend, &mut q, &mut b, None).await,
            Flush::AuthFailed
        );
        assert_eq!(q.len(), 4, "queue is kept for after the config is fixed");
        assert_eq!(*backend.0.lock().expect("lock"), 1, "no retry loop");
    }

    #[tokio::test]
    async fn persistent_rejection_backs_off_instead_of_draining() {
        let fake = Fake {
            fail_first: AtomicUsize::new(0),
            reject_title: Some("x"),
            sent: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        let mut q = ListenQueue::in_memory(100);
        for _ in 0..60 {
            q.push(listen("x"));
        }
        let mut b = Backoff::new();
        let delay = flush("t", &fake, &mut q, &mut b, None).await;
        assert!(matches!(delay, Flush::Retry(_)));
        assert!(!q.is_empty(), "rest of the queue is kept for later");
        assert!(fake.batches.lock().expect("lock").len() <= 2 * MAX_CONSECUTIVE_REJECTS as usize);
    }

    #[tokio::test]
    async fn flush_stops_once_shutdown_requested() {
        use rmpd_plugin::integration::shutdown_channel;
        let fake = Fake {
            fail_first: AtomicUsize::new(0),
            reject_title: None,
            sent: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
        };
        let mut q = ListenQueue::in_memory(10);
        for t in ["1", "2", "3", "4"] {
            q.push(listen(t));
        }
        let (trigger, signal) = shutdown_channel();
        trigger.trigger();
        let mut b = Backoff::new();
        assert_eq!(
            flush("t", &fake, &mut q, &mut b, Some(&signal)).await,
            Flush::Done
        );
        assert_eq!(q.len(), 4, "queue is left for the final drain");
        assert!(fake.sent.lock().expect("lock").is_empty());
    }
}
