// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tag handling that changed in MPD 0.25.

use camino::Utf8PathBuf;
use rmpd_core::song::Song;
use rmpd_library::MetadataExtractor;

fn sample(name: &str) -> Vec<u8> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/samples/");
    std::fs::read(format!("{dir}{name}")).unwrap()
}

fn extract(name: &str, content: &[u8]) -> Song {
    let dir = tempfile::tempdir().unwrap();
    let path = Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap();
    std::fs::write(&path, content).unwrap();
    MetadataExtractor::extract_from_file(&path).unwrap()
}

/// An ID3v2.3 frame with ISO-8859-1 text.
fn frame(id: &str, body: &str) -> Vec<u8> {
    let mut out = id.as_bytes().to_vec();
    out.extend((body.len() as u32 + 1).to_be_bytes());
    out.extend([0, 0, 0]);
    out.extend(body.as_bytes());
    out
}

#[test]
fn id3_release_type_and_described_comments() {
    let frames = [
        frame("TIT2", "Title"),
        frame("COMM", "engiTunNORM\0 00000A2B 00000A2B"),
        frame("COMM", "eng\0A real comment"),
        frame("TXXX", "MusicBrainz Album Type\0album"),
    ]
    .concat();
    let size = frames.len() as u32;
    let mut file = b"ID3\x03\0\0".to_vec();
    file.extend([21, 14, 7, 0].map(|shift| (size >> shift) as u8 & 0x7f));
    file.extend(frames);
    let mp3 = sample("basic.mp3");
    let audio = if mp3.starts_with(b"ID3") {
        10 + mp3[6..10].iter().fold(0, |n, b| n << 7 | usize::from(*b))
    } else {
        0
    };
    file.extend(&mp3[audio..]);

    let song = extract("a.mp3", &file);
    assert_eq!(song.tag("releasetype"), Some("album"));
    let comments: Vec<_> = song
        .tags
        .iter()
        .filter(|(key, _)| key == "comment")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(comments, ["A real comment"]);
}

/// A FLAC metadata block, never the last one.
fn block(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend(&(body.len() as u32).to_be_bytes()[1..]);
    out.extend(body);
    out
}

/// `basic.flac` with `blocks` inserted after its STREAMINFO.
fn flac_with(blocks: &[u8]) -> Vec<u8> {
    let flac = sample("basic.flac");
    let mut out = flac[..42].to_vec();
    out.extend(blocks);
    // Drop the file's own comments and cue sheet, keep the last block's flag.
    let mut pos = 42;
    loop {
        let last = flac[pos] & 0x80 != 0;
        let len = u32::from_be_bytes([0, flac[pos + 1], flac[pos + 2], flac[pos + 3]]) as usize;
        pos += 4 + len;
        if last {
            break;
        }
    }
    out.extend([0x81, 0, 0, 0]);
    out.extend(&flac[pos..]);
    out
}

#[test]
fn flac_release_type() {
    let comment = "RELEASETYPE=ep";
    let mut body = vec![0; 4];
    body.extend(1u32.to_le_bytes());
    body.extend((comment.len() as u32).to_le_bytes());
    body.extend(comment.as_bytes());
    let song = extract("a.flac", &flac_with(&block(4, &body)));
    assert_eq!(song.tag("releasetype"), Some("ep"));
}

#[test]
fn flac_cue_tracks_start_at_index_01() {
    let index = |offset: u64, number: u8| {
        let mut out = offset.to_be_bytes().to_vec();
        out.extend([number, 0, 0, 0]);
        out
    };
    let track = |offset: u64, number: u8, indices: &[Vec<u8>]| {
        let mut out = offset.to_be_bytes().to_vec();
        out.push(number);
        out.extend([0; 12 + 14]);
        out.push(indices.len() as u8);
        out.extend(indices.concat());
        out
    };
    let mut body = vec![0; 128];
    body.extend(0u64.to_be_bytes());
    body.push(0x80);
    body.extend([0; 258]);
    body.push(3);
    body.extend(track(0, 1, &[index(0, 1)]));
    // Pregap, start, and a point within the track.
    body.extend(track(
        5880,
        2,
        &[index(0, 0), index(5880, 1), index(11760, 2)],
    ));
    body.extend(track(588 * 74, 170, &[]));

    let dir = tempfile::tempdir().unwrap();
    let path = Utf8PathBuf::from_path_buf(dir.path().join("a.flac")).unwrap();
    std::fs::write(&path, flac_with(&block(5, &body))).unwrap();
    let duration = MetadataExtractor::extract_from_file(&path)
        .unwrap()
        .duration;
    let tracks = rmpd_library::embedded_cue::read_embedded_cue_tracks(&path, duration).unwrap();
    let rate = 44100.0;
    let starts: Vec<_> = tracks.iter().map(|t| (t.start * rate).round()).collect();
    assert_eq!(starts, [0.0, 11760.0]);
}
