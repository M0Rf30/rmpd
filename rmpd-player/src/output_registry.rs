// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! MPD-faithful audio output registry.
//!
//! Maps an `OutputConfig.output_type` string to a factory function that
//! constructs the appropriate `AudioOutput` backend.

use crate::audio_output::AudioOutput;
use crate::fifo_output::FifoOutput;
use crate::httpd_output::HttpdOutput;
use crate::null_output::NullOutput;
use crate::output::CpalOutput;
use crate::pipe_output::PipeOutput;
use crate::recorder_output::RecorderOutput;
use crate::shout_output::ShoutOutput;
use playcore::control::OutputControl;
use rmpd_core::config::{OutputConfig, ResamplerQuality};
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::AudioFormat;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Everything an output factory may need to build its backend.
pub struct OutputParams<'a> {
    pub format: AudioFormat,
    pub quality: ResamplerQuality,
    pub cfg: &'a OutputConfig,
    pub buffer_time_ms: u32,
    /// Device-native rate to open the stream at when the decoded rate is resampled to it
    /// (DSD-to-PCM); `None` opens at the decoded rate.
    pub dsd_target_rate: Option<u32>,
    /// The engine-shared control block the real-time callback reads.
    pub control: Arc<OutputControl>,
    /// The engine's stop flag (skip draining queued audio on a deliberate stop).
    pub stop_flag: Arc<AtomicBool>,
}

pub type OutputFactory = fn(&OutputParams) -> Result<Box<dyn AudioOutput>>;

fn cpal_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let mut out = match p.dsd_target_rate {
        Some(rate) => CpalOutput::with_target_rate(
            p.format,
            p.quality,
            p.buffer_time_ms,
            rate,
            Arc::clone(&p.control),
        )?,
        None => CpalOutput::new(
            p.format,
            p.quality,
            p.buffer_time_ms,
            Arc::clone(&p.control),
        )?,
    };
    out.set_stop_flag(Arc::clone(&p.stop_flag));
    Ok(Box::new(out))
}

/// PipeWire owns the graph rate: the stream opens at the decoded rate and the server
/// follows/resamples, so `dsd_target_rate` is intentionally ignored.
#[cfg(all(feature = "pipewire", target_os = "linux"))]
fn pipewire_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let mut out = crate::pipewire_output::PipeWireOutput::new(
        p.format,
        p.cfg,
        p.buffer_time_ms,
        Arc::clone(&p.control),
    )?;
    out.set_stop_flag(Arc::clone(&p.stop_flag));
    Ok(Box::new(out))
}

#[cfg(feature = "jack")]
fn jack_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let mut out = CpalOutput::new_jack(p.format, p.buffer_time_ms, Arc::clone(&p.control))?;
    out.set_stop_flag(Arc::clone(&p.stop_flag));
    Ok(Box::new(out))
}

#[cfg(all(feature = "asio", target_os = "windows"))]
fn asio_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let mut out = CpalOutput::new_asio(p.format, p.buffer_time_ms, Arc::clone(&p.control))?;
    out.set_stop_flag(Arc::clone(&p.stop_flag));
    Ok(Box::new(out))
}

fn null_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    // MPD's null plugin: `sync` defaults to true, pacing playback in real
    // time via a Timer.
    let sync = p
        .cfg
        .setting_str("sync")
        .map(|v| !matches!(v.as_str(), "0" | "no" | "false"))
        .unwrap_or(true);
    Ok(Box::new(if sync {
        NullOutput::synced(p.format)
    } else {
        NullOutput::new()
    }))
}

fn fifo_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let path = p
        .cfg
        .setting_str("path")
        .or_else(|| p.cfg.setting_str("fifo_path"))
        .ok_or_else(|| {
            RmpdError::Player("fifo output requires a 'path' (or 'fifo_path') setting".into())
        })?;
    Ok(Box::new(FifoOutput::new(path, p.format)))
}

fn pipe_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let command = p
        .cfg
        .setting_str("command")
        .ok_or_else(|| RmpdError::Player("pipe output requires a 'command' setting".into()))?;
    Ok(Box::new(PipeOutput::new(command)))
}

fn recorder_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    let (format, cfg) = (p.format, p.cfg);
    let path = cfg
        .setting_str("path")
        .ok_or_else(|| RmpdError::Player("recorder output requires a 'path' setting".into()))?;
    match cfg.setting_str("encoder") {
        // Default: the built-in WAV writer (header sizes patched on stop).
        None => Ok(Box::new(RecorderOutput::new(path, format))),
        Some(name) if name.eq_ignore_ascii_case("wav") => {
            Ok(Box::new(RecorderOutput::new(path, format)))
        }
        Some(name) => {
            let encoder = crate::encoder::create_encoder(&name, format, cfg)?;
            Ok(Box::new(RecorderOutput::with_encoder(
                path, format, encoder,
            )))
        }
    }
}

fn httpd_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(HttpdOutput::try_new(p.format, p.cfg)?))
}

fn shout_factory(p: &OutputParams) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(ShoutOutput::try_new(p.format, p.cfg)?))
}

/// Every compiled-in output type by its `[[output]] type =` name (`rmpd deps` lists these).
pub static OUTPUT_PLUGINS: &[(&str, OutputFactory)] = &[
    ("cpal", cpal_factory),
    ("default", cpal_factory),
    // MPD's name for the same path: cpal plays through ALSA on Linux, on the output's
    // `device` when one is set.
    ("alsa", cpal_factory),
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    ("pipewire", pipewire_factory),
    ("null", null_factory),
    ("fifo", fifo_factory),
    ("pipe", pipe_factory),
    ("recorder", recorder_factory),
    #[cfg(feature = "jack")]
    ("jack", jack_factory),
    #[cfg(all(feature = "asio", target_os = "windows"))]
    ("asio", asio_factory),
    ("httpd", httpd_factory),
    ("shout", shout_factory),
];

pub fn create_output(
    format: AudioFormat,
    quality: ResamplerQuality,
    cfg: &OutputConfig,
    buffer_time_ms: u32,
    dsd_target_rate: Option<u32>,
    control: Arc<OutputControl>,
    stop_flag: Arc<AtomicBool>,
) -> Result<Box<dyn AudioOutput>> {
    let type_lower = cfg.output_type.to_lowercase();
    // When the native PipeWire backend isn't compiled in, route a
    // `type = "pipewire"` output through the default cpal device so the config
    // still plays.
    #[cfg(not(all(feature = "pipewire", target_os = "linux")))]
    let type_lower = if type_lower == "pipewire" {
        tracing::debug!(
            "pipewire feature not built; routing output \"{}\" via the default cpal device",
            cfg.name
        );
        "default".to_owned()
    } else {
        type_lower
    };
    let params = OutputParams {
        format,
        quality,
        cfg,
        buffer_time_ms,
        dsd_target_rate,
        control,
        stop_flag,
    };
    OUTPUT_PLUGINS
        .iter()
        .find(|(name, _)| *name == type_lower)
        .map(|(_, factory)| factory(&params))
        .unwrap_or_else(|| {
            Err(RmpdError::Player(format!(
                "unknown audio output type: {}",
                cfg.output_type
            )))
        })
}
