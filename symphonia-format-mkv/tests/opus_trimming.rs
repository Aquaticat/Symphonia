use std::io::Cursor;

use symphonia_core::errors::Error;
use symphonia_core::formats::{FormatOptions, FormatReader};
use symphonia_core::io::MediaSourceStream;
use symphonia_format_mkv::MkvReader;

fn elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
    out.extend_from_slice(id);
    out.push(0x10 | ((len >> 24) as u8 & 0x0f));
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.extend_from_slice(payload);
    out
}

fn uint(id: &[u8], value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len() - 1);
    elem(id, &bytes[start..])
}

fn sint(id: &[u8], value: i64) -> Vec<u8> {
    elem(id, &value.to_be_bytes())
}

fn string(id: &[u8], value: &str) -> Vec<u8> {
    elem(id, value.as_bytes())
}

fn opus_track(codec_delay: Option<u64>, default_duration: Option<u64>) -> Vec<u8> {
    let mut audio = elem(&[0xb5], &48_000.0f64.to_be_bytes());
    audio.extend_from_slice(&uint(&[0x9f], 2));

    let mut track = uint(&[0xd7], 1);
    track.extend_from_slice(&uint(&[0x73, 0xc5], 1));
    track.extend_from_slice(&uint(&[0x83], 2));
    track.extend_from_slice(&string(&[0x86], "A_OPUS"));
    if let Some(delay) = codec_delay {
        track.extend_from_slice(&uint(&[0x56, 0xaa], delay));
    }
    if let Some(duration) = default_duration {
        track.extend_from_slice(&uint(&[0x23, 0xe3, 0x83], duration));
    }
    track.extend_from_slice(&elem(&[0xe1], &audio));
    elem(&[0xae], &track)
}

fn block_group(block_duration: Option<u64>, discard_padding: Option<i64>) -> Vec<u8> {
    block_group_of(&[0x81, 0, 0, 0x00, 0xaa, 0xbb], block_duration, discard_padding)
}

fn block_group_of(
    block: &[u8],
    block_duration: Option<u64>,
    discard_padding: Option<i64>,
) -> Vec<u8> {
    let mut group = elem(&[0xa1], block);
    if let Some(duration) = block_duration {
        group.extend_from_slice(&uint(&[0x9b], duration));
    }
    if let Some(discard) = discard_padding {
        group.extend_from_slice(&sint(&[0x75, 0xa2], discard));
    }
    elem(&[0xa0], &group)
}

fn mkv_file(track: &[u8], block: &[u8]) -> Vec<u8> {
    let mut info_data = string(&[0x4d, 0x80], "test");
    info_data.extend_from_slice(&string(&[0x57, 0x41], "test"));
    let info = elem(&[0x15, 0x49, 0xa9, 0x66], &info_data);

    let tracks = elem(&[0x16, 0x54, 0xae, 0x6b], track);

    let mut cluster_data = uint(&[0xe7], 0);
    cluster_data.extend_from_slice(block);
    let cluster = elem(&[0x1f, 0x43, 0xb6, 0x75], &cluster_data);

    let mut segment_payload = info;
    segment_payload.extend_from_slice(&tracks);
    segment_payload.extend_from_slice(&cluster);
    let segment = elem(&[0x18, 0x53, 0x80, 0x67], &segment_payload);

    let mut file = vec![
        0x1a, 0x45, 0xdf, 0xa3, 0x8b, 0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k',
        b'a',
    ];
    file.extend_from_slice(&segment);
    file
}

fn open(data: Vec<u8>) -> Result<MkvReader<'static>, Error> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());
    MkvReader::try_new(mss, FormatOptions::default())
}

#[test]
fn verify_opus_codec_delay_sets_track_delay() {
    let file = mkv_file(&opus_track(Some(6_500_000), Some(20_000_000)), &block_group(None, None));
    let reader = open(file).expect("valid opus file");
    assert_eq!(reader.tracks()[0].delay, Some(312));
}

#[test]
fn verify_opus_discard_padding_trims_last_packet() {
    let file =
        mkv_file(&opus_track(None, Some(20_000_000)), &block_group(Some(6), Some(14_000_000)));
    let mut reader = open(file).expect("valid opus file");
    let packet = reader.next_packet().expect("packet").expect("some packet");
    assert_eq!(packet.dur.get(), 6);
    assert_eq!(packet.trim_start.get(), 0);
    assert_eq!(packet.trim_end.get(), 14);
    assert_eq!(packet.block_dur().get(), 20);
    assert_eq!(&packet.data[..], &[0xaa, 0xbb]);
}

#[test]
fn verify_opus_discard_padding_trims_a_packet_of_a_file_without_durations() {
    // One Opus frame of 20 ms.
    let block = block_group_of(&[0x81, 0, 0, 0x00, 31 << 3, 0xbb], None, Some(11_125_000));
    let mut reader = open(mkv_file(&opus_track(None, None), &block)).expect("valid opus file");
    let packet = reader.next_packet().expect("packet").expect("some packet");
    assert_eq!(packet.trim_start.get(), 0);
    assert_eq!(packet.trim_end.get(), 11);
    assert_eq!(packet.dur.get(), 9);
}

#[test]
fn verify_laced_opus_packets_of_a_file_without_durations_follow_each_other() {
    // Three packets of one Opus frame of 2.5 ms each in a block with fixed-size lacing.
    let block = block_group_of(&[0x81, 0, 0, 0x04, 2, 16 << 3, 16 << 3, 16 << 3], None, None);
    let mut reader = open(mkv_file(&opus_track(None, None), &block)).expect("valid opus file");
    let mut places = Vec::new();
    while let Some(packet) = reader.next_packet().expect("packet") {
        places.push((packet.pts.get(), packet.dur.get()));
    }
    // The packets start at 0, 2.5, and 5 ms, and the last one ends at 7.5 ms.
    assert_eq!(places, [(0, 2), (2, 3), (5, 2)]);
}
