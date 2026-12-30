// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Raw DSD framing and range trimming for the native DSD output.

use playcore::SymphoniaDecoder;
use symphonia::core::codecs::audio::{BitOrder, ChannelDataLayout};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DsdSourceFormat {
    pub rate: u32,
    pub channels: u8,
    pub layout: ChannelDataLayout,
    pub bit_order: BitOrder,
}

impl DsdSourceFormat {
    pub(crate) fn from_decoder(decoder: &SymphoniaDecoder) -> Self {
        Self {
            rate: decoder.sample_rate(),
            channels: decoder.channels(),
            layout: decoder
                .channel_data_layout()
                .unwrap_or(ChannelDataLayout::Planar),
            bit_order: decoder.bit_order().unwrap_or(BitOrder::LsbFirst),
        }
    }

    /// SPA expresses DSD rate as channel-independent bytes per second.
    pub(crate) fn byte_rate(self) -> u32 {
        self.rate / 8
    }
}

/// Converts raw decoder packets to MPD's transport representation:
/// MSB-first bytes, interleaved one byte per channel.
///
/// `scratch` is reused across calls so steady-state writes do not allocate.
/// For interleaved and single-channel input, `packet` and `source` must have
/// equal length. For planar multichannel input, `packet` may have any length:
/// a trailing incomplete source frame is ignored, and packet bytes past the
/// available frames are zeroed.
pub(crate) fn normalize_packet_into(
    format: DsdSourceFormat,
    source: &[u8],
    scratch: &mut Vec<u8>,
    packet: &mut [u8],
) {
    scratch.clear();
    scratch.extend_from_slice(source);
    if format.bit_order == BitOrder::LsbFirst {
        for byte in scratch.iter_mut() {
            *byte = byte.reverse_bits();
        }
    }

    let channels = usize::from(format.channels).max(1);
    if format.layout != ChannelDataLayout::Planar || channels == 1 {
        packet.copy_from_slice(scratch);
        return;
    }

    let stride = scratch.len() / channels;
    for (index, byte) in packet.iter_mut().enumerate() {
        let frame = index / channels;
        let channel = index % channels;
        *byte = if frame < stride {
            scratch[channel * stride + frame]
        } else {
            0
        };
    }
}

/// Expands interleave-1 data to the DSD interleave selected by PipeWire.
/// `input` and `output` must be the same length. Reordering only touches
/// complete `channels * interleave` groups; any trailing partial group in
/// `output` is left unchanged (or bit-reversed when `reverse_bits` is set).
pub(crate) fn interleave(
    input: &[u8],
    output: &mut [u8],
    channels: usize,
    interleave: usize,
    reverse_bits: bool,
) {
    if interleave <= 1 || channels <= 1 {
        output.copy_from_slice(input);
    } else {
        let group = channels * interleave;
        for (src, dest) in input
            .chunks_exact(group)
            .zip(output.chunks_exact_mut(group))
        {
            for channel in 0..channels {
                for index in 0..interleave {
                    dest[channel * interleave + index] = src[index * channels + channel];
                }
            }
        }
    }
    if reverse_bits {
        for byte in output {
            *byte = byte.reverse_bits();
        }
    }
}

/// Range length in DSD frames (bytes of one channel), mirroring
/// `PlaybackEngine::range_limit`. `None` means play to EOF; an end at or
/// before the start also plays to EOF.
fn range_limit_frames(range: Option<(f64, f64)>, byte_rate: u32) -> Option<u64> {
    let (start, end) = range?;
    let span = end - start;
    (span > 0.0).then(|| (span * f64::from(byte_rate)).round() as u64)
}

/// Frames left in the range from track-relative `position`.
fn range_remaining_frames(range: Option<(f64, f64)>, position: f64, byte_rate: u32) -> Option<u64> {
    let limit = range_limit_frames(range, byte_rate)?;
    let played = (position.max(0.0) * f64::from(byte_rate)).round() as u64;
    Some(limit.saturating_sub(played))
}

/// Leading frames to discard after a raw DSD seek: the demuxer lands on a
/// packet boundary at or before `target`, so audio in front of the requested
/// position must not reach the output.
fn leading_skip_frames(landed: Option<f64>, target: f64, byte_rate: u32) -> u64 {
    let Some(landed) = landed else {
        return 0;
    };
    let delta = target - landed;
    if delta <= 0.0 {
        0
    } else {
        (delta * f64::from(byte_rate)).round() as u64
    }
}

/// Drop the first `frames` byte-frames (one byte per channel per frame) of a
/// packet, preserving its planar or interleaved channel layout. Returns how
/// many frames were dropped.
fn drop_frames(
    packet: &mut Vec<u8>,
    channels: usize,
    layout: ChannelDataLayout,
    frames: usize,
) -> usize {
    let channels = channels.max(1);
    let total = packet.len() / channels;
    let dropped = frames.min(total);
    if dropped == 0 || total == 0 {
        return 0;
    }
    if dropped == total {
        packet.clear();
        return dropped;
    }
    let kept = total - dropped;
    match layout {
        ChannelDataLayout::Planar => {
            for channel in 0..channels {
                let source = channel * total + dropped;
                packet.copy_within(source..source + kept, channel * kept);
            }
            packet.truncate(kept * channels);
        }
        ChannelDataLayout::Interleaved => {
            packet.copy_within(dropped * channels.., 0);
            packet.truncate(kept * channels);
        }
    }
    dropped
}

/// Keep only the first `frames` byte-frames of a packet.
fn keep_frames(packet: &mut Vec<u8>, channels: usize, layout: ChannelDataLayout, frames: usize) {
    let channels = channels.max(1);
    let total = packet.len() / channels;
    if frames >= total {
        return;
    }
    if layout == ChannelDataLayout::Planar {
        for channel in 0..channels {
            let source = channel * total;
            packet.copy_within(source..source + frames, channel * frames);
        }
    }
    packet.truncate(frames * channels);
}

/// Trims raw DSD decoder packets to a playback range (CUE virtual track /
/// `rangeid`): skips packets or leading frames before the requested start and
/// caps output at the range end.
#[derive(Debug, Default)]
pub(crate) struct DsdRangeTrimmer {
    skip_frames: u64,
    remaining_frames: Option<u64>,
}

impl DsdRangeTrimmer {
    fn new(skip_frames: u64, remaining_frames: Option<u64>) -> Self {
        Self {
            skip_frames,
            remaining_frames,
        }
    }

    /// Initial trimmer for a track that starts `position` seconds in, after
    /// the demuxer seek landed at `landed`.
    pub(crate) fn at_position(
        landed: Option<f64>,
        range: Option<(f64, f64)>,
        position: f64,
        byte_rate: u32,
    ) -> Self {
        let start = range.map_or(0.0, |(start, _)| start);
        Self::new(
            leading_skip_frames(landed, start + position, byte_rate),
            range_remaining_frames(range, position, byte_rate),
        )
    }

    /// Recompute the trim boundaries after a seek landed at `landed` seconds
    /// with `position` (track-relative) as the new playback base.
    pub(crate) fn retarget(
        &mut self,
        landed: Option<f64>,
        range: Option<(f64, f64)>,
        position: f64,
        byte_rate: u32,
    ) {
        let start = range.map_or(0.0, |(start, _)| start);
        self.skip_frames = leading_skip_frames(landed, start + position, byte_rate);
        self.remaining_frames = range_remaining_frames(range, position, byte_rate);
    }

    /// Trim one packet in place. Returns `true` when the range end is reached,
    /// so the song must finish after the packet is played (the packet may be
    /// empty when the whole one lay before the start or past the end).
    pub(crate) fn trim_packet(
        &mut self,
        packet: &mut Vec<u8>,
        channels: u8,
        layout: ChannelDataLayout,
    ) -> bool {
        let channels = usize::from(channels).max(1);
        if self.skip_frames > 0 && !packet.is_empty() {
            let want = usize::try_from(self.skip_frames).unwrap_or(usize::MAX);
            let dropped = drop_frames(packet, channels, layout, want);
            self.skip_frames -= dropped as u64;
        }
        if packet.is_empty() {
            return self.remaining_frames == Some(0);
        }
        let Some(remaining) = self.remaining_frames else {
            return false;
        };
        if remaining == 0 {
            packet.clear();
            return true;
        }
        let frames = (packet.len() / channels) as u64;
        if frames >= remaining {
            let keep = usize::try_from(remaining).unwrap_or(usize::MAX);
            keep_frames(packet, channels, layout, keep);
            self.remaining_frames = Some(0);
            return true;
        }
        self.remaining_frames = Some(remaining - frames);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(layout: ChannelDataLayout, bit_order: BitOrder) -> DsdSourceFormat {
        DsdSourceFormat {
            rate: 5_644_800,
            channels: 2,
            layout,
            bit_order,
        }
    }

    #[test]
    fn byte_rate_uses_dsd_bits_not_pcm_decimation() {
        assert_eq!(
            format(ChannelDataLayout::Planar, BitOrder::LsbFirst).byte_rate(),
            705_600
        );
    }

    #[test]
    fn planar_lsb_source_becomes_interleaved_msb() {
        let left = [0x01, 0x02, 0x04, 0x08, 0x10];
        let right = [0x80, 0x40, 0x20, 0x10, 0x08];
        let source = [left.as_slice(), right.as_slice()].concat();
        let mut packet = vec![0; source.len()];
        let mut scratch = Vec::new();
        normalize_packet_into(
            format(ChannelDataLayout::Planar, BitOrder::LsbFirst),
            &source,
            &mut scratch,
            &mut packet,
        );
        assert_eq!(
            packet,
            [0x80, 0x01, 0x40, 0x02, 0x20, 0x04, 0x10, 0x08, 0x08, 0x10]
        );
    }

    #[test]
    fn interleaved_msb_passes_through() {
        let source = [0x11, 0x22, 0x33, 0x44];
        let mut packet = vec![0; source.len()];
        let mut scratch = Vec::new();
        normalize_packet_into(
            format(ChannelDataLayout::Interleaved, BitOrder::MsbFirst),
            &source,
            &mut scratch,
            &mut packet,
        );
        assert_eq!(packet, source);
    }

    #[test]
    fn four_byte_interleave_groups_each_channel() {
        let input = [1, 11, 2, 12, 3, 13, 4, 14];
        let mut output = [0; 8];
        interleave(&input, &mut output, 2, 4, false);
        assert_eq!(output, [1, 2, 3, 4, 11, 12, 13, 14]);
    }

    #[test]
    fn planar_mono_passes_through_with_bit_reversal() {
        let mut mono = format(ChannelDataLayout::Planar, BitOrder::LsbFirst);
        mono.channels = 1;
        let source = [0x01, 0x02, 0x80];
        let mut packet = vec![0; source.len()];
        let mut scratch = Vec::new();
        normalize_packet_into(mono, &source, &mut scratch, &mut packet);
        assert_eq!(packet, [0x80, 0x40, 0x01]);
    }

    #[test]
    fn planar_multichannel_drops_partial_frame_and_zero_fills_tail() {
        let mut stereo = format(ChannelDataLayout::Planar, BitOrder::MsbFirst);
        stereo.channels = 2;
        // L=[0x11, 0x22], R=[0x33, 0x44]; the trailing byte has no partner.
        let source = [0x11, 0x22, 0x33, 0x44, 0x55];
        let mut packet = vec![0xAA; 8];
        let mut scratch = Vec::new();
        normalize_packet_into(stereo, &source, &mut scratch, &mut packet);
        assert_eq!(packet, [0x11, 0x33, 0x22, 0x44, 0, 0, 0, 0]);
    }

    #[test]
    fn interleave_reverses_bits_when_pipewire_wants_lsb() {
        let input = [0b1000_0000, 0];
        let mut output = [0; 2];
        interleave(&input, &mut output, 2, 1, true);
        assert_eq!(output, [0b0000_0001, 0]);
    }

    #[test]
    fn interleave_leaves_a_trailing_partial_group_reversed_but_unaligned() {
        // Group size is 4 (2 channels x 2 interleave): the first four bytes
        // reorder, while the fifth has no complete group and is only
        // bit-reversed in place rather than receiving input data.
        let input = [0x01, 0x02, 0x04, 0x08, 0x80];
        let mut output = [0; 5];
        interleave(&input, &mut output, 2, 2, true);
        assert_eq!(output, [0x80, 0x20, 0x40, 0x10, 0x00]);
    }

    #[test]
    fn interleave_leaves_partial_tail_value_untouched_when_not_reversing() {
        let input = [0x01, 0x02, 0x04, 0x08, 0x80];
        let mut output = [0xAA; 5];
        interleave(&input, &mut output, 2, 2, false);
        assert_eq!(output, [0x01, 0x04, 0x02, 0x08, 0xAA]);
    }

    #[test]
    fn range_frames_convert_from_bytes_per_channel() {
        // DSD64 stereo: 352_800 bytes per second per channel.
        assert_eq!(range_limit_frames(Some((0.0, 1.0)), 352_800), Some(352_800));
        assert_eq!(range_limit_frames(Some((2.0, 2.0)), 352_800), None);
        assert_eq!(range_limit_frames(None, 352_800), None);
        assert_eq!(
            range_remaining_frames(Some((2.0, 5.0)), 0.5, 352_800),
            Some(882_000)
        );
        // Past the end the remaining count clamps to zero.
        assert_eq!(
            range_remaining_frames(Some((2.0, 5.0)), 10.0, 352_800),
            Some(0)
        );
        // Landed on an earlier packet: skip the frames in front of the target.
        assert_eq!(leading_skip_frames(Some(0.0), 0.5, 352_800), 176_400);
        assert_eq!(leading_skip_frames(None, 0.5, 352_800), 0);
        assert_eq!(leading_skip_frames(Some(1.0), 0.5, 352_800), 0);
    }

    #[test]
    fn trimmer_retargets_after_a_seek() {
        let mut trimmer = DsdRangeTrimmer::new(0, None);
        // Range 2..5 s, seek to 0.5 s into the track, landed at 0 s.
        trimmer.retarget(Some(0.0), Some((2.0, 5.0)), 0.5, 352_800);
        assert_eq!(trimmer.skip_frames, 882_000);
        assert_eq!(trimmer.remaining_frames, Some(882_000));
    }

    #[test]
    fn trimmer_trims_planar_and_interleaved_packets() {
        // Three stereo frames: planar L=[1,2,3], R=[4,5,6]; skip 1, take 2.
        let mut planar = vec![1u8, 2, 3, 4, 5, 6];
        let mut trimmer = DsdRangeTrimmer::new(1, Some(2));
        assert!(trimmer.trim_packet(&mut planar, 2, ChannelDataLayout::Planar));
        assert_eq!(planar, vec![2, 3, 5, 6]);

        // Interleaved L/R: frames [1,4], [2,5], [3,6].
        let mut interleaved = vec![1u8, 4, 2, 5, 3, 6];
        let mut trimmer = DsdRangeTrimmer::new(1, Some(2));
        assert!(trimmer.trim_packet(&mut interleaved, 2, ChannelDataLayout::Interleaved));
        assert_eq!(interleaved, vec![2, 5, 3, 6]);
    }

    #[test]
    fn trimmer_spans_packets_and_caps_the_range_end() {
        // Planar stereo packets of four frames each.
        let mut trimmer = DsdRangeTrimmer::new(3, Some(4));
        let mut first = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        assert!(!trimmer.trim_packet(&mut first, 2, ChannelDataLayout::Planar));
        assert_eq!(first, vec![4, 8], "three leading frames precede the start");
        let mut second = vec![9u8, 10, 11, 12, 13, 14, 15, 16];
        assert!(trimmer.trim_packet(&mut second, 2, ChannelDataLayout::Planar));
        assert_eq!(second, vec![9, 10, 11, 13, 14, 15]);
        // Nothing further is emitted once the range ended.
        let mut third = vec![17u8, 18, 19, 20];
        assert!(trimmer.trim_packet(&mut third, 2, ChannelDataLayout::Planar));
        assert!(third.is_empty());
    }

    #[test]
    fn trimmer_handles_exact_end_and_skips_whole_packets() {
        // Exactly two frames in a two-frame packet: the range ends there
        // without truncating anything.
        let mut trimmer = DsdRangeTrimmer::new(0, Some(2));
        let mut exact = vec![1u8, 2, 3, 4];
        assert!(trimmer.trim_packet(&mut exact, 2, ChannelDataLayout::Planar));
        assert_eq!(exact, vec![1, 2, 3, 4]);

        // A skip larger than the first packet leaves it empty but does not
        // end an unbounded range; the next packet continues the skip.
        let mut trimmer = DsdRangeTrimmer::new(5, None);
        let mut first = vec![1u8, 2, 3, 4];
        assert!(!trimmer.trim_packet(&mut first, 2, ChannelDataLayout::Planar));
        assert!(first.is_empty());
        let mut second = vec![5u8, 6, 7, 8, 9, 10, 11, 12];
        assert!(!trimmer.trim_packet(&mut second, 2, ChannelDataLayout::Planar));
        assert_eq!(second, vec![8, 12]);
    }

    #[test]
    fn trimmer_handles_mono_and_interleaved_packets() {
        let mut trimmer = DsdRangeTrimmer::new(1, Some(2));
        let mut mono = vec![1u8, 2, 3, 4];
        assert!(trimmer.trim_packet(&mut mono, 1, ChannelDataLayout::Planar));
        assert_eq!(mono, vec![2, 3]);

        let mut interleaved = vec![10u8, 20, 30, 40, 50, 60];
        let mut trimmer = DsdRangeTrimmer::new(1, Some(1));
        assert!(trimmer.trim_packet(&mut interleaved, 2, ChannelDataLayout::Interleaved));
        assert_eq!(interleaved, vec![30, 40]);
    }
}
