// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

// Audio player engine
pub mod audio_output;
mod bounded_send;
pub mod cpal_utils;
pub mod decoder;
pub mod dop_output;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
mod dsd_stream;
pub mod dsp;
pub mod encoder;
pub mod engine;
pub mod fifo_output;
pub mod filter;
pub mod httpd_output;
pub mod mixer;
pub mod multi_output;
pub mod null_output;
pub mod output;
pub mod output_control;
pub mod output_registry;
pub mod output_slot;
pub mod pipe_output;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
mod pipewire_dsd;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
pub mod pipewire_mixer;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
pub mod pipewire_output;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
mod pipewire_target;
pub mod recorder_output;
mod remote_open;
pub mod shout_output;

pub use cpal_utils::set_output_device;
pub use decoder::{DECODER_PLUGINS, DecoderPlugin, decoder_for_suffix, is_supported_suffix};
pub use encoder::{Encoder, PcmEncoder, WavEncoder};
pub use engine::PlaybackEngine;
pub use filter::{
    FILTER_PLUGINS, FilterError, FilterFactory, FilterParams, FilterPlugin, FilterSet, Mixer,
    SoftwareMixer,
};
pub use httpd_output::HttpdOutput;
pub use mixer::{MIXER_PLUGINS, MixerError, MixerPlugin, MixerSet, MixerType};
pub use multi_output::MultiOutput;
pub use null_output::NullOutput;
pub use output::CpalOutput;
pub use output_registry::{OUTPUT_PLUGINS, create_output};
pub use output_slot::{OutputKey, OutputSlot};
#[cfg(all(feature = "pipewire", target_os = "linux"))]
pub use pipewire_output::PipeWireOutput;
