// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use symphonia_core::errors::{Error, SeekErrorKind};
use symphonia_core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia_core::io::{MediaSource, MediaSourceStream};
use symphonia_core::meta::RawValue;
use symphonia_core::units::Timestamp;

use super::MkvReader;

/// Whether the invented file carries cues and, if so, their relative positions.
#[derive(Clone, Copy)]
enum Cues {
    /// No Cues element.
    None,
    /// Cues with time and cluster position only.
    WithoutRelative,
    /// Cues with a relative block position too, as ffmpeg writes them.
    WithRelative,
    /// Cues with the relative position of the block in the middle of each cluster.
    WithRelativeInTheMiddle,
}

/// How an invented file is laid out.
#[derive(Clone, Copy)]
struct Layout {
    /// Number of clusters.
    clusters: usize,
    /// Cues flavour.
    cues: Cues,
    /// Number of equal frames in one laced block, or one for no lacing.
    laces: usize,
    /// Sample rate in hertz; one millisecond is this many frames.
    rate: u32,
    /// Number of channels.
    channels: u16,
    /// Timestamp scale in nanoseconds.
    timestamp_scale: u64,
}

/// The bytes of one invented file and its cluster size in bytes.
struct InventedFile {
    /// File bytes.
    bytes: Vec<u8>,
    /// Length of one whole cluster element.
    cluster_bytes: usize,
}

/// Wraps an EBML element with an eight-byte size.
fn ebml(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.push(0x01);
    let size = payload.len() as u64;
    for shift in (0..7).rev() {
        out.push(((size >> (shift * 8)) & 0xff) as u8);
    }
    out.extend_from_slice(payload);
    out
}

/// Encodes an EBML unsigned integer element.
fn ebml_uint(id: &[u8], value: u64) -> Vec<u8> {
    let mut payload: Vec<u8> = Vec::new();
    let mut started = false;
    for shift in (0..8).rev() {
        let byte = ((value >> (shift * 8)) & 0xff) as u8;
        if byte != 0 || started || shift == 0 {
            started = true;
            payload.push(byte);
        }
    }
    ebml(id, &payload)
}

/// Encodes an EBML string element.
fn ebml_string(id: &[u8], text: &str) -> Vec<u8> {
    ebml(id, text.as_bytes())
}

/// Encodes an EBML unsigned integer with a fixed byte width.
fn ebml_uint_fixed(id: &[u8], value: u64, width: usize) -> Vec<u8> {
    let mut payload: Vec<u8> = vec![0; width];
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte = ((value >> ((width - 1 - index) * 8)) & 0xff) as u8;
    }
    ebml(id, &payload)
}

/// Encodes an EBML float element.
fn ebml_float(id: &[u8], value: f64) -> Vec<u8> {
    ebml(id, &value.to_be_bytes())
}

/// Builds one SimpleBlock payload for `track_num` with optional fixed-size lacing.
fn block_bytes_for(track_num: u8, relative_ms: i16, laces: usize, frame_bytes: &[u8]) -> Vec<u8> {
    let mut payload: Vec<u8> = vec![0x80 | track_num];
    payload.extend_from_slice(&relative_ms.to_be_bytes());
    if laces == 1 {
        payload.push(0x80);
    }
    else {
        payload.push(0x84);
        payload.push((laces - 1) as u8);
    }
    for _ in 0..laces {
        payload.extend_from_slice(frame_bytes);
    }
    ebml(&[0xA3], &payload)
}

/// Builds one SimpleBlock payload for track 1 with optional fixed-size lacing.
fn block_bytes(relative_ms: i16, laces: usize, frame_bytes: &[u8]) -> Vec<u8> {
    block_bytes_for(1, relative_ms, laces, frame_bytes)
}

/// Builds one BlockGroup without a BlockDuration for `track_num`.
fn block_group_bytes_for(
    track_num: u8,
    relative_ms: i16,
    laces: usize,
    frame_bytes: &[u8],
) -> Vec<u8> {
    let mut payload: Vec<u8> = vec![0x80 | track_num];
    payload.extend_from_slice(&relative_ms.to_be_bytes());
    if laces == 1 {
        payload.push(0x80);
    }
    else {
        payload.push(0x84);
        payload.push((laces - 1) as u8);
    }
    for _ in 0..laces {
        payload.extend_from_slice(frame_bytes);
    }
    let block = ebml(&[0xA1], &payload);
    ebml(&[0xA0], &block)
}

/// Builds the Cues element with one point for each cluster, or nothing when the file has none.
/// `first_cluster` is the place in the segment where the first cluster starts.
fn cues_element(
    cues: Cues,
    clusters: &[Vec<u8>],
    first_blocks: &[usize],
    first_cluster: usize,
) -> Vec<u8> {
    if matches!(cues, Cues::None) {
        return Vec::new();
    }
    let mut cues_body: Vec<u8> = Vec::new();
    let mut cluster_offset = first_cluster;
    for (index, (cluster, first_block)) in clusters.iter().zip(first_blocks).enumerate() {
        let mut positions = ebml_uint(&[0xF7], 1);
        positions.extend(ebml_uint_fixed(&[0xF1], cluster_offset as u64, 4));
        if matches!(cues, Cues::WithRelative | Cues::WithRelativeInTheMiddle) {
            positions.extend(ebml_uint_fixed(&[0xF0], *first_block as u64, 4));
        }
        let in_cluster = if matches!(cues, Cues::WithRelativeInTheMiddle) { 500 } else { 0 };
        let mut point = ebml_uint_fixed(&[0xB3], (index * 1000 + in_cluster) as u64, 4);
        point.extend(ebml(&[0xB7], &positions));
        cues_body.extend(ebml(&[0xBB], &point));
        cluster_offset += cluster.len();
    }
    ebml(&[0x1C, 0x53, 0xBB, 0x6B], &cues_body)
}

/// Builds an invented Matroska file from `layout`.
fn build(layout: Layout) -> InventedFile {
    build_with_extra(layout, &[])
}

/// Builds an invented Matroska file with extra segment elements from `extra`.
fn build_with_extra(layout: Layout, extra: &[u8]) -> InventedFile {
    build_full(layout, extra, None)
}

/// Builds an invented Matroska file with a second sound track whose frames lie `offset` ticks after the first.
fn build_two_tracks(layout: Layout, offset: i16) -> InventedFile {
    build_full(layout, &[], Some(offset))
}

/// Builds an invented Matroska file whose blocks are BlockGroups without a BlockDuration.
fn build_block_groups(layout: Layout) -> InventedFile {
    build_full_style(layout, &[], None, true)
}

/// Builds an invented Matroska file with extra elements and an optional second track.
fn build_full(layout: Layout, extra: &[u8], second_offset: Option<i16>) -> InventedFile {
    build_full_style(layout, extra, second_offset, false)
}

/// Builds an invented Matroska file with a second track whose frames have `second_scale` times the bytes.
fn build_two_tracks_large(layout: Layout, offset: i16, second_scale: usize) -> InventedFile {
    build_full_scaled(layout, &[], Some(offset), false, second_scale)
}

/// Builds an invented Matroska file with extra elements, an optional second track, and a block style.
fn build_full_style(
    layout: Layout,
    extra: &[u8],
    second_offset: Option<i16>,
    groups: bool,
) -> InventedFile {
    build_full_scaled(layout, extra, second_offset, groups, 1)
}

/// Builds an invented Matroska file with a possibly larger frame on the second track.
fn build_full_scaled(
    layout: Layout,
    extra: &[u8],
    second_offset: Option<i16>,
    groups: bool,
    second_scale: usize,
) -> InventedFile {
    let frame_bytes: Vec<u8> =
        vec![0_u8; (layout.rate as usize / 100) * usize::from(layout.channels) * 2];
    let second_frame_bytes: Vec<u8> = vec![0_u8; frame_bytes.len() * second_scale];
    let blocks_per_cluster = 100 / layout.laces;
    let mut header = ebml(&[0x1A, 0x45, 0xDF, 0xA3], &{
        let mut body = ebml_uint(&[0x42, 0x86], 1);
        body.extend(ebml_uint(&[0x42, 0xF7], 1));
        body.extend(ebml_uint(&[0x42, 0xF2], 4));
        body.extend(ebml_uint(&[0x42, 0xF3], 8));
        body.extend(ebml_string(&[0x42, 0x82], "matroska"));
        body.extend(ebml_uint(&[0x42, 0x87], 4));
        body.extend(ebml_uint(&[0x42, 0x85], 2));
        body
    });
    let mut info_body = ebml_uint(&[0x2A, 0xD7, 0xB1], layout.timestamp_scale);
    info_body.extend(ebml_string(&[0x4D, 0x80], "test"));
    info_body.extend(ebml_string(&[0x57, 0x41], "test"));
    info_body.extend(ebml_float(&[0x44, 0x89], (layout.clusters * 1000) as f64));
    let info = ebml(&[0x15, 0x49, 0xA9, 0x66], &info_body);
    let track_element = |number: u64| {
        let mut track_body = ebml_uint(&[0xD7], number);
        track_body.extend(ebml_uint(&[0x73, 0xC5], number));
        track_body.extend(ebml_uint(&[0x83], 2));
        track_body.extend(ebml_string(&[0x86], "A_PCM/INT/LIT"));
        track_body.extend(ebml_uint(&[0x23, 0xE3, 0x83], 10 * layout.timestamp_scale));
        let mut audio_body = ebml_float(&[0xB5], f64::from(layout.rate));
        audio_body.extend(ebml_uint(&[0x9F], u64::from(layout.channels)));
        audio_body.extend(ebml_uint(&[0x62, 0x64], 16));
        track_body.extend(ebml(&[0xE1], &audio_body));
        ebml(&[0xAE], &track_body)
    };
    let mut tracks_body = track_element(1);
    if second_offset.is_some() {
        tracks_body.extend(track_element(2));
    }
    let tracks = ebml(&[0x16, 0x54, 0xAE, 0x6B], &tracks_body);
    let mut clusters: Vec<Vec<u8>> = Vec::new();
    let mut cluster_first_blocks: Vec<usize> = Vec::new();
    let mut cluster_bytes = 0;
    for cluster_index in 0..layout.clusters {
        let timestamp = ebml_uint(&[0xE7], (cluster_index * 1000) as u64);
        cluster_first_blocks.push(timestamp.len());
        let mut cluster_body = timestamp;
        for block_index in 0..blocks_per_cluster {
            let relative = (block_index * 10 * layout.laces) as i16;
            if matches!(layout.cues, Cues::WithRelativeInTheMiddle) && relative == 500 {
                cluster_first_blocks[cluster_index] = cluster_body.len();
            }
            let block = if groups {
                block_group_bytes_for(1, relative, layout.laces, &frame_bytes)
            }
            else {
                block_bytes(relative, layout.laces, &frame_bytes)
            };
            cluster_body.extend(block);
            if let Some(offset) = second_offset {
                cluster_body.extend(block_bytes_for(
                    2,
                    relative + offset,
                    layout.laces,
                    &second_frame_bytes,
                ));
            }
        }
        let cluster = ebml(&[0x1F, 0x43, 0xB6, 0x75], &cluster_body);
        cluster_bytes = cluster.len();
        clusters.push(cluster);
    }
    // Every number in the cues has a fixed width, so a first pass gives their length.
    let cues_length = cues_element(layout.cues, &clusters, &cluster_first_blocks, 0).len();
    let first_cluster = info.len() + tracks.len() + extra.len() + cues_length;
    let cues = cues_element(layout.cues, &clusters, &cluster_first_blocks, first_cluster);
    let mut segment_body = info;
    segment_body.extend_from_slice(&tracks);
    segment_body.extend_from_slice(extra);
    segment_body.extend_from_slice(&cues);
    for cluster in clusters {
        segment_body.extend_from_slice(&cluster);
    }
    header.extend(ebml(&[0x18, 0x53, 0x80, 0x67], &segment_body));
    InventedFile { bytes: header, cluster_bytes }
}

/// A byte stream that counts how many bytes were read from it.
struct CountedSource {
    bytes: Vec<u8>,
    position: usize,
    read_bytes: Arc<AtomicUsize>,
}

impl Read for CountedSource {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let left = self.bytes.len().saturating_sub(self.position);
        let count = left.min(into.len());
        into[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
        self.position += count;
        self.read_bytes.fetch_add(count, Ordering::Relaxed);
        Ok(count)
    }
}

impl Seek for CountedSource {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => at as i64,
            SeekFrom::Current(by) => self.position as i64 + by,
            SeekFrom::End(by) => self.bytes.len() as i64 + by,
        };
        self.position = usize::try_from(next.max(0)).unwrap_or(self.bytes.len());
        Ok(self.position as u64)
    }
}

impl MediaSource for CountedSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }
}

/// Opens invented bytes as a Matroska reader.
fn open(source: CountedSource) -> MkvReader<'static> {
    let stream = MediaSourceStream::new(Box::new(source), Default::default());
    MkvReader::try_new(stream, FormatOptions::default()).expect("the invented file opens")
}

/// Opens invented bytes from a slice.
fn open_bytes(bytes: &[u8]) -> MkvReader<'static> {
    open(CountedSource {
        bytes: bytes.to_vec(),
        position: 0,
        read_bytes: Arc::new(AtomicUsize::new(0)),
    })
}

/// Reads packets after a seek at `place` and checks the landing and the order of packets.
fn read_from_place(reader: &mut MkvReader<'_>, place: i64) {
    let mut previous: Option<i64> = None;
    loop {
        let Some(packet) = reader.next_packet().expect("a packet or the end")
        else {
            break;
        };
        if packet.track_id != 1 {
            continue;
        }
        let pts = packet.pts.get();
        let duration = packet.dur.get() as i64;
        assert!(pts <= place, "a packet at {pts} lies after the place {place}");
        if let Some(last) = previous {
            assert!(pts > last, "packets go back from {last} to {pts}");
        }
        previous = Some(pts);
        if pts <= place && pts + duration > place {
            return;
        }
    }
    panic!("no packet covers the place {place}");
}

/// Seeks a fresh reader and checks that it lands at or before `place`.
fn seek_and_check(file: &[u8], place: i64) {
    let mut reader = open_bytes(file);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 1 })
        .expect("the seek lands");
    assert!(landed.actual_ts.get() <= place, "landed at {} for {place}", landed.actual_ts.get());
    read_from_place(&mut reader, place);
}

#[test]
fn cues_with_relative_positions_land_at_or_before_each_place() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::WithRelative,
        laces: 1,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    for place in [500, 2000, 1990, 5500] {
        seek_and_check(&file, place);
    }
}

#[test]
fn frames_after_a_cue_inside_a_cluster_have_their_own_times() {
    let layout = sound_layout(Cues::WithRelativeInTheMiddle);
    let end = (layout.clusters * 1000) as i64;
    let file = build(layout).bytes;
    for place in [2_500, 2_700, 2_990, 3_200, 3_500] {
        let mut reader = open_bytes(&file);
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 1 })
            .expect("the seek lands")
            .actual_ts
            .get();
        assert!(landed <= place && place - landed <= 10, "asked for {place}, landed at {landed}");
        let mut times = Vec::new();
        while let Some(packet) = reader.next_packet().expect("packet") {
            times.push(packet.pts.get());
        }
        let expected: Vec<i64> = (landed..end).step_by(10).collect();
        assert_eq!(times, expected, "the frames after a seek to {place}");
    }
}

#[test]
fn cues_land_with_timestamp_scales_other_than_one_millisecond() {
    for timestamp_scale in [22_675, 20_833] {
        for cues in [Cues::WithRelative, Cues::WithoutRelative] {
            let layout =
                Layout { clusters: 6, cues, laces: 1, rate: 1000, channels: 1, timestamp_scale };
            let file = build(layout).bytes;
            for place in [500, 2000, 1990, 5500] {
                seek_and_check(&file, place);
            }
        }
    }
}

#[test]
fn a_seek_drops_frames_queued_before_it() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::WithoutRelative,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    let mut reader = open_bytes(&file);
    let first = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(1500), track_id: 1 })
        .expect("the first seek lands");
    assert!(first.actual_ts.get() <= 1500, "landed at {}", first.actual_ts.get());
    let packet = reader.next_packet().expect("a packet").expect("a packet");
    assert!(packet.pts.get() <= 1500, "the packet at {} lies after the place", packet.pts.get());
    let second = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(500), track_id: 1 })
        .expect("the second seek lands");
    assert!(second.actual_ts.get() <= 500, "landed at {}", second.actual_ts.get());
    read_from_place(&mut reader, 500);
}

/// Reads every packet until the reader answers that nothing is left.
fn drain(reader: &mut MkvReader<'_>) {
    while reader.next_packet().expect("a packet or the end").is_some() {}
}

#[test]
fn places_land_after_reading_to_the_end() {
    for cues in [Cues::WithRelative, Cues::WithoutRelative, Cues::None] {
        let layout = Layout {
            clusters: 6,
            cues,
            laces: 1,
            rate: 1000,
            channels: 1,
            timestamp_scale: 1_000_000,
        };
        let file = build(layout).bytes;
        let mut reader = open_bytes(&file);
        drain(&mut reader);
        for place in [500, 2000, 1990, 5500] {
            let landed = reader
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 1 },
                )
                .expect("the seek after the end lands");
            assert!(
                landed.actual_ts.get() <= place,
                "landed at {} for {place}",
                landed.actual_ts.get()
            );
            read_from_place(&mut reader, place);
            drain(&mut reader);
        }
    }
}

#[test]
fn a_place_after_the_end_is_refused_and_seeking_still_works() {
    for cues in [Cues::WithRelative, Cues::WithoutRelative, Cues::None] {
        let layout = Layout {
            clusters: 6,
            cues,
            laces: 1,
            rate: 1000,
            channels: 1,
            timestamp_scale: 1_000_000,
        };
        let file = build(layout).bytes;
        let mut reader = open_bytes(&file);
        drain(&mut reader);
        let refused = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(7000), track_id: 1 });
        assert!(
            matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
            "a place after the end answered {refused:?}"
        );
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(500), track_id: 1 })
            .expect("the seek after a refused place lands");
        assert!(landed.actual_ts.get() <= 500, "landed at {}", landed.actual_ts.get());
        read_from_place(&mut reader, 500);
    }
}

#[test]
fn a_laced_block_seeks_back_after_the_end() {
    let layout = Layout {
        clusters: 4,
        cues: Cues::WithRelative,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    let mut reader = open_bytes(&file);
    drain(&mut reader);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(1500), track_id: 1 })
        .expect("the seek after the end lands");
    assert!(landed.actual_ts.get() <= 1500, "landed at {}", landed.actual_ts.get());
    read_from_place(&mut reader, 1500);
}

#[test]
fn a_middle_seek_with_cues_reads_only_a_few_clusters() {
    let layout = Layout {
        clusters: 64,
        cues: Cues::WithRelative,
        laces: 1,
        rate: 48_000,
        channels: 2,
        timestamp_scale: 1_000_000,
    };
    let invented = build(layout);
    let read_bytes = Arc::new(AtomicUsize::new(0));
    let source =
        CountedSource { bytes: invented.bytes, position: 0, read_bytes: Arc::clone(&read_bytes) };
    let mut reader = open(source);
    drain(&mut reader);
    read_bytes.store(0, Ordering::Relaxed);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(32_500), track_id: 1 })
        .expect("the middle seek after the end lands");
    assert!(landed.actual_ts.get() <= 32_500, "landed at {}", landed.actual_ts.get());
    let read = read_bytes.load(Ordering::Relaxed);
    assert!(
        read <= 8 * invented.cluster_bytes,
        "read {read} bytes for a {}-byte cluster",
        invented.cluster_bytes
    );
}

#[test]
fn a_refused_seek_keeps_queued_frames() {
    let layout = Layout {
        clusters: 4,
        cues: Cues::WithRelative,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    let mut reader = open_bytes(&file);
    reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(1500), track_id: 1 })
        .expect("the first seek lands");
    let packet = reader.next_packet().expect("a packet").expect("a packet");
    let mut reference = open_bytes(&file);
    reference
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(1500), track_id: 1 })
        .expect("the reference seek lands");
    let before = reference.next_packet().expect("a packet").expect("a packet");
    let expected = reference.next_packet().expect("a packet").expect("a packet");
    assert_eq!(packet.pts.get(), before.pts.get());
    let refused = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(7000), track_id: 1 });
    assert!(
        matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
        "a place after the end answered {refused:?}"
    );
    let after = reader.next_packet().expect("a packet").expect("a packet");
    assert_eq!(after.pts.get(), expected.pts.get(), "a queued frame was dropped by a refused seek");
}

/// Reads track 1 packets until one starts at or after `place`.
fn read_until(reader: &mut MkvReader<'_>, place: i64) {
    loop {
        let packet = reader.next_packet().expect("a packet or the end").expect("a packet");
        if packet.track_id == 1 && packet.pts.get() >= place {
            return;
        }
    }
}

/// Seeks an open reader and checks that it lands at or before `place` and reads on from there.
fn seek_and_read(reader: &mut MkvReader<'_>, place: i64) {
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 1 })
        .expect("the seek lands");
    assert!(landed.actual_ts.get() <= place, "landed at {} for {place}", landed.actual_ts.get());
    read_from_place(reader, place);
}

fn seeking_back_without_usable_cues_lands(file: &[u8]) {
    let mut reader = open_bytes(file);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 500);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 2490);
    seek_and_read(&mut reader, 3500);
}

#[test]
fn seeking_back_without_cues_lands_at_or_before_the_place() {
    let file = build(sound_layout(Cues::None)).bytes;
    seeking_back_without_usable_cues_lands(&file);
}

#[test]
fn seeking_back_with_incomplete_cues_lands_at_or_before_the_place() {
    let mut file = build(sound_layout(Cues::WithoutRelative)).bytes;
    void_all(&mut file, &[0xb3]);
    seeking_back_without_usable_cues_lands(&file);
}

#[test]
fn a_place_before_the_first_usable_cue_starts_from_the_first_cluster() {
    let mut file = build(sound_layout(Cues::WithRelative)).bytes;
    void_first_n(&mut file, &[0xb3], 2);
    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 500);
}

#[test]
fn a_laced_block_seeks_back_and_forward_without_cues() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::None,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 1500);

    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2495);
    seek_and_read(&mut reader, 2515);
}

#[test]
fn seeking_to_the_last_frame_seen_lands_at_that_frame() {
    let file = build(sound_layout(Cues::None)).bytes;
    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 2500);
}

#[test]
fn seeking_inside_the_last_frame_seen_lands_at_or_before_it() {
    let file = build(sound_layout(Cues::None)).bytes;
    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2500);
    seek_and_read(&mut reader, 2505);
}

#[test]
fn a_queued_laced_frame_before_the_last_seen_frame_answers_without_reading() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::None,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = build(layout).bytes;
    let read_bytes = Arc::new(AtomicUsize::new(0));
    let source = CountedSource { bytes: file, position: 0, read_bytes: Arc::clone(&read_bytes) };
    let mut reader = open(source);
    read_until(&mut reader, 2445);
    read_bytes.store(0, Ordering::Relaxed);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(2465), track_id: 1 })
        .expect("the seek lands");
    assert_eq!(landed.actual_ts.get(), 2460, "landed at {}", landed.actual_ts.get());
    let read = read_bytes.load(Ordering::Relaxed);
    assert_eq!(read, 0, "read {read} bytes for a queued frame");
    read_from_place(&mut reader, 2465);
}

#[test]
fn a_forward_seek_without_cues_from_the_middle_does_not_reread_clusters() {
    let layout = Layout {
        clusters: 64,
        cues: Cues::None,
        laces: 1,
        rate: 48_000,
        channels: 2,
        timestamp_scale: 1_000_000,
    };
    let invented = build(layout);
    let read_bytes = Arc::new(AtomicUsize::new(0));
    let source =
        CountedSource { bytes: invented.bytes, position: 0, read_bytes: Arc::clone(&read_bytes) };
    let mut reader = open(source);
    read_until(&mut reader, 32_500);
    seek_and_read(&mut reader, 500);
    read_until(&mut reader, 32_500);
    read_bytes.store(0, Ordering::Relaxed);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(45_000), track_id: 1 })
        .expect("the forward seek lands");
    assert!(landed.actual_ts.get() <= 45_000, "landed at {}", landed.actual_ts.get());
    let read = read_bytes.load(Ordering::Relaxed);
    assert!(
        read <= 20 * invented.cluster_bytes,
        "read {read} bytes for a {}-byte cluster",
        invented.cluster_bytes
    );
}

#[test]
fn a_second_track_further_on_does_not_cloud_the_decision() {
    let layout = Layout {
        clusters: 64,
        cues: Cues::None,
        laces: 1,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let invented = build_two_tracks(layout, 500);
    let read_bytes = Arc::new(AtomicUsize::new(0));
    let source =
        CountedSource { bytes: invented.bytes, position: 0, read_bytes: Arc::clone(&read_bytes) };
    let mut reader = open(source);
    read_until(&mut reader, 32_500);
    seek_and_read(&mut reader, 500);
    read_until(&mut reader, 32_500);
    read_bytes.store(0, Ordering::Relaxed);
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(32_800), track_id: 1 })
        .expect("the forward seek lands");
    assert!(landed.actual_ts.get() <= 32_800, "landed at {}", landed.actual_ts.get());
    let read = read_bytes.load(Ordering::Relaxed);
    assert!(
        read <= 16 * invented.cluster_bytes,
        "read {read} bytes for a {}-byte cluster",
        invented.cluster_bytes
    );
}

#[test]
fn a_seek_near_the_end_holds_only_frames_between_sound_frames() {
    let layout = Layout {
        clusters: 32,
        cues: Cues::None,
        laces: 1,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let frames_in_two_clusters = 2 * 2 * 100;
    for with_default_duration in [false, true] {
        let mut file = build_two_tracks_large(layout, 500, 32).bytes;
        if !with_default_duration {
            file = without_default_duration(file);
        }
        let mut reader = open_bytes(&file);
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(31_495), track_id: 1 })
            .expect("the seek lands");
        assert_eq!(landed.actual_ts.get(), 31_490);
        let held = reader.held_frames_peak();
        assert!(
            held < frames_in_two_clusters,
            "held {held} frames with default duration {with_default_duration}, for {frames_in_two_clusters} in two clusters"
        );
    }
}

fn vint_len(first: u8) -> usize {
    let mut mask = 0x80u8;
    let mut len = 1;
    while first & mask == 0 && len < 8 {
        mask >>= 1;
        len += 1;
    }
    len
}

fn vint_value(bytes: &[u8]) -> u64 {
    let len = vint_len(bytes[0]);
    let mut value = u64::from(bytes[0]) & u64::from(((1u16 << (8 - len)) - 1) as u8);
    for byte in &bytes[1..len] {
        value = (value << 8) | u64::from(*byte);
    }
    value
}

fn is_master(id: &[u8]) -> bool {
    matches!(
        id,
        [0x1a, 0x45, 0xdf, 0xa3]
            | [0x18, 0x53, 0x80, 0x67]
            | [0x15, 0x49, 0xa9, 0x66]
            | [0x16, 0x54, 0xae, 0x6b]
            | [0xae]
            | [0xe1]
            | [0xe0]
            | [0x11, 0x4d, 0x9b, 0x74]
            | [0x4d, 0xbb]
            | [0x1c, 0x53, 0xbb, 0x6b]
            | [0xbb]
            | [0xb7]
            | [0x12, 0x54, 0xc3, 0x67]
            | [0x73, 0x73]
            | [0x67, 0xc8]
            | [0x63, 0xc0]
            | [0x19, 0x41, 0xa4, 0x69]
            | [0x61, 0xa7]
            | [0x10, 0x43, 0xa7, 0x70]
            | [0x45, 0xb9]
            | [0xb6]
            | [0x80]
            | [0x45, 0x20]
            | [0xa0]
    )
}

fn void_in_range(data: &mut [u8], start: usize, end: usize, target: &[u8], all: bool) -> bool {
    let mut pos = start;
    let mut found = false;
    while pos < end {
        let id_len = vint_len(data[pos]);
        if pos + id_len > end {
            break;
        }
        let id = data[pos..pos + id_len].to_vec();
        if pos + id_len >= end {
            break;
        }
        let size_len = vint_len(data[pos + id_len]);
        if pos + id_len + size_len > end {
            break;
        }
        let size = vint_value(&data[pos + id_len..pos + id_len + size_len]) as usize;
        let data_start = pos + id_len + size_len;
        let next = data_start + size;
        if next > end {
            break;
        }
        if id == target {
            let total = next - pos;
            assert!(total >= 9, "element too small to void");
            data[pos] = 0xec;
            data[pos + 1] = 0x01;
            let payload = (total - 9) as u64;
            for index in 0..7 {
                data[pos + 2 + index] = ((payload >> ((6 - index) * 8)) & 0xff) as u8;
            }
            for byte in &mut data[pos + 9..next] {
                *byte = 0;
            }
            found = true;
            if !all {
                return true;
            }
        }
        else if is_master(&id) {
            if void_in_range(data, data_start, next, target, all) {
                found = true;
                if !all {
                    return true;
                }
            }
        }
        pos = next;
    }
    found
}

fn void_all(bytes: &mut [u8], id: &[u8]) {
    assert!(void_in_range(bytes, 0, bytes.len(), id, true), "element to void not found");
}

fn void_first_n(bytes: &mut [u8], id: &[u8], count: usize) {
    for _ in 0..count {
        assert!(void_in_range(bytes, 0, bytes.len(), id, false), "element to void not found");
    }
}

fn sound_layout(cues: Cues) -> Layout {
    Layout { clusters: 6, cues, laces: 1, rate: 1000, channels: 1, timestamp_scale: 1_000_000 }
}

fn without_default_duration(mut bytes: Vec<u8>) -> Vec<u8> {
    void_all(&mut bytes, &[0x23, 0xE3, 0x83]);
    bytes
}

fn seek_and_read_without_duration(reader: &mut MkvReader<'_>, place: i64, landed: i64) {
    let result = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 1 })
        .expect("the seek lands");
    assert_eq!(result.actual_ts.get(), landed, "landed at {} for {place}", result.actual_ts.get());
    assert!(landed <= place, "landed at {landed} after {place}");
    let packet = reader.next_packet().expect("a packet").expect("a packet");
    assert_eq!(packet.track_id, 1);
    assert_eq!(packet.pts.get(), landed);
    assert_eq!(packet.dur.get(), 0, "a durationless frame keeps its zero duration");
}

#[test]
fn simple_blocks_without_duration_land_at_or_before_the_place() {
    let file = without_default_duration(build(sound_layout(Cues::None)).bytes);
    for (place, landed) in [(5, 0), (505, 500), (510, 510), (5995, 5990), (6000, 5990)] {
        let mut reader = open_bytes(&file);
        seek_and_read_without_duration(&mut reader, place, landed);
    }
    let mut reader = open_bytes(&file);
    let refused = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(6001), track_id: 1 });
    assert!(
        matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
        "a place after the known end answered {refused:?}"
    );
}

#[test]
fn laced_blocks_without_duration_land_at_or_before_the_place() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::None,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = without_default_duration(build(layout).bytes);
    for (place, landed) in [(5, 0), (45, 40), (505, 480), (5995, 5960)] {
        let mut reader = open_bytes(&file);
        seek_and_read_without_duration(&mut reader, place, landed);
    }
}

#[test]
fn block_groups_without_duration_land_at_or_before_the_place() {
    let file = without_default_duration(build_block_groups(sound_layout(Cues::None)).bytes);
    for (place, landed) in [(5, 0), (505, 500), (510, 510), (5995, 5990)] {
        let mut reader = open_bytes(&file);
        seek_and_read_without_duration(&mut reader, place, landed);
    }
}

#[test]
fn blocks_without_duration_seek_with_and_without_cues() {
    for cues in [Cues::None, Cues::WithoutRelative, Cues::WithRelative] {
        let mut layout = sound_layout(cues);
        layout.clusters = 4;
        let file = without_default_duration(build(layout).bytes);
        for (place, landed) in [(5, 0), (2505, 2500), (2510, 2510), (3995, 3990)] {
            let mut reader = open_bytes(&file);
            seek_and_read_without_duration(&mut reader, place, landed);
        }
    }
}

#[test]
fn two_tracks_without_duration_do_not_confuse_the_seek() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::None,
        laces: 1,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = without_default_duration(build_two_tracks(layout, 500).bytes);
    let mut reader = open_bytes(&file);
    seek_and_read_without_duration(&mut reader, 2505, 2500);
    let other = reader.next_packet().expect("a packet").expect("a packet");
    assert_eq!(other.track_id, 2, "the other track's queued frame was lost");
    assert_eq!(other.pts.get(), 3000);
}

#[test]
fn a_refused_seek_without_duration_keeps_everything() {
    let layout = Layout {
        clusters: 6,
        cues: Cues::None,
        laces: 4,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    };
    let file = without_default_duration(build(layout).bytes);
    let mut reader = open_bytes(&file);
    read_until(&mut reader, 2440);
    seek_and_read_without_duration(&mut reader, 2445, 2440);
    let refused = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(7000), track_id: 1 });
    assert!(
        matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
        "a place after the end answered {refused:?}"
    );
    for _ in 0..4 {
        let packet = reader.next_packet().expect("a packet").expect("a packet");
        assert_eq!(packet.pts.get(), 2480, "the refused seek lost the queued frame");
        assert_eq!(packet.dur.get(), 0);
    }
    let next = reader.next_packet().expect("a packet").expect("a packet");
    assert_eq!(next.pts.get(), 2520);
}

#[test]
fn blocks_without_duration_seek_in_an_unknown_size_segment() {
    let mut bytes = build(sound_layout_unknown(4)).bytes;
    void_all(&mut bytes, &[0x23, 0xE3, 0x83]);
    patch_size_unknown(&mut bytes, &[0x18, 0x53, 0x80, 0x67]);
    let mut reader = open_bytes(&bytes);
    drain(&mut reader);
    seek_and_read_without_duration(&mut reader, 3995, 3990);
    let refused = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(7000), track_id: 1 });
    assert!(
        matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
        "a place after the end answered {refused:?}"
    );
    assert!(reader.next_packet().expect("the end repeats").is_none());
}

#[test]
fn blocks_without_duration_and_unknown_end_land_on_the_last_frame() {
    let mut bytes = without_default_duration(build(sound_layout(Cues::None)).bytes);
    void_all(&mut bytes, &[0x44, 0x89]);
    let mut reader = open_bytes(&bytes);
    seek_and_read_without_duration(&mut reader, 7000, 5990);
}

fn opens_and_sounds(bytes: &[u8]) {
    let mut reader = open_bytes(bytes);
    let mut packets = 0;
    while let Some(packet) = reader.next_packet().expect("a packet or the end") {
        if packet.track_id == 1 {
            packets += 1;
        }
    }
    assert!(packets > 0, "no sound packet came");
}

#[test]
fn mkv_track_without_uid_opens_and_sounds() {
    let mut file = build(sound_layout(Cues::None)).bytes;
    void_all(&mut file, &[0x73, 0xc5]);
    opens_and_sounds(&file);
}

#[test]
fn mkv_seek_without_id_opens_and_sounds() {
    let seek_body = ebml_uint(&[0x53, 0xac], 0);
    let seek_head = ebml(&[0x11, 0x4d, 0x9b, 0x74], &ebml(&[0x4d, 0xbb], &seek_body));
    let file = build_with_extra(sound_layout(Cues::None), &seek_head).bytes;
    opens_and_sounds(&file);
}

#[test]
fn mkv_seek_without_position_opens_and_sounds() {
    let seek_body = ebml(&[0x53, 0xab], &[0x15, 0x49, 0xa9, 0x66]);
    let seek_head = ebml(&[0x11, 0x4d, 0x9b, 0x74], &ebml(&[0x4d, 0xbb], &seek_body));
    let file = build_with_extra(sound_layout(Cues::None), &seek_head).bytes;
    opens_and_sounds(&file);
}

fn cue_seek_lands(bytes: &[u8]) {
    opens_and_sounds(bytes);
    seek_and_check(bytes, 1500);
}

#[test]
fn mkv_cue_without_time_opens_and_seeks() {
    let mut file = build(sound_layout(Cues::WithoutRelative)).bytes;
    void_all(&mut file, &[0xb3]);
    cue_seek_lands(&file);
}

#[test]
fn mkv_cue_without_positions_opens_and_seeks() {
    let mut file = build(sound_layout(Cues::WithoutRelative)).bytes;
    void_all(&mut file, &[0xb7]);
    cue_seek_lands(&file);
}

#[test]
fn mkv_cue_position_without_track_opens_and_seeks() {
    let mut file = build(sound_layout(Cues::WithoutRelative)).bytes;
    void_all(&mut file, &[0xf7]);
    cue_seek_lands(&file);
}

#[test]
fn mkv_cue_position_without_position_opens_and_seeks() {
    let mut file = build(sound_layout(Cues::WithoutRelative)).bytes;
    void_all(&mut file, &[0xf1]);
    cue_seek_lands(&file);
}

fn tags_extra(tag_body: &[u8]) -> Vec<u8> {
    ebml(&[0x12, 0x54, 0xc3, 0x67], &ebml(&[0x73, 0x73], &ebml(&[0x67, 0xc8], tag_body)))
}

#[test]
fn mkv_tag_without_name_opens_and_sounds() {
    let extra = tags_extra(&ebml_string(&[0x44, 0x87], "Invented value"));
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    opens_and_sounds(&file);
}

fn attachment_extra(file_body: &[u8]) -> Vec<u8> {
    ebml(&[0x19, 0x41, 0xa4, 0x69], &ebml(&[0x61, 0xa7], file_body))
}

#[test]
fn mkv_attachment_without_uid_opens_and_sounds() {
    let mut body = ebml_string(&[0x46, 0x6e], "invented.txt");
    body.extend(ebml_string(&[0x46, 0x60], "text/plain"));
    body.extend(ebml(&[0x46, 0x5c], b"invented attachment"));
    let extra = attachment_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    let reader = open_bytes(&file);
    assert_eq!(reader.attachments().len(), 1);
    opens_and_sounds(&file);
}

#[test]
fn mkv_attachment_without_name_opens_and_sounds() {
    let mut body = ebml_uint(&[0x46, 0xae], 3);
    body.extend(ebml_string(&[0x46, 0x60], "text/plain"));
    body.extend(ebml(&[0x46, 0x5c], b"invented attachment"));
    let extra = attachment_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    let reader = open_bytes(&file);
    assert!(reader.attachments().is_empty());
    opens_and_sounds(&file);
}

#[test]
fn mkv_attachment_without_media_type_opens_and_sounds() {
    let mut body = ebml_uint(&[0x46, 0xae], 3);
    body.extend(ebml_string(&[0x46, 0x6e], "invented.txt"));
    body.extend(ebml(&[0x46, 0x5c], b"invented attachment"));
    let extra = attachment_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    let reader = open_bytes(&file);
    assert!(reader.attachments().is_empty());
    opens_and_sounds(&file);
}

#[test]
fn mkv_attachment_without_data_opens_and_sounds() {
    let mut body = ebml_uint(&[0x46, 0xae], 3);
    body.extend(ebml_string(&[0x46, 0x6e], "invented.txt"));
    body.extend(ebml_string(&[0x46, 0x60], "text/plain"));
    let extra = attachment_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    let reader = open_bytes(&file);
    assert!(reader.attachments().is_empty());
    opens_and_sounds(&file);
}

fn chapters_extra(body: &[u8]) -> Vec<u8> {
    ebml(&[0x10, 0x43, 0xa7, 0x70], body)
}

fn chapter_display(text: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(text) = text {
        body.extend(ebml_string(&[0x85], text));
    }
    ebml(&[0x80], &body)
}

fn chapter_atom(uid: Option<u64>, start: Option<u64>, display: Vec<u8>) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(uid) = uid {
        body.extend(ebml_uint(&[0x73, 0xc4], uid));
    }
    if let Some(start) = start {
        body.extend(ebml_uint(&[0x91], start));
    }
    body.extend(display);
    ebml(&[0xb6], &body)
}

#[test]
fn mkv_chapter_without_uid_opens_and_sounds() {
    let atom = chapter_atom(None, Some(0), chapter_display(Some("Invented chapter")));
    let body = ebml(&[0x45, 0xb9], &atom);
    let extra = chapters_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    opens_and_sounds(&file);
}

#[test]
fn mkv_chapter_without_start_opens_and_sounds() {
    let atom = chapter_atom(Some(7), None, chapter_display(Some("Invented chapter")));
    let body = ebml(&[0x45, 0xb9], &atom);
    let extra = chapters_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    opens_and_sounds(&file);
}

#[test]
fn mkv_chapter_without_display_name_opens_and_sounds() {
    let atom = chapter_atom(Some(7), Some(0), chapter_display(None));
    let body = ebml(&[0x45, 0xb9], &atom);
    let extra = chapters_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    opens_and_sounds(&file);
}

#[test]
fn mkv_edition_display_without_name_opens_and_sounds() {
    let display = ebml(&[0x45, 0x20], &[]);
    let atom = chapter_atom(Some(7), Some(0), chapter_display(Some("Invented chapter")));
    let mut edition_body = display;
    edition_body.extend(atom);
    let body = ebml(&[0x45, 0xb9], &edition_body);
    let extra = chapters_extra(&body);
    let file = build_with_extra(sound_layout(Cues::None), &extra).bytes;
    opens_and_sounds(&file);
}

fn title_extra(title: &str) -> Vec<u8> {
    // A Tags element with one untargeted TITLE tag.
    let simple = ebml_string(&[0x45, 0xa3], "TITLE");
    let simple = {
        let mut body = simple;
        body.extend(ebml_string(&[0x44, 0x87], title));
        ebml(&[0x67, 0xc8], &body)
    };
    ebml(&[0x12, 0x54, 0xc3, 0x67], &ebml(&[0x73, 0x73], &simple))
}

fn build_with_title_and_tags(info_title: &str, tags: &[u8]) -> Vec<u8> {
    // Rebuild a file in the shape build_full makes, but with a Title in Info and Tags before the
    // clusters.
    let layout = sound_layout(Cues::None);
    let frame_bytes: Vec<u8> =
        vec![0_u8; (layout.rate as usize / 100) * usize::from(layout.channels) * 2];
    let mut header = ebml(&[0x1A, 0x45, 0xDF, 0xA3], &{
        let mut body = ebml_uint(&[0x42, 0x86], 1);
        body.extend(ebml_uint(&[0x42, 0xF7], 1));
        body.extend(ebml_uint(&[0x42, 0xF2], 4));
        body.extend(ebml_uint(&[0x42, 0xF3], 8));
        body.extend(ebml_string(&[0x42, 0x82], "matroska"));
        body.extend(ebml_uint(&[0x42, 0x87], 4));
        body.extend(ebml_uint(&[0x42, 0x85], 2));
        body
    });
    let mut info_body = ebml_uint(&[0x2A, 0xD7, 0xB1], layout.timestamp_scale);
    info_body.extend(ebml_string(&[0x7B, 0xA9], info_title));
    info_body.extend(ebml_string(&[0x4D, 0x80], "test"));
    info_body.extend(ebml_string(&[0x57, 0x41], "test"));
    info_body.extend(ebml_float(&[0x44, 0x89], 6000.0));
    let info = ebml(&[0x15, 0x49, 0xA9, 0x66], &info_body);
    let mut track_body = ebml_uint(&[0xD7], 1);
    track_body.extend(ebml_uint(&[0x73, 0xC5], 1));
    track_body.extend(ebml_uint(&[0x83], 2));
    track_body.extend(ebml_string(&[0x86], "A_PCM/INT/LIT"));
    track_body.extend(ebml_uint(&[0x23, 0xE3, 0x83], 1_000_000));
    let mut audio_body = ebml_float(&[0xB5], 1000.0);
    audio_body.extend(ebml_uint(&[0x9F], 1));
    audio_body.extend(ebml_uint(&[0x62, 0x64], 16));
    track_body.extend(ebml(&[0xE1], &audio_body));
    let tracks = ebml(&[0x16, 0x54, 0xAE, 0x6B], &ebml(&[0xAE], &track_body));

    let mut cluster_body = ebml_uint(&[0xE7], 0);
    let mut block_payload: Vec<u8> = vec![0x81, 0, 0, 0x80];
    block_payload.extend_from_slice(&frame_bytes);
    cluster_body.extend(ebml(&[0xA3], &block_payload));
    let cluster = ebml(&[0x1F, 0x43, 0xB6, 0x75], &cluster_body);

    let mut segment_body = info;
    segment_body.extend_from_slice(&tracks);
    segment_body.extend_from_slice(tags);
    segment_body.extend_from_slice(&cluster);
    header.extend(ebml(&[0x18, 0x53, 0x80, 0x67], &segment_body));
    header
}

fn title_values(reader: &mut MkvReader<'_>) -> Vec<String> {
    let mut values = Vec::new();
    loop {
        let mut metadata = reader.metadata();
        if let Some(revision) = metadata.current() {
            for tag in &revision.media.tags {
                if raw_is_title(&tag.raw.key) {
                    if let RawValue::String(value) = &tag.raw.value {
                        values.push(value.to_string());
                    }
                }
            }
            for track in &revision.per_track {
                for tag in &track.metadata.tags {
                    if raw_is_title(&tag.raw.key) {
                        if let RawValue::String(value) = &tag.raw.value {
                            values.push(value.to_string());
                        }
                    }
                }
            }
        }
        if metadata.is_latest() {
            break;
        }
        metadata.pop();
    }
    values
}

fn raw_is_title(key: &str) -> bool {
    // A TITLE tag at the whole-file level, or at track level.
    if key == "TITLE" {
        return true;
    }
    if let Some((target, _)) = key.split_once('@') {
        return target == "TRACK" || target == "SONG";
    }
    false
}

#[test]
fn mkv_info_title_alone_is_handed_on() {
    let file = build_with_title_and_tags("Info Title", &[]);
    let mut reader = open_bytes(&file);
    assert_eq!(title_values(&mut reader), vec!["Info Title".to_string()]);
}

#[test]
fn mkv_info_title_adds_nothing_when_a_title_tag_names_the_file() {
    let tags = title_extra("Tag Title");
    let file = build_with_title_and_tags("Info Title", &tags);
    let mut reader = open_bytes(&file);
    assert_eq!(title_values(&mut reader), vec!["Tag Title".to_string()]);
}

fn track_uid_extra(target_value: u64, title: &str) -> Vec<u8> {
    let mut simple = ebml_string(&[0x45, 0xa3], "TITLE");
    simple.extend(ebml_string(&[0x44, 0x87], title));
    let simple = ebml(&[0x67, 0xc8], &simple);

    let mut targets_body = ebml_uint(&[0x68, 0xca], target_value);
    targets_body.extend(ebml_uint(&[0x63, 0xc5], 1));
    let targets = ebml(&[0x63, 0xc0], &targets_body);

    let mut tag_body = targets;
    tag_body.extend(simple);
    ebml(&[0x12, 0x54, 0xc3, 0x67], &ebml(&[0x73, 0x73], &tag_body))
}

#[test]
fn mkv_info_title_adds_nothing_when_a_track_title_tag_names_the_track() {
    let tags = track_uid_extra(30, "Track Tag Title");
    let file = build_with_title_and_tags("Info Title", &tags);
    let mut reader = open_bytes(&file);
    assert_eq!(title_values(&mut reader), vec!["Track Tag Title".to_string()]);
}

#[test]
fn mkv_empty_info_title_is_none() {
    let file = build_with_title_and_tags("", &[]);
    let mut reader = open_bytes(&file);
    assert!(title_values(&mut reader).is_empty());
}
/// Patches the eight-byte size of every element with `id` to the unknown-size value.
fn patch_size_unknown(bytes: &mut [u8], id: &[u8]) {
    let mut start = 0;
    while let Some(offset) = bytes[start..].windows(id.len()).position(|window| window == id) {
        let at = start + offset + id.len();
        debug_assert_eq!(bytes[at], 0x01);
        bytes[at..at + 8].copy_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        start = at + 8;
    }
}

/// Builds an invented file whose Segment has an unknown size.
fn unknown_size_segment_file(layout: Layout) -> Vec<u8> {
    let mut bytes = build(layout).bytes;
    patch_size_unknown(&mut bytes, &[0x18, 0x53, 0x80, 0x67]);
    bytes
}

fn count_packets_to_end(reader: &mut MkvReader<'_>) -> usize {
    let mut count = 0;
    while reader.next_packet().expect("a packet or the end").is_some() {
        count += 1;
    }
    count
}

fn sound_layout_unknown(clusters: usize) -> Layout {
    Layout {
        clusters,
        cues: Cues::None,
        laces: 1,
        rate: 1000,
        channels: 1,
        timestamp_scale: 1_000_000,
    }
}

#[test]
fn mkv_unknown_size_segment_ends_at_eof() {
    let bytes = unknown_size_segment_file(sound_layout_unknown(3));
    let mut reader = open_bytes(&bytes);
    assert_eq!(count_packets_to_end(&mut reader), 300);
}

#[test]
fn mkv_unknown_size_segment_ends_after_a_cut_off_last_block() {
    let mut bytes = unknown_size_segment_file(sound_layout_unknown(3));
    bytes.truncate(bytes.len() - 5);
    let mut reader = open_bytes(&bytes);
    assert_eq!(count_packets_to_end(&mut reader), 299);
}

#[test]
fn mkv_clusters_of_unknown_size_end_at_eof() {
    let mut bytes = build(sound_layout_unknown(3)).bytes;
    patch_size_unknown(&mut bytes, &[0x18, 0x53, 0x80, 0x67]);
    patch_size_unknown(&mut bytes, &[0x1f, 0x43, 0xb6, 0x75]);
    let mut reader = open_bytes(&bytes);
    assert_eq!(count_packets_to_end(&mut reader), 300);
}

#[test]
fn a_seek_back_after_an_unknown_size_segment_eof_lands() {
    for cut in [0, 5] {
        let mut bytes = unknown_size_segment_file(sound_layout_unknown(4));
        bytes.truncate(bytes.len() - cut);
        let mut reader = open_bytes(&bytes);
        count_packets_to_end(&mut reader);
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(1500), track_id: 1 })
            .expect("the seek after an unknown-size segment end lands");
        assert!(landed.actual_ts.get() <= 1500, "landed at {} for 1500", landed.actual_ts.get());
        read_from_place(&mut reader, 1500);
    }
}

#[test]
fn a_place_after_the_end_of_an_unknown_size_segment_is_refused() {
    let bytes = unknown_size_segment_file(sound_layout_unknown(4));
    let mut reader = open_bytes(&bytes);
    count_packets_to_end(&mut reader);
    let refused = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(7000), track_id: 1 });
    assert!(
        matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))),
        "a place after the end answered {refused:?}"
    );
    assert!(
        reader.next_packet().expect("the reader is still at the end").is_none(),
        "a refused seek moved the reader away from the end"
    );
    let landed = reader
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(500), track_id: 1 })
        .expect("the seek after a refused place lands");
    assert!(landed.actual_ts.get() <= 500, "landed at {}", landed.actual_ts.get());
    read_from_place(&mut reader, 500);
}

/// A stream that does not report its length, as a pipe does.
struct SizelessSource {
    bytes: Vec<u8>,
    position: usize,
}

impl Read for SizelessSource {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let left = self.bytes.len().saturating_sub(self.position);
        let count = left.min(into.len());
        into[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

impl Seek for SizelessSource {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => at as i64,
            SeekFrom::Current(by) => self.position as i64 + by,
            SeekFrom::End(by) => self.bytes.len() as i64 + by,
        };
        self.position = usize::try_from(next.max(0)).unwrap_or(self.bytes.len());
        Ok(self.position as u64)
    }
}

impl MediaSource for SizelessSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn open_pipe(bytes: &[u8]) -> MkvReader<'static> {
    let stream = MediaSourceStream::new(
        Box::new(SizelessSource { bytes: bytes.to_vec(), position: 0 }),
        Default::default(),
    );
    MkvReader::try_new(stream, FormatOptions::default()).expect("the invented pipe opens")
}

#[test]
fn mkv_unknown_size_segment_on_a_sizeless_stream_ends_at_eof() {
    let bytes = unknown_size_segment_file(sound_layout_unknown(3));
    let mut reader = open_pipe(&bytes);
    assert_eq!(count_packets_to_end(&mut reader), 300);
    assert!(reader.next_packet().expect("the end repeats").is_none());
}

#[test]
fn a_known_size_segment_cut_off_still_errors() {
    let mut bytes = build(sound_layout_unknown(3)).bytes;
    bytes.truncate(bytes.len() - 5);
    let mut reader = open_pipe(&bytes);
    let mut count = 0;
    let result = loop {
        match reader.next_packet() {
            Ok(Some(_)) => count += 1,
            other => break other,
        }
    };
    assert_eq!(count, 299);
    assert!(
        matches!(
            result,
            Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof
        ),
        "a cut-off known-size segment answered {result:?}"
    );
}

#[test]
fn mkv_unknown_size_segment_without_a_cluster_still_errors_at_eof() {
    let bytes = unknown_size_segment_file(sound_layout_unknown(0));
    let mut reader = open_bytes(&bytes);
    let result = reader.next_packet();
    assert!(
        matches!(
            result,
            Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof
        ),
        "a Segment before its first cluster answered {result:?}"
    );
}
