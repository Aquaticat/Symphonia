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

fn mkv_file(settings_list: &[Vec<u8>]) -> Vec<u8> {
    let mut encodings = Vec::new();
    for settings in settings_list {
        let mut comp = uint(&[0x42, 0x54], 3);
        comp.extend_from_slice(&elem(&[0x42, 0x55], settings));
        let compression = elem(&[0x50, 0x34], &comp);
        encodings.extend_from_slice(&elem(&[0x62, 0x40], &compression));
    }
    let encoding = elem(&[0x6d, 0x80], &encodings);

    let mut info_data = string(&[0x4d, 0x80], "test");
    info_data.extend_from_slice(&string(&[0x57, 0x41], "test"));
    let info = elem(&[0x15, 0x49, 0xa9, 0x66], &info_data);

    let mut track = uint(&[0xd7], 1);
    track.extend_from_slice(&uint(&[0x73, 0xc5], 1));
    track.extend_from_slice(&uint(&[0x83], 2));
    track.extend_from_slice(&string(&[0x86], "TEST"));
    track.extend_from_slice(&encoding);
    let tracks = elem(&[0x16, 0x54, 0xae, 0x6b], &elem(&[0xae], &track));

    let mut block = vec![0x81, 0, 0, 0x80, 0xaa];
    block.extend_from_slice(&[]);
    let mut cluster_data = uint(&[0xe7], 0);
    cluster_data.extend_from_slice(&elem(&[0xa3], &block));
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
fn verify_header_removal_prefix_is_bounded() {
    let file = mkv_file(&[vec![0x55; 4096]]);
    let mut reader = open(file).expect("a prefix at the bound is accepted");
    let packet = reader.next_packet().expect("packet").expect("some packet");
    assert_eq!(packet.data.len(), 4097);

    for settings_list in [vec![vec![0x55; 4097]], vec![vec![0x55; 2049], vec![0x55; 2049]]] {
        let file = mkv_file(&settings_list);
        match open(file) {
            Err(Error::DecodeError(msg)) => {
                assert_eq!(msg, "mkv: header removal prefix exceeds limit")
            }
            Err(other) => panic!("expected a decode error, got {other:?}"),
            Ok(_) => panic!("expected a prefix over the bound to be refused"),
        }
    }
}
