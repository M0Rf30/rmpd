// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pipe (external-command) audio output — writes raw s16le PCM to stdin.

use crate::audio_output::{AudioOutput, PauseState};
use playcore::convert;
use rmpd_core::error::{Result, RmpdError};
use std::io::{BufWriter, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long `stop` waits for the command to exit after its stdin is closed.
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Wait up to `timeout` for `child` to exit, then kill it: a command that
/// ignores EOF on stdin must not hang `stop` (and with it the whole player).
fn wait_or_kill(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    warn!("pipe command did not exit after stdin closed; killing it");
    let _ = child.kill();
    let _ = child.wait();
}

pub struct PipeOutput {
    command: String,
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    pause_state: PauseState,
    conversion_buf: Vec<u8>,
}

impl PipeOutput {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            child: None,
            stdin: None,
            pause_state: PauseState::new(),
            conversion_buf: Vec::new(),
        }
    }
}

impl AudioOutput for PipeOutput {
    fn start(&mut self) -> Result<()> {
        let parts: Vec<&str> = self.command.split_whitespace().collect();
        if parts.is_empty() {
            return Err(RmpdError::Player("empty pipe command".to_owned()));
        }
        let mut child = Command::new(parts[0])
            .args(&parts[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RmpdError::Player(format!("cannot spawn '{}': {e}", self.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RmpdError::Player("pipe has no stdin".to_owned()))?;
        self.stdin = Some(BufWriter::new(stdin));
        self.child = Some(child);
        self.pause_state.set_paused(false);
        info!("pipe output started: {}", self.command);
        Ok(())
    }

    fn write(&mut self, samples: &[f32], _generation: u64) -> Result<()> {
        if self.is_paused() {
            return Ok(());
        }
        if let Some(w) = &mut self.stdin {
            convert::samples_to_s16le_into(samples, &mut self.conversion_buf);
            w.write_all(&self.conversion_buf)
                .map_err(|e| RmpdError::Player(format!("pipe write error: {e}")))?;
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        drop(self.stdin.take());
        if let Some(mut c) = self.child.take() {
            wait_or_kill(&mut c, CHILD_EXIT_TIMEOUT);
        }
        info!("pipe output stopped");
        Ok(())
    }

    fn pause_state(&self) -> &PauseState {
        &self.pause_state
    }
    fn pause_state_mut(&mut self) -> &mut PauseState {
        &mut self.pause_state
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A command that ignores stdin EOF is killed after the timeout instead of
    /// hanging `stop` forever.
    #[test]
    fn stop_kills_a_command_that_ignores_eof() {
        let mut out = PipeOutput::new("sleep 30");
        out.start().unwrap();
        let started = Instant::now();
        // Shorten the wait through the same helper `stop` uses.
        drop(out.stdin.take());
        let mut child = out.child.take().unwrap();
        wait_or_kill(&mut child, Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(child.try_wait().unwrap().is_some(), "child must be reaped");
    }
}
