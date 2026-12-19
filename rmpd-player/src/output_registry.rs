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

pub type OutputFactory =
    fn(AudioFormat, ResamplerQuality, &OutputConfig) -> Result<Box<dyn AudioOutput>>;

// cpal_factory is kept for the OutputPlugins table but is not used by
// create_output (which routes cpal directly to carry buffer_time_ms and the
// shared OutputControl). It builds a standalone control block since callers
// reaching it through the table have no engine-shared one to pass in.
fn cpal_factory(
    format: AudioFormat,
    quality: ResamplerQuality,
    _cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(CpalOutput::new(
        format,
        quality,
        500,
        Arc::new(OutputControl::new()),
    )?))
}

fn null_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    // MPD's null plugin: `sync` defaults to true, pacing playback in real
    // time via a Timer.
    let sync = cfg
        .setting_str("sync")
        .map(|v| !matches!(v.as_str(), "0" | "no" | "false"))
        .unwrap_or(true);
    Ok(Box::new(if sync {
        NullOutput::synced(format)
    } else {
        NullOutput::new()
    }))
}

fn fifo_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    let path = cfg
        .setting_str("path")
        .or_else(|| cfg.setting_str("fifo_path"))
        .ok_or_else(|| {
            RmpdError::Player("fifo output requires a 'path' (or 'fifo_path') setting".into())
        })?;
    Ok(Box::new(FifoOutput::new(path, format)))
}

fn pipe_factory(
    _format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    let command = cfg
        .setting_str("command")
        .ok_or_else(|| RmpdError::Player("pipe output requires a 'command' setting".into()))?;
    Ok(Box::new(PipeOutput::new(command)))
}

fn recorder_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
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

#[cfg(feature = "jack")]
fn jack_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    _cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(CpalOutput::new_jack(
        format,
        500,
        Arc::new(OutputControl::new()),
    )?))
}

#[cfg(all(feature = "asio", target_os = "windows"))]
fn asio_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    _cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(CpalOutput::new_asio(
        format,
        500,
        Arc::new(OutputControl::new()),
    )?))
}

fn httpd_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(HttpdOutput::try_new(format, cfg)?))
}

fn shout_factory(
    format: AudioFormat,
    _quality: ResamplerQuality,
    cfg: &OutputConfig,
) -> Result<Box<dyn AudioOutput>> {
    Ok(Box::new(ShoutOutput::try_new(format, cfg)?))
}

pub static OUTPUT_PLUGINS: &[(&str, OutputFactory)] = &[
    ("cpal", cpal_factory),
    ("default", cpal_factory),
    ("alsa", cpal_factory),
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
    // Route cpal-family types directly so buffer_time_ms and the shared
    // OutputControl are forwarded. `alsa` (MPD's name) is the same path: cpal
    // plays through ALSA on Linux, on the output's `device` when one is set.
    match type_lower.as_str() {
        "cpal" | "default" | "alsa" => {
            let out = match dsd_target_rate {
                Some(rate) => {
                    CpalOutput::with_target_rate(format, quality, buffer_time_ms, rate, control)?
                }
                None => CpalOutput::new(format, quality, buffer_time_ms, control)?,
            };
            return Ok(Box::new(out));
        }
        #[cfg(all(feature = "pipewire", target_os = "linux"))]
        "pipewire" => {
            // PipeWire owns the graph rate: we open at the decoded rate and let
            // it follow/resample, so `dsd_target_rate` is intentionally ignored.
            return Ok(Box::new(crate::pipewire_output::PipeWireOutput::new(
                format,
                cfg,
                buffer_time_ms,
                control,
            )?));
        }
        #[cfg(feature = "jack")]
        "jack" => {
            return Ok(Box::new(CpalOutput::new_jack(
                format,
                buffer_time_ms,
                control,
            )?));
        }
        #[cfg(all(feature = "asio", target_os = "windows"))]
        "asio" => {
            return Ok(Box::new(CpalOutput::new_asio(
                format,
                buffer_time_ms,
                control,
            )?));
        }
        _ => {}
    }
    OUTPUT_PLUGINS
        .iter()
        .find(|(name, _)| *name == type_lower)
        .map(|(_, factory)| factory(format, quality, cfg))
        .unwrap_or_else(|| {
            Err(RmpdError::Player(format!(
                "unknown audio output type: {}",
                cfg.output_type
            )))
        })
}
