// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Opens the upcoming remote song on its own thread, so a slow server cannot
//! hold up the song that is still playing.

use playcore::SymphoniaDecoder;
use rmpd_core::playback::PlaybackSong;
use rmpd_core::song::Song;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use tracing::warn;

/// A remote song being opened. Dropping it does not wait: the thread ends once
/// its open succeeds, fails or is stopped.
pub(crate) struct RemoteOpen {
    song: Arc<Song>,
    result: mpsc::Receiver<Option<SymphoniaDecoder>>,
    /// The outcome, once it has been received.
    done: Option<Option<SymphoniaDecoder>>,
}

impl RemoteOpen {
    /// Whether opening `next` can wait on a server.
    pub(crate) fn is_remote(next: &PlaybackSong) -> bool {
        rmpd_stream::is_input_uri(next.resolved_path.as_str())
    }

    /// Start opening `next`. Raising `stop` abandons it.
    pub(crate) fn start(next: &PlaybackSong, stop: &Arc<AtomicBool>) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let path = next.resolved_path.clone();
        let stop = Arc::clone(stop);
        // Without a thread the sender is dropped, which reads as a failed open.
        if let Err(e) = std::thread::Builder::new()
            .name("rmpd-next-open".to_owned())
            .spawn(move || {
                let opened = crate::decoder::open_cancellable(path.as_std_path(), &stop)
                    .inspect_err(|e| warn!("cannot open the next song: {e}"))
                    .ok();
                let _ = tx.send(opened);
            })
        {
            warn!("cannot start a thread to open the next song: {e}");
        }
        Self {
            song: Arc::clone(&next.song),
            result,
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

    /// The decoder, or `None` when the song could not be opened.
    pub(crate) fn wait(self) -> Option<SymphoniaDecoder> {
        self.done
            .unwrap_or_else(|| self.result.recv().ok().flatten())
    }
}
