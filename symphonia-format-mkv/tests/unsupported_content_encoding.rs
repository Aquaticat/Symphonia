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

fn string(id: &[u8], value: &str) -> Vec<u8> {
    elem(id, value.as_bytes())
}

fn content_encoding(algo: u64) -> Vec<u8> {
    let comp = uint(&[0x42, 0x54], algo);
    let compression = elem(&[0x50, 0x34], &comp);
    elem(&[0x6d, 0x80], &elem(&[0x62, 0x40], &compression))
}

fn track(num: u8, track_type: u64, codec: &str, children: &[u8]) -> Vec<u8> {
    let mut track = uint(&[0xd7], u64::from(num));
    track.extend_from_slice(&uint(&[0x73, 0xc5], u64::from(num)));
    track.extend_from_slice(&uint(&[0x83], track_type));
    track.extend_from_slice(&string(&[0x86], codec));
    track.extend_from_slice(children);
    elem(&[0xae], &track)
}

fn block(track_num: u8, frame: &[u8]) -> Vec<u8> {
    let mut data = vec![0x80 | track_num, 0, 0, 0x80];
    data.extend_from_slice(frame);
    elem(&[0xa3], &data)
}

fn mkv_file(tracks: &[Vec<u8>], blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut info_data = string(&[0x4d, 0x80], "test");
    info_data.extend_from_slice(&string(&[0x57, 0x41], "test"));
    let info = elem(&[0x15, 0x49, 0xa9, 0x66], &info_data);

    let mut tracks_payload = Vec::new();
    for entry in tracks {
        tracks_payload.extend_from_slice(entry);
    }
    let tracks = elem(&[0x16, 0x54, 0xae, 0x6b], &tracks_payload);

    let mut cluster_data = uint(&[0xe7], 0);
    for block_data in blocks {
        cluster_data.extend_from_slice(block_data);
    }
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

fn pcm_audio() -> Vec<u8> {
    let bit_depth = uint(&[0x62, 0x64], 16);
    elem(&[0xe1], &bit_depth)
}

#[test]
fn verify_unsupported_track_is_refused_but_file_opens() {
    // A plain PCM sound track beside a zlib-packed subtitle track.
    let sound = track(1, 2, "A_PCM/INT/LIT", &pcm_audio());
    let subtitle = track(2, 17, "S_TEXT/UTF8", &content_encoding(0));
    let sound_block = block(1, &[0xaa, 0xbb]);
    let subtitle_block = block(2, &[0xde, 0xad]);
    let file = mkv_file(
        &[sound, subtitle],
        &[subtitle_block.clone(), sound_block],
    );
    let mut reader = open(file).expect("file opens with a refused subtitle track");
    assert_eq!(reader.tracks().len(), 2);
    assert!(reader.tracks()[0].codec_params.is_some());
    assert!(reader.tracks()[1].codec_params.is_none());
    let packet = reader.next_packet().expect("packet").expect("sound packet");
    assert_eq!(packet.track_id, 1);
    assert_eq!(&packet.data[..], &[0xaa, 0xbb]);
    assert!(reader.next_packet().expect("end of stream").is_none());

    // A zlib-packed sound track is listed but has no codec and yields no packets.
    let sound = track(1, 2, "A_PCM/INT/LIT", &{
        let mut children = pcm_audio();
        children.extend_from_slice(&content_encoding(0));
        children
    });
    let file = mkv_file(&[sound], &[block(1, &[0xaa, 0xbb])]);
    let mut reader = open(file).expect("file opens with a refused sound track");
    assert_eq!(reader.tracks().len(), 1);
    assert!(reader.tracks()[0].codec_params.is_none());
    assert!(reader.next_packet().expect("end of stream").is_none());
}
