// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::artwork::{infer_mime, picture_type_to_string};
use camino::Utf8PathBuf;
use playcore::decoder::chain_duration_secs;
use rmpd_core::error::{Result, RmpdError};
use rmpd_core::song::{Song, intern_tag_key};
use rmpd_core::tag::{normalize_decimal, vorbis_tag_map_get};
use rmpd_core::time::system_time_to_unix_secs;
use std::borrow::Cow;
use std::fs;
use std::time::{Duration, SystemTime};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3, CODEC_ID_OPUS,
    CODEC_ID_VORBIS,
};
use symphonia::core::codecs::audio::{AudioCodecId, AudioDecoder};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatId, FormatReader, MediaInfo, Track, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{
    ChapterGroup, Metadata, MetadataOptions, MetadataRevision, RawValue, StandardTag, Tag, Visual,
};
use symphonia::core::units::Duration as SymDuration;

/// An ID3 comment with a description is data of some program, not a comment
/// (e.g. iTunes' `iTunNORM`). MPD ignores those as well.
fn is_described_comment(tag: &Tag) -> bool {
    tag.raw.sub_fields.as_ref().is_some_and(|fields| {
        fields.iter().any(|f| {
            f.field == "SHORT_DESCRIPTION"
                && matches!(&f.value, RawValue::String(s) if !s.is_empty())
        })
    })
}

fn is_bogus_dsf_comment(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() >= 16 && trimmed.chars().all(|c| c.is_ascii_hexdigit() || c == ' ')
}

/// Lossy codecs that Symphonia (like MPD's own decoder plugins) decodes to floating-point PCM
/// rather than a fixed-width integer of a meaningful "source" bit depth. MPD reports the sample
/// format for these as `f` (see `sample_format_to_string(SampleFormat::FLOAT)` in
/// `src/pcm/SampleFormat.cxx`) instead of a bit count. `Song::bits_per_sample` uses `0` as the
/// sentinel for that (see `ResponseBuilder::song`/`status` in rmpd-protocol, which render it as
/// `f`). Classification is by codec ID, not container or file extension, so e.g. Opus-in-WebM
/// and Opus-in-Ogg report the same thing.
fn is_float_lossy_codec(codec: AudioCodecId) -> bool {
    matches!(
        codec,
        CODEC_ID_OPUS | CODEC_ID_VORBIS | CODEC_ID_AAC | CODEC_ID_MP1 | CODEC_ID_MP2 | CODEC_ID_MP3
    )
}

/// Recover the source bit depth from an ALAC "magic cookie" (`ALACSpecificConfig`).
///
/// Symphonia's container demuxers don't surface ALAC's bit depth via
/// `AudioCodecParameters::bits_per_sample`: `symphonia-format-isomp4`'s `AlacAtom` never sets it,
/// and `symphonia-format-caf` reports a bogus `0` for every compressed codec (see its demuxer's
/// "TODO: Bits per sample ... wrong for compressed" comment). The value is still available in the
/// codec's `extra_data`, which every ALAC-capable demuxer forwards unmodified as the raw magic
/// cookie. This mirrors the atom-skipping `symphonia_common::apple::audio::alac::MagicCookie::read`
/// performs, which isn't reachable here without a new direct dependency on that internal crate.
fn alac_bit_depth_from_cookie(extra_data: &[u8]) -> Option<u8> {
    let mut buf = extra_data;
    // CAF (and some MP4 muxers) prefix the cookie with an 8-byte `frma`/`alac` atom header plus
    // a 4-byte payload (codec four-cc, or version+flags); skip up to one of each.
    if buf.len() >= 8 && &buf[4..8] == b"frma" {
        buf = buf.get(12..)?;
    }
    if buf.len() >= 8 && &buf[4..8] == b"alac" {
        buf = buf.get(12..)?;
    }
    // frame_length: u32, compatible_version: u8, bit_depth: u8, ...
    if buf.len() < 24 {
        return None;
    }
    Some(buf[5])
}

#[derive(Debug, Clone)]
pub struct Artwork {
    pub picture_type: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// Result of a single `symphonia` probe pass: the container-native tags, embedded pictures,
/// and audio properties derived from the default audio track.
struct Probed {
    tags: Vec<Tag>,
    visuals: Vec<Artwork>,
    duration: Option<Duration>,
    sample_rate: Option<u32>,
    channels: Option<u8>,
    bit_depth: Option<u8>,
    bitrate: Option<u32>,
    /// The container's chapter tree; only collected when the caller asks for it (it carries
    /// FLAC's binary `CUESHEET` block).
    chapters: Option<ChapterGroup>,
}

/// Embedded cue-sheet sources read from the same probe pass as a song's tags (see
/// `MetadataExtractor::extract_with_cue_sources`), so a FLAC is opened once per scan rather
/// than once per source.
#[derive(Debug, Clone, Default)]
pub struct CueSources {
    /// The `CUESHEET` Vorbis comment (raw cue-sheet text), when present and non-blank.
    pub cuesheet: Option<String>,
    /// The container's chapters, which hold FLAC's binary `CUESHEET` metadata block.
    pub chapters: Option<ChapterGroup>,
}

/// Open `path` once, probe it with `symphonia`, and collect everything callers need: the
/// container-native tags, embedded pictures (only when `want_visuals` is set -- collecting
/// picture bytes is wasted work for callers that only read tags), and audio properties. Used
/// by `extract_from_file`, `extract_artwork_from_file`, and `read_raw_comments` so none of
/// them re-open or re-probe the file.
fn probe_file(path: &Utf8PathBuf, want_visuals: bool) -> Result<Probed> {
    probe_file_with_chapters(path, want_visuals, false)
}

/// `probe_file`, additionally collecting the container's chapter tree when `want_chapters`.
fn probe_file_with_chapters(
    path: &Utf8PathBuf,
    want_visuals: bool,
    want_chapters: bool,
) -> Result<Probed> {
    let file = fs::File::open(path.as_str())
        .map_err(|e| RmpdError::Library(format!("Failed to open file: {e}")))?;
    let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);

    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        hint.with_extension(ext);
    }

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut reader = playcore::format::probe()
        .probe(
            &hint,
            mss,
            // Hybrid WavPack: attach the sibling `.wvc` so decoding is lossless.
            playcore::format::local_file_format_options(std::path::Path::new(path.as_str())),
            MetadataOptions::default(),
        )
        .map_err(|e| RmpdError::Library(format!("Failed to probe format: {e}")))?;

    let (mut sample_rate, mut channels, bit_depth, duration, track_id, codec, decoder) = {
        let track = reader.default_track(TrackType::Audio);
        let audio = track.and_then(|t| match t.codec_params.as_ref() {
            Some(CodecParameters::Audio(a)) => Some(a),
            _ => None,
        });

        // A container may probe successfully while carrying a codec Symphonia has no decoder
        // for (e.g. an Ogg stream that turns out to be Opus, or an AAC-in-MP4 build without the
        // aac feature). Reject those up front so they are never inserted into the library only
        // to fail at playback time. A later rescan re-evaluates them: files that were never
        // inserted are re-probed from scratch since there is no stored mtime/size to match.
        let decoder = match audio.map(|params| {
            symphonia::default::get_codecs().make_audio_decoder(params, &Default::default())
        }) {
            Some(Err(e)) if matches!(e, symphonia::core::errors::Error::Unsupported(_)) => {
                tracing::info!(
                    "skipping {}: codec not decodable by symphonia ({})",
                    path,
                    e
                );
                return Err(RmpdError::Library(format!(
                    "unsupported codec, skipping: {e}"
                )));
            }
            Some(Ok(decoder)) => Some(decoder),
            _ => None,
        };

        let sample_rate = audio.and_then(|a| a.sample_rate);
        let channels = audio.and_then(|a| a.channels.as_ref().map(|c| c.count() as u8));
        let bit_depth = audio.and_then(|a| {
            if is_float_lossy_codec(a.codec) {
                return Some(0);
            }
            // A container-reported `0` (e.g. CAF's "bits per channel" for a compressed codec)
            // is a placeholder, not a real bit depth -- fall through to codec-specific recovery.
            a.bits_per_sample
                .filter(|&b| b > 0)
                .map(|b| b as u8)
                .or_else(|| {
                    (a.codec == CODEC_ID_ALAC)
                        .then_some(a.extra_data.as_deref())
                        .flatten()
                        .and_then(alac_bit_depth_from_cookie)
                })
        });
        let duration = track_duration(track, reader.media_info(), reader.format_info().format);
        let track_id = track.map(|t| u64::from(t.id));
        let codec = audio.map(|a| a.codec);
        (
            sample_rate,
            channels,
            bit_depth,
            duration,
            track_id,
            codec,
            decoder,
        )
    };

    let (tags, visuals, visual_bytes) =
        drain_metadata(&mut reader.metadata(), want_visuals, track_id);
    let chapters = if want_chapters {
        reader.chapters().cloned()
    } else {
        None
    };

    // AAC's container-declared format can differ from what the decoder outputs:
    // HE-AAC (SBR) doubles the core rate and HE-AAC v2 (PS) turns a mono core into
    // stereo, and with implicit signalling (the usual ADTS case) only the bitstream
    // says so. Decode the first audio packet and record the real output format, which
    // is what `status`/`Format:` report (as MPD does).
    if codec == Some(CODEC_ID_AAC)
        && let (Some(mut decoder), Some(track_id)) = (decoder, track_id)
        && let Some((rate, chans)) = first_decoded_format(&mut *reader, &mut *decoder, track_id)
    {
        sample_rate = Some(rate);
        channels = Some(chans);
    }

    // Symphonia exposes no bitrate field; derive kbps from the audio-bitstream portion of the
    // file (excluding embedded artwork, which is not part of the audio stream) and duration,
    // matching the unit lofty reported.
    let bitrate = duration.filter(|d| d.as_secs_f64() > 0.0).map(|d| {
        let audio_bytes = file_size.saturating_sub(visual_bytes);
        ((audio_bytes as f64 * 8.0) / d.as_secs_f64() / 1000.0) as u32
    });

    Ok(Probed {
        tags,
        visuals,
        duration,
        sample_rate,
        channels,
        bit_depth,
        bitrate,
        chapters,
    })
}

/// Decode packets of `track_id` until the first non-empty buffer (giving up after a few
/// packets or on any error) and return its sample rate and channel count.
fn first_decoded_format(
    reader: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u64,
) -> Option<(u32, u8)> {
    const MAX_PACKETS: usize = 16;
    for _ in 0..MAX_PACKETS {
        let packet = reader.next_packet().ok()??;
        if u64::from(packet.track_id) != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) if buf.frames() > 0 => {
                let spec = buf.spec();
                return Some((spec.rate(), spec.channels().count() as u8));
            }
            Ok(_) | Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Compute a track's duration, falling back through every level of precision symphonia
/// exposes: the whole chain's duration for a chained Ogg stream (the track only describes its
/// first link), then the track's own frame count, then its declared duration in timebase units
/// (set by e.g. isomp4 when frame count isn't derivable), then the reader's overall media
/// duration (the only value MKV/WebM ever populate, since that demuxer never sets per-track
/// duration).
///
/// DSD needs no special casing: the DSF/DFF readers count `num_frames` in 1-bit DSD samples
/// per channel with a `1 / dsd_rate` timebase, so the quotient is in seconds. (Only the
/// pass-through *decoder* output uses the `dsd_rate / 8` convention, and it is never decoded
/// here.)
fn track_duration(
    track: Option<&Track>,
    media_info: &MediaInfo,
    format: FormatId,
) -> Option<Duration> {
    if let Some(secs) = chain_duration_secs(format, media_info) {
        return Duration::try_from_secs_f64(secs).ok();
    }

    let from_track = track.and_then(|t| {
        let tb = t.time_base?;
        let dur = match t.num_frames {
            Some(n) => SymDuration::from(n),
            None => t.duration?,
        };
        Some((tb, dur))
    });

    let (tb, dur) = from_track.or_else(|| Some((media_info.time_base?, media_info.duration?)))?;

    // `calc_duration` operates on an unsigned tick count, so unlike a `Timestamp`-based
    // calculation there is no signed-overflow/panic risk from an oversized or corrupt frame
    // count; `try_from_secs_f64` additionally guards against a NaN/negative result.
    tb.calc_duration(dur)
        .and_then(|time| Duration::try_from_secs_f64(time.as_secs_f64()).ok())
}

/// Drain the metadata log into `(tags, visuals, visual_byte_total)`.
///
/// `tags` merges every revision, newest first (checking the default audio track's per-track
/// tags too, since Matroska routes track-targeted tag elements there instead of to the
/// media-level tag list). A field (standard tag kind, or raw key when unparsed) is taken only
/// from the newest revision that has it, so a stale/truncated older block (ID3v1's 30-char
/// fields) never shadows or duplicates the real one, while a sparse newer block (e.g. an
/// encoder-only leading ID3v2 before an appended tag) no longer hides the older block's fields.
///
/// `visual_byte_total` is summed from every revision regardless of `want_visuals`, since it
/// only reads picture lengths (no copying); `visuals` itself is only populated -- cloning
/// picture bytes -- when a caller actually wants pictures.
fn drain_metadata(
    log: &mut Metadata<'_>,
    want_visuals: bool,
    track_id: Option<u64>,
) -> (Vec<Tag>, Vec<Artwork>, u64) {
    let mut older: Vec<MetadataRevision> = Vec::new();
    while let Some(discarded) = log.pop() {
        older.push(discarded);
    }

    let mut visual_bytes: u64 = older.iter().map(revision_visual_bytes).sum();
    if let Some(rev) = log.current() {
        visual_bytes += revision_visual_bytes(rev);
    }

    let mut tags: Vec<Tag> = Vec::new();
    let mut seen: std::collections::HashSet<TagField> = std::collections::HashSet::new();
    for rev in log.current().into_iter().chain(older.iter().rev()) {
        let rev_tags = revision_tags(rev, track_id);
        let fields: std::collections::HashSet<TagField> =
            rev_tags.iter().map(TagField::of).collect();
        tags.extend(
            rev_tags
                .into_iter()
                .filter(|t| !seen.contains(&TagField::of(t))),
        );
        seen.extend(fields);
    }

    let mut visuals = Vec::new();
    if want_visuals {
        if let Some(rev) = log.current() {
            push_visuals(rev.media.visuals.clone(), &mut visuals);
        }
        for rev in older {
            push_visuals(rev.media.visuals, &mut visuals);
        }
    }

    (tags, visuals, visual_bytes)
}

/// Identity of a tag field for merging revisions: the standard tag kind, or the lowercase raw
/// key of an unparsed tag.
#[derive(PartialEq, Eq, Hash)]
enum TagField {
    Std(std::mem::Discriminant<StandardTag>),
    Raw(String),
}

impl TagField {
    fn of(tag: &Tag) -> Self {
        match &tag.std {
            Some(std) => Self::Std(std::mem::discriminant(std)),
            None => Self::Raw(tag.raw.key.to_lowercase()),
        }
    }
}

fn revision_visual_bytes(rev: &MetadataRevision) -> u64 {
    rev.media.visuals.iter().map(|v| v.data.len() as u64).sum()
}

fn revision_tags(rev: &MetadataRevision, track_id: Option<u64>) -> Vec<Tag> {
    let mut tags = rev.media.tags.clone();
    if let Some(id) = track_id {
        for pt in &rev.per_track {
            if pt.track_id == id {
                tags.extend(pt.metadata.tags.iter().cloned());
            }
        }
    }
    tags
}

fn push_visuals(visuals: Vec<Visual>, out: &mut Vec<Artwork>) {
    for v in visuals {
        let mime_type = v
            .media_type
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| infer_mime(&v.data).to_owned());
        out.push(Artwork {
            picture_type: picture_type_to_string(v.usage),
            mime_type,
            data: Vec::from(v.data),
        });
    }
}

/// Map the `StandardTag` variants that translate 1:1 into an MPD tag name and string value.
/// MusicBrainz and label/publisher tags land here because symphonia already merges their
/// Vorbis-key, ID3 TXXX-description, and MP4 freeform-atom spellings into one variant.
fn simple_std_tag(std: &StandardTag) -> Option<(&'static str, &str)> {
    match std {
        StandardTag::TrackTitle(v) => Some(("title", v.as_str())),
        StandardTag::Artist(v) => Some(("artist", v.as_str())),
        StandardTag::Album(v) => Some(("album", v.as_str())),
        StandardTag::AlbumArtist(v) => Some(("albumartist", v.as_str())),
        StandardTag::Genre(v) => Some(("genre", v.as_str())),
        StandardTag::Composer(v) => Some(("composer", v.as_str())),
        StandardTag::Performer(v) => Some(("performer", v.as_str())),
        StandardTag::Grouping(v) => Some(("grouping", v.as_str())),
        StandardTag::Label(v) => Some(("label", v.as_str())),
        StandardTag::SortArtist(v) => Some(("artistsort", v.as_str())),
        StandardTag::SortAlbum(v) => Some(("albumsort", v.as_str())),
        StandardTag::SortTrackTitle(v) => Some(("titlesort", v.as_str())),
        StandardTag::DiscSubtitle(v) => Some(("discsubtitle", v.as_str())),
        StandardTag::MusicBrainzReleaseType(v) => Some(("releasetype", v.as_str())),
        StandardTag::SortAlbumArtist(v) => Some(("albumartistsort", v.as_str())),
        StandardTag::SortComposer(v) => Some(("composersort", v.as_str())),
        StandardTag::Conductor(v) => Some(("conductor", v.as_str())),
        StandardTag::Mood(v) => Some(("mood", v.as_str())),
        StandardTag::Work(v) => Some(("work", v.as_str())),
        StandardTag::Ensemble(v) => Some(("ensemble", v.as_str())),
        StandardTag::MovementName(v) => Some(("movement", v.as_str())),
        StandardTag::Description(v) => Some(("comment", v.as_str())),
        StandardTag::MusicBrainzRecordingId(v) => Some(("musicbrainz_trackid", v.as_str())),
        StandardTag::MusicBrainzAlbumId(v) => Some(("musicbrainz_albumid", v.as_str())),
        StandardTag::MusicBrainzArtistId(v) => Some(("musicbrainz_artistid", v.as_str())),
        StandardTag::MusicBrainzAlbumArtistId(v) => Some(("musicbrainz_albumartistid", v.as_str())),
        StandardTag::MusicBrainzReleaseGroupId(v) => {
            Some(("musicbrainz_releasegroupid", v.as_str()))
        }
        StandardTag::MusicBrainzReleaseTrackId(v) => {
            Some(("musicbrainz_releasetrackid", v.as_str()))
        }
        StandardTag::MusicBrainzWorkId(v) => Some(("musicbrainz_workid", v.as_str())),
        _ => None,
    }
}

fn push_simple(tags: &mut Vec<(Cow<'static, str>, String)>, key: &str, value: &str) {
    if !value.is_empty() {
        tags.push((intern_tag_key(key), value.to_string()));
    }
}

/// Maximum number of tag items kept per song (MPD's `TagBuilder::MAX_ITEMS`, added in
/// 0.24.16 as "limit the number of tag items").
pub const MAX_TAG_ITEMS: usize = 4096;

fn cap_tag_items(tags: &mut Vec<(Cow<'static, str>, String)>) {
    tags.truncate(MAX_TAG_ITEMS);
}

/// `mixramp_start`/`mixramp_end` have no `StandardTag`. Match them case-insensitively on the
/// raw key (Vorbis comment style, or an MP4 freeform atom's `<mean>:<name>` suffix), or, for
/// ID3v2 TXXX frames, on the DESCRIPTION sub-field.
fn mixramp_key(tag: &Tag) -> Option<&'static str> {
    let candidate = tag
        .raw
        .key
        .rsplit_once(':')
        .map_or(tag.raw.key.as_str(), |(_, name)| name);
    if candidate.eq_ignore_ascii_case("mixramp_start") {
        return Some("mixramp_start");
    }
    if candidate.eq_ignore_ascii_case("mixramp_end") {
        return Some("mixramp_end");
    }
    if tag.raw.key.eq_ignore_ascii_case("TXXX") {
        let desc = tag
            .raw
            .sub_fields
            .as_ref()?
            .iter()
            .find(|f| f.field == "DESCRIPTION")?;
        if let RawValue::String(d) = &desc.value {
            if d.eq_ignore_ascii_case("mixramp_start") {
                return Some("mixramp_start");
            }
            if d.eq_ignore_ascii_case("mixramp_end") {
                return Some("mixramp_end");
            }
        }
    }
    None
}

/// Find the first ReplayGain value for one of the four fields via its `StandardTag`. Every
/// supported container (Vorbis comments, ID3v2, APE, iTunes freeform atoms) maps ReplayGain to
/// a `StandardTag`, so there is no raw-key fallback to fall back to.
fn find_replaygain(
    tags: &[Tag],
    std_match: impl Fn(&StandardTag) -> Option<&str>,
) -> Option<String> {
    tags.iter()
        .find_map(|t| t.std.as_ref().and_then(&std_match))
        .map(str::to_string)
}

fn replay_gain(tags: &[Tag]) -> (Option<f32>, Option<f32>, Option<f32>, Option<f32>) {
    let track_gain = find_replaygain(tags, |s| match s {
        StandardTag::ReplayGainTrackGain(v) => Some(v.as_str()),
        _ => None,
    })
    .and_then(|s| s.trim_end_matches(" dB").parse::<f32>().ok());

    let track_peak = find_replaygain(tags, |s| match s {
        StandardTag::ReplayGainTrackPeak(v) => Some(v.as_str()),
        _ => None,
    })
    .and_then(|s| s.parse::<f32>().ok());

    let album_gain = find_replaygain(tags, |s| match s {
        StandardTag::ReplayGainAlbumGain(v) => Some(v.as_str()),
        _ => None,
    })
    .and_then(|s| s.trim_end_matches(" dB").parse::<f32>().ok());

    let album_peak = find_replaygain(tags, |s| match s {
        StandardTag::ReplayGainAlbumPeak(v) => Some(v.as_str()),
        _ => None,
    })
    .and_then(|s| s.parse::<f32>().ok());

    (track_gain, track_peak, album_gain, album_peak)
}

/// Map a 4-byte MP4 fourcc atom identifier (as symphonia's raw key: a single Unicode
/// codepoint, e.g. `\u{a9}` COPYRIGHT SIGN, followed by 3 ASCII bytes) to a human-readable
/// key name.
fn fourcc_to_key(fourcc: &str) -> Option<&'static str> {
    match fourcc {
        "\u{a9}nam" => Some("title"),
        "\u{a9}ART" => Some("artist"),
        "\u{a9}alb" => Some("album"),
        "aART" => Some("album_artist"),
        "\u{a9}day" => Some("date"),
        "trkn" => Some("track"),
        "disk" => Some("disc"),
        "\u{a9}gen" => Some("genre"),
        "gnre" => Some("genre"),
        "\u{a9}wrt" => Some("composer"),
        "\u{a9}cmt" => Some("comment"),
        "cpil" => Some("compilation"),
        "\u{a9}grp" => Some("grouping"),
        "\u{a9}lyr" => Some("lyrics"),
        "\u{a9}too" => Some("encoder"),
        "soal" => Some("sort_album"),
        "soar" => Some("sort_artist"),
        "soaa" => Some("sort_album_artist"),
        "sonm" => Some("sort_name"),
        "soco" => Some("sort_composer"),
        "tmpo" => Some("bpm"),
        "rtng" => Some("rating"),
        "desc" => Some("description"),
        _ => None,
    }
}

/// Render a raw tag value the way MPD's `readcomments` expects: strings pass through
/// unchanged, booleans render as "1"/"0" (matching the old `AtomData::Bool` behaviour),
/// binary and flag values have no textual representation and are skipped.
fn raw_value_to_comment_string(value: &RawValue) -> Option<String> {
    match value {
        RawValue::Binary(_) | RawValue::Flag => None,
        RawValue::Boolean(b) => Some(if *b { "1" } else { "0" }.to_string()),
        _ => Some(value.to_string()),
    }
}

/// Whether two tags' `StandardTag`s are the "same shape": both absent, or both present with
/// the same variant. Symphonia splits one physical raw tag into two `Tag`s sharing an
/// identical raw key/value when it maps to two different standard tags (e.g. a Vorbis
/// "DISCNUMBER=3/12" comment becomes `DiscNumber` and `DiscTotal`); those are NOT the same
/// shape, which is exactly the signal `read_raw_comments` uses to collapse them back into one
/// raw-comment line without also collapsing genuinely repeated, identical comment lines.
fn same_std_shape(a: &Option<StandardTag>, b: &Option<StandardTag>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => std::mem::discriminant(x) == std::mem::discriminant(y),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug, Copy, Clone)]
pub struct MetadataExtractor;

impl MetadataExtractor {
    pub fn extract_from_file(path: &Utf8PathBuf) -> Result<Song> {
        Ok(Self::extract_probed(path, false)?.0)
    }

    /// `extract_from_file`, plus the embedded cue-sheet sources (`CUESHEET` comment and
    /// chapters) taken from the very same probe, for callers that go on to build
    /// embedded-cue virtual tracks.
    pub fn extract_with_cue_sources(path: &Utf8PathBuf) -> Result<(Song, CueSources)> {
        let (song, probed) = Self::extract_probed(path, true)?;
        Ok((song, cue_sources_from_probed(path, probed)))
    }

    /// Embedded cue-sheet sources of `path` alone (one probe, no `Song` built).
    pub fn read_cue_sources(path: &Utf8PathBuf) -> Result<CueSources> {
        Ok(cue_sources_from_probed(
            path,
            probe_file_with_chapters(path, false, true)?,
        ))
    }

    fn extract_probed(path: &Utf8PathBuf, want_chapters: bool) -> Result<(Song, Probed)> {
        let metadata = fs::metadata(path.as_str())
            .map_err(|e| RmpdError::Library(format!("Failed to read file metadata: {e}")))?;

        let mtime = system_time_to_unix_secs(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH));

        let probed = probe_file_with_chapters(path, false, want_chapters)?;

        tracing::debug!("extracting metadata from: {}", path);
        let mut tags: Vec<(Cow<'static, str>, String)> = Vec::new();
        let mut best_original_date: Option<String> = None;

        for tag in &probed.tags {
            match &tag.std {
                Some(std) => {
                    if let Some((name, value)) = simple_std_tag(std) {
                        push_simple(&mut tags, name, value);
                    } else {
                        match std {
                            StandardTag::Comment(v) => {
                                if !v.is_empty()
                                    && !is_bogus_dsf_comment(v)
                                    && !is_described_comment(tag)
                                {
                                    tags.push((intern_tag_key("comment"), v.to_string()));
                                }
                            }
                            StandardTag::TrackNumber(n) => {
                                if let Some(norm) = normalize_decimal(&n.to_string()) {
                                    tags.push((intern_tag_key("track"), norm));
                                }
                            }
                            StandardTag::DiscNumber(n) => {
                                if let Some(norm) = normalize_decimal(&n.to_string()) {
                                    tags.push((intern_tag_key("disc"), norm));
                                }
                            }
                            StandardTag::MovementNumber(n) => {
                                tags.push((intern_tag_key("movementnumber"), n.to_string()));
                            }
                            StandardTag::OriginalReleaseDate(v)
                                if !v.is_empty()
                                    && best_original_date
                                        .as_ref()
                                        .is_none_or(|b| v.len() > b.len()) =>
                            {
                                best_original_date = Some(v.to_string());
                            }
                            _ => {}
                        }
                    }
                }
                None => {
                    // Raw-key fallback restoring MPD tag names that symphonia's tag readers
                    // never parse into a `StandardTag` at all (plain Vorbis "COMPOSERSORT",
                    // "MOVEMENT", "MOVEMENTNUMBER", "LOCATION" comments have no registered
                    // parser upstream) -- these were only ever recognized via rmpd's own key
                    // table, not lofty's or symphonia's.
                    if let Some(name) = vorbis_tag_map_get(&tag.raw.key.to_lowercase()) {
                        let raw_val = tag.raw.value.to_string();
                        if !raw_val.is_empty() {
                            if name == "track" || name == "disc" {
                                if let Some(norm) = normalize_decimal(&raw_val) {
                                    tags.push((intern_tag_key(name), norm));
                                }
                            } else {
                                tags.push((intern_tag_key(name), raw_val));
                            }
                        }
                    }
                }
            }

            if let Some(key) = mixramp_key(tag) {
                let val = tag.raw.value.to_string();
                if !val.is_empty() {
                    tags.push((intern_tag_key(key), val));
                }
            }

            // MPD's `TagBuilder` stops accepting items once `MAX_ITEMS` is reached
            // (0.24.16: "limit the number of tag items"); stop scanning further.
            if tags.len() >= MAX_TAG_ITEMS {
                break;
            }
        }

        // Date: prefer the recording date, falling back to a year-only value.
        let date = probed
            .tags
            .iter()
            .find_map(|t| match &t.std {
                Some(StandardTag::RecordingDate(v)) if !v.is_empty() => Some(v.to_string()),
                _ => None,
            })
            .or_else(|| {
                probed.tags.iter().find_map(|t| match &t.std {
                    Some(StandardTag::RecordingYear(y)) => Some(y.to_string()),
                    _ => None,
                })
            });
        if let Some(date) = date {
            tags.push((intern_tag_key("date"), date));
        }

        // Original date: the most precise OriginalReleaseDate, else a year-only value
        // (ID3v2.3 TORY, Vorbis ORIGINALYEAR).
        let original_date = best_original_date.or_else(|| {
            probed.tags.iter().find_map(|t| match &t.std {
                Some(StandardTag::OriginalReleaseYear(y)) => Some(y.to_string()),
                _ => None,
            })
        });
        if let Some(od) = original_date {
            tags.push((intern_tag_key("originaldate"), od));
        }
        cap_tag_items(&mut tags);

        let (rg_track_gain, rg_track_peak, rg_album_gain, rg_album_peak) =
            replay_gain(&probed.tags);

        let song = Song {
            id: 0,
            path: path.clone(),
            duration: probed.duration,
            sample_rate: probed.sample_rate,
            channels: probed.channels,
            // `probed.bit_depth` already applies MPD's sample-format semantics: lossy/float
            // codecs (Opus, Vorbis, AAC, MP3/MP2/MP1) report `0` here (rendered as `f` by
            // rmpd-protocol), lossless codecs report their real source bit depth (including ALAC,
            // whose depth is recovered from its magic cookie when the container doesn't surface
            // it), and anything else (e.g. DSD) falls back to `16` as before.
            bits_per_sample: Some(probed.bit_depth.unwrap_or(16) as u16),
            bitrate: probed.bitrate,
            replay_gain_track_gain: rg_track_gain,
            replay_gain_track_peak: rg_track_peak,
            replay_gain_album_gain: rg_album_gain,
            replay_gain_album_peak: rg_album_peak,
            added_at: mtime,
            last_modified: mtime,
            range: None,
            tags,
        };
        Ok((song, probed))
    }

    pub fn extract_artwork_from_file(path: &Utf8PathBuf) -> Result<Vec<Artwork>> {
        Ok(probe_file(path, true)?.visuals)
    }

    pub fn is_supported_file(path: &Utf8PathBuf) -> bool {
        path.extension()
            .is_some_and(MetadataExtractor::is_supported_extension)
    }

    /// Whether `ext` (without a leading dot, any case) names a format rmpd can
    /// scan. The single source of truth for every extension filter in rmpd --
    /// the filesystem watcher shares it so it cannot drift from the scanner.
    pub fn is_supported_extension(ext: &str) -> bool {
        playcore::format::is_supported_extension(ext)
    }

    /// Read raw key-value pairs directly from the audio file.
    ///
    /// Unlike `extract_from_file`, this returns the raw format-specific tag fields
    /// as they appear in the file, not normalized to rmpd's internal tag names.
    /// Used by the `readcomments` MPD command.
    pub fn read_raw_comments(path: &Utf8PathBuf) -> Result<Vec<(String, String)>> {
        let probed = probe_file(path, false)?;
        Ok(raw_comments_from_tags(path, &probed.tags))
    }
}

/// Pick the cue-sheet sources out of a probe that collected chapters.
fn cue_sources_from_probed(path: &Utf8PathBuf, probed: Probed) -> CueSources {
    let cuesheet = raw_comments_from_tags(path, &probed.tags)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cuesheet"))
        .map(|(_, v)| v)
        .filter(|v| !v.trim().is_empty());
    CueSources {
        cuesheet,
        chapters: probed.chapters,
    }
}

/// Raw format-specific comment pairs of `path`'s probed `tags` (see
/// `MetadataExtractor::read_raw_comments`).
fn raw_comments_from_tags(path: &Utf8PathBuf, tags: &[Tag]) -> Vec<(String, String)> {
    let ext = path
        .extension()
        .map(|e| e.to_lowercase())
        .unwrap_or_default();

    let mut pairs = Vec::new();
    // Adjacent tags with an identical raw key/value pair but a DIFFERENT `StandardTag`
    // come from symphonia splitting one physical raw tag (e.g. "3/12") into two `Tag`s,
    // one per standard tag (track number and track total): collapse those back into a
    // single raw-comment entry. Genuinely repeated, identical comment lines (same key,
    // same value, same std shape) are kept, matching MPD printing every line.
    let mut last: Option<(String, String, Option<StandardTag>)> = None;

    for tag in tags {
        let candidate: Option<(String, String)> = match ext.as_str() {
            "mp3" => {
                if tag.raw.key != "TXXX" {
                    None
                } else {
                    tag.raw
                        .sub_fields
                        .as_ref()
                        .and_then(|subs| subs.iter().find(|f| f.field == "DESCRIPTION"))
                        .and_then(|desc| match &desc.value {
                            RawValue::String(s) if !s.is_empty() => Some(s.to_string()),
                            _ => None,
                        })
                        .and_then(|key| {
                            raw_value_to_comment_string(&tag.raw.value).map(|v| (key, v))
                        })
                }
            }
            "m4a" | "aac" => {
                // trkn/disk emit a "number" tag and a "total" tag sharing one raw key with
                // different values; only the number half should surface as a raw comment.
                if matches!(
                    tag.std,
                    Some(StandardTag::TrackTotal(_)) | Some(StandardTag::DiscTotal(_))
                ) {
                    None
                } else {
                    let key = if let Some((_, name)) = tag.raw.key.rsplit_once(':') {
                        Some(name.to_string())
                    } else {
                        fourcc_to_key(&tag.raw.key).map(str::to_string)
                    };
                    key.and_then(|k| raw_value_to_comment_string(&tag.raw.value).map(|v| (k, v)))
                }
            }
            _ => raw_value_to_comment_string(&tag.raw.value).map(|v| (tag.raw.key.clone(), v)),
        };

        match candidate {
            Some(pair) => {
                let collapse = last.as_ref().is_some_and(|(k, v, prev_std)| {
                    *k == pair.0 && *v == pair.1 && !same_std_shape(prev_std, &tag.std)
                });
                if !collapse {
                    pairs.push(pair.clone());
                }
                last = Some((pair.0, pair.1, tag.std.clone()));
            }
            None => last = None,
        }
    }

    pairs
}

#[cfg(test)]
mod bit_depth_tests {
    use super::*;
    use symphonia::core::codecs::audio::well_known::{CODEC_ID_FLAC, CODEC_ID_WAVPACK};

    #[test]
    fn lossy_float_codecs_are_classified_as_float() {
        for codec in [
            CODEC_ID_OPUS,
            CODEC_ID_VORBIS,
            CODEC_ID_AAC,
            CODEC_ID_MP1,
            CODEC_ID_MP2,
            CODEC_ID_MP3,
        ] {
            assert!(
                is_float_lossy_codec(codec),
                "{codec} should map to MPD's `f`"
            );
        }
    }

    #[test]
    fn lossless_codecs_are_not_classified_as_float() {
        for codec in [CODEC_ID_FLAC, CODEC_ID_ALAC, CODEC_ID_WAVPACK] {
            assert!(
                !is_float_lossy_codec(codec),
                "{codec} should report a real bit depth"
            );
        }
    }

    /// Real magic cookie captured from `ffmpeg -c:a alac` output (ALAC-in-MP4): a bare 24-byte
    /// `ALACSpecificConfig` with `bit_depth == 0x18` (24) at byte offset 5.
    #[test]
    fn alac_bit_depth_from_bare_mp4_cookie() {
        let cookie: [u8; 24] = [
            0x00, 0x00, 0x10, 0x00, 0x00, 0x18, 0x28, 0x0a, 0x0e, 0x02, 0x00, 0x00, 0x00, 0x00,
            0x60, 0x04, 0x00, 0x23, 0x28, 0x00, 0x00, 0x00, 0xbb, 0x80,
        ];
        assert_eq!(alac_bit_depth_from_cookie(&cookie), Some(24));
    }

    /// Real magic cookie captured from `ffmpeg -c:a alac -f caf` output: the same config wrapped
    /// in `frma`/`alac` atom headers, as CAF's `kuki` chunk stores it.
    #[test]
    fn alac_bit_depth_from_wrapped_caf_cookie() {
        let cookie: [u8; 48] = [
            0x00, 0x00, 0x00, 0x0c, 0x66, 0x72, 0x6d, 0x61, 0x61, 0x6c, 0x61, 0x63, 0x00, 0x00,
            0x00, 0x24, 0x61, 0x6c, 0x61, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
            0x00, 0x18, 0x28, 0x0a, 0x0e, 0x02, 0x00, 0x00, 0x00, 0x00, 0x60, 0x04, 0x00, 0x23,
            0x28, 0x00, 0x00, 0x00, 0xbb, 0x80,
        ];
        assert_eq!(alac_bit_depth_from_cookie(&cookie), Some(24));
    }

    #[test]
    fn alac_bit_depth_from_undersized_cookie_is_none() {
        assert_eq!(alac_bit_depth_from_cookie(&[0u8; 10]), None);
    }
}

#[cfg(test)]
mod tag_mapping_tests {
    use super::*;
    use std::sync::Arc;

    fn s(v: &str) -> Arc<String> {
        Arc::new(v.to_string())
    }

    #[test]
    fn sort_album_and_title_map_to_mpd_names() {
        assert_eq!(
            simple_std_tag(&StandardTag::SortAlbum(s("A"))),
            Some(("albumsort", "A"))
        );
        assert_eq!(
            simple_std_tag(&StandardTag::SortTrackTitle(s("T"))),
            Some(("titlesort", "T"))
        );
        assert_eq!(
            simple_std_tag(&StandardTag::DiscSubtitle(s("D"))),
            Some(("discsubtitle", "D"))
        );
    }

    #[test]
    fn sort_tags_use_canonical_keys() {
        for (std, key) in [
            (StandardTag::SortArtist(s("x")), "artistsort"),
            (StandardTag::SortAlbumArtist(s("x")), "albumartistsort"),
            (StandardTag::SortComposer(s("x")), "composersort"),
        ] {
            assert_eq!(simple_std_tag(&std).map(|(k, _)| k), Some(key));
        }
    }

    #[test]
    fn vorbis_raw_fallback_knows_sort_keys() {
        assert_eq!(vorbis_tag_map_get("albumsort"), Some("albumsort"));
        assert_eq!(vorbis_tag_map_get("titlesort"), Some("titlesort"));
        assert_eq!(vorbis_tag_map_get("name"), Some("name"));
    }

    #[test]
    fn tag_items_are_capped() {
        let mut tags: Vec<(Cow<'static, str>, String)> = (0..MAX_TAG_ITEMS + 100)
            .map(|i| (intern_tag_key("comment"), i.to_string()))
            .collect();
        cap_tag_items(&mut tags);
        assert_eq!(tags.len(), MAX_TAG_ITEMS);
        assert_eq!(tags[0].1, "0");
    }
}

#[cfg(test)]
mod dsd_metadata_tests {
    use super::*;

    /// A minimal stereo DSF file: `blocks` blocks of 4096 bytes per channel of silence.
    fn dsf(rate: u32, blocks: u64) -> Vec<u8> {
        const BLOCK: u64 = 4096;
        let channels = 2u64;
        let payload = blocks * BLOCK * channels;
        let sample_count = blocks * BLOCK * 8;
        let mut v = Vec::new();
        v.extend_from_slice(b"DSD ");
        v.extend_from_slice(&28u64.to_le_bytes());
        v.extend_from_slice(&(28 + 52 + 12 + payload).to_le_bytes());
        v.extend_from_slice(&0u64.to_le_bytes()); // no metadata chunk
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&52u64.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes()); // version
        v.extend_from_slice(&0u32.to_le_bytes()); // format id: raw DSD
        v.extend_from_slice(&2u32.to_le_bytes()); // channel type: stereo
        v.extend_from_slice(&(channels as u32).to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes()); // bits per sample
        v.extend_from_slice(&sample_count.to_le_bytes());
        v.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(12 + payload).to_le_bytes());
        v.resize(v.len() + payload as usize, 0x69);
        v
    }

    fn probe(rate: u32, blocks: u64) -> Probed {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.dsf");
        fs::write(&path, dsf(rate, blocks)).unwrap();
        let path = Utf8PathBuf::from_path_buf(path).unwrap();
        probe_file(&path, false).expect("probe dsf")
    }

    /// DSD sources are stored with the 1-bit sample rate (2 822 400 for DSD64) and
    /// `bits_per_sample == 1`, so the protocol layer prints `dsd64:2`. That must hold even
    /// though the pass-through decoder now reports `rate / 8` (MPD's byte rate) in its
    /// `AudioSpec`: metadata comes from the container, never from a decoded buffer.
    #[test]
    fn dsd64_reports_bit_rate_and_one_bit_depth() {
        let p = probe(2_822_400, 8);
        assert_eq!(p.sample_rate, Some(2_822_400));
        assert_eq!(p.bit_depth, Some(1));
        assert_eq!(p.channels, Some(2));
    }

    #[test]
    fn dsd_duration_counts_dsd_samples_per_channel() {
        // 8 blocks * 4096 bytes * 8 samples at 2 822 400 Hz.
        let p = probe(2_822_400, 8);
        let expected = (8.0 * 4096.0 * 8.0) / 2_822_400.0;
        let got = p.duration.expect("duration").as_secs_f64();
        assert!((got - expected).abs() < 1e-6, "{got} vs {expected}");

        // DSD128 doubles the rate, so the same sample count lasts half as long.
        let p = probe(5_644_800, 8);
        let got = p.duration.expect("duration").as_secs_f64();
        assert!((got - expected / 2.0).abs() < 1e-6, "{got}");
        assert_eq!(p.sample_rate, Some(5_644_800));
    }
}

#[cfg(test)]
mod tag_merge_tests {
    use super::*;

    /// MPEG-1 layer 3 frames between a leading ID3v2.4 tag with only `TIT2`, and an ID3v1 tag
    /// with a (30-char truncated) title and an artist.
    fn mp3_with_id3v2_and_id3v1() -> Vec<u8> {
        let title = "Leading ID3v2 title longer than thirty characters";
        let mut frame = b"TIT2".to_vec();
        frame.extend_from_slice(&(title.len() as u32 + 1).to_be_bytes()); // < 128: syncsafe
        frame.extend_from_slice(&[0, 0, 3]);
        frame.extend_from_slice(title.as_bytes());

        let mut v = b"ID3\x04\x00\x00".to_vec();
        v.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        v.extend_from_slice(&frame);
        for _ in 0..32 {
            v.extend_from_slice(&[0xff, 0xfb, 0x90, 0x64]);
            v.extend_from_slice(&[0u8; 413]);
        }

        let mut v1 = [0u8; 128];
        v1[..3].copy_from_slice(b"TAG");
        v1[3..33].copy_from_slice(&title.as_bytes()[..30]);
        v1[33..44].copy_from_slice(b"ID3v1 Artst");
        v1[127] = 255;
        v.extend_from_slice(&v1);
        v
    }

    fn values(probed: &Probed, f: fn(&StandardTag) -> Option<String>) -> Vec<String> {
        probed
            .tags
            .iter()
            .filter_map(|t| t.std.as_ref().and_then(f))
            .collect()
    }

    #[test]
    fn newer_tag_wins_per_field_and_older_fills_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mp3");
        fs::write(&path, mp3_with_id3v2_and_id3v1()).unwrap();
        let path = Utf8PathBuf::from_path_buf(path).unwrap();
        let probed = probe_file(&path, false).expect("probe mp3");

        let titles = values(&probed, |s| match s {
            StandardTag::TrackTitle(v) => Some(v.to_string()),
            _ => None,
        });
        assert_eq!(
            titles,
            ["Leading ID3v2 title longer than thirty characters"]
        );

        let artists = values(&probed, |s| match s {
            StandardTag::Artist(v) => Some(v.to_string()),
            _ => None,
        });
        assert_eq!(artists, ["ID3v1 Artst"]);
    }
}
