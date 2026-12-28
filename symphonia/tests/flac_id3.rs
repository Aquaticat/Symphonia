use std::io::Cursor;

use symphonia::core::checksum::{Crc16Ansi, Crc8Ccitt};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, Monitor};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Timestamp;

struct BitWriter {
    bytes: Vec<u8>,
    bit: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { bytes: Vec::new(), bit: 0 }
    }

    fn write_bits(&mut self, value: u64, count: u32) {
        for i in (0..count).rev() {
            if self.bit == 0 {
                self.bytes.push(0);
            }
            let bit = ((value >> i) & 1) as u8;
            *self.bytes.last_mut().expect("at least one byte") |= bit << (7 - self.bit);
            self.bit = (self.bit + 1) % 8;
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

fn write_utf8(out: &mut Vec<u8>, value: u64) {
    assert!(value <= 0x7f);
    out.push(value as u8);
}

fn build_frame(frame_number: u64, samples: &[i16]) -> Vec<u8> {
    let block_size = samples.len() as u16;
    let sync = 0xfff8u16;
    // Uncommon 16-bit block size, 44.1 kHz, mono, 16 bits per sample.
    let desc = (0x7u16 << 12) | (0x9u16 << 8) | (0x0u16 << 4) | (0x4u16 << 1);

    let mut header = Vec::new();
    header.extend_from_slice(&sync.to_be_bytes());
    header.extend_from_slice(&desc.to_be_bytes());
    write_utf8(&mut header, frame_number);
    header.extend_from_slice(&(block_size - 1).to_be_bytes());

    let mut crc8 = Crc8Ccitt::new(0);
    crc8.process_buf_bytes(&header);
    header.push(crc8.crc());

    let mut bw = BitWriter::new();
    bw.write_bits(0, 1);
    bw.write_bits(0x01, 6);
    bw.write_bits(0, 1);
    for &sample in samples {
        bw.write_bits(i64::from(sample) as u64, 16);
    }

    let mut frame = header;
    frame.extend_from_slice(&bw.finish());

    let mut crc16 = Crc16Ansi::new(0);
    crc16.process_buf_bytes(&frame);
    frame.extend_from_slice(&crc16.crc().to_be_bytes());

    frame
}

fn flac_stream() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    out.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);

    let sample_rate = 44_100u64;
    let channels = 1u64;
    let bits_per_sample = 16u64;
    let total_samples = 64u64;
    let packed = (sample_rate << 44)
        | ((channels - 1) << 41)
        | ((bits_per_sample - 1) << 36)
        | total_samples;

    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]);
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&[0u8; 16]);

    for frame_number in 0..4u64 {
        let samples: Vec<i16> = (0..16)
            .map(|i| ((frame_number * 16 + i) as i16 - 32) * 100)
            .collect();
        out.extend_from_slice(&build_frame(frame_number, &samples));
    }

    out
}

fn syncsafe_size(size: u32) -> [u8; 4] {
    [
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]
}

fn id3v2_frame(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(id);
    out.extend_from_slice(&syncsafe_size(data.len() as u32));
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(data);
    out
}

fn id3v2_tag(frames: &[Vec<u8>], padding: usize) -> Vec<u8> {
    let mut body = Vec::new();
    for frame in frames {
        body.extend_from_slice(frame);
    }
    body.resize(body.len() + padding, 0);

    let mut tag = Vec::new();
    tag.extend_from_slice(b"ID3");
    tag.push(4);
    tag.push(0);
    tag.push(0);
    tag.extend_from_slice(&syncsafe_size(body.len() as u32));
    tag.extend_from_slice(&body);
    tag
}

fn id3v1_tag() -> Vec<u8> {
    let mut tag = vec![0u8; 128];
    tag[..3].copy_from_slice(b"TAG");
    tag
}

fn expected_samples() -> Vec<i32> {
    (0..64)
        .map(|i| i32::from((i as i16 - 32) * 100) << 16)
        .collect()
}

fn check_file(name: &str, file: Vec<u8>) {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
    let mut reader = symphonia::default::get_probe()
        .probe(
            &Hint::default(),
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .expect(name);

    assert_eq!(reader.format_info().short_name, "flac", "{name}");

    let params = match reader.tracks()[0].codec_params.as_ref() {
        Some(CodecParameters::Audio(params)) => params.clone(),
        _ => panic!("{name}: expected an audio track"),
    };

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .expect(name);

    let expected = expected_samples();
    let mut samples = Vec::new();

    loop {
        match reader.next_packet() {
            Ok(Some(packet)) => {
                let audio = decoder.decode(&packet).unwrap();
                let mut chunk = vec![0i32; audio.samples_interleaved()];
                audio.copy_to_slice_interleaved(&mut chunk);
                samples.extend(chunk);
            }
            Ok(None) => break,
            Err(err) => panic!("{name}: {err}"),
        }
    }

    assert_eq!(samples, expected, "{name}");
    assert!(matches!(reader.next_packet(), Ok(None)), "{name}: expected end of stream");

    let targets = [(0i64, 0i64), (24, 16), (32, 32), (48, 48)];

    for (requested, actual) in targets {
        let to = SeekTo::Timestamp { ts: Timestamp::new(requested), track_id: 0 };
        let seeked = reader.seek(SeekMode::Accurate, to).expect(name);
        assert_eq!(seeked.actual_ts, Timestamp::new(actual), "{name}: seek to {requested}");

        decoder.reset();
        let packet = reader.next_packet().unwrap().expect(name);
        let audio = decoder.decode(&packet).unwrap();
        let mut chunk = vec![0i32; audio.samples_interleaved()];
        audio.copy_to_slice_interleaved(&mut chunk);
        let start = actual as usize;
        assert_eq!(
            chunk,
            &expected[start..start + chunk.len()],
            "{name}: seek to {requested}"
        );
    }
}

#[test]
fn flac_with_id3_tags_opens_and_seeks() {
    let stream = flac_stream();
    let title = id3v2_frame(b"TIT2", &[0x03, b'T', b'e', b's', b't']);

    let mut picture_data = vec![0x00];
    picture_data.extend_from_slice(b"image/png\0");
    picture_data.extend_from_slice(&[3, 0x00]);
    picture_data.resize(300_000, 0x55);
    let picture = id3v2_frame(b"APIC", &picture_data);

    let tag_no_padding = id3v2_tag(&[title.clone()], 0);
    let tag_with_padding = id3v2_tag(&[title.clone()], 64);
    let tag_with_picture = id3v2_tag(&[title, picture], 0);
    let id3v1 = id3v1_tag();

    let mut cases = Vec::new();

    for (name, tag) in [
        ("id3v2 without padding", &tag_no_padding),
        ("id3v2 with padding", &tag_with_padding),
        ("id3v2 with picture", &tag_with_picture),
    ] {
        let mut file = tag.clone();
        file.extend_from_slice(&stream);
        cases.push((format!("{name}"), file));

        let mut file = tag.clone();
        file.extend_from_slice(&stream);
        file.extend_from_slice(&id3v1);
        cases.push((format!("{name} and id3v1"), file));
    }

    let mut file = stream;
    file.extend_from_slice(&id3v1);
    cases.push(("id3v1 alone".to_string(), file));

    for (name, file) in cases {
        check_file(&name, file);
    }
}
