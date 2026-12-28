use std::io::Cursor;

use symphonia_bundle_flac::{FlacDecoder, FlacReader};
use symphonia_core::checksum::{Crc8Ccitt, Crc16Ansi, Md5};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, well_known::CODEC_ID_FLAC,
};
use symphonia_core::formats::{FormatReader, SeekMode, SeekTo};
use symphonia_core::io::{MediaSourceStream, Monitor};
use symphonia_core::packet::Packet;
use symphonia_core::units::{Duration, Timestamp};

#[test]
fn decode_32_bit_mid_side_stereo() {
    let file = include_bytes!("assets/loud-32bit-mid-side.flac");
    let mss = MediaSourceStream::new(Box::new(Cursor::new(file.to_vec())), Default::default());
    let mut reader = FlacReader::try_new(mss, Default::default()).unwrap();

    let params = match reader.tracks()[0].codec_params.as_ref() {
        Some(CodecParameters::Audio(params)) => params.clone(),
        _ => panic!("expected an audio track"),
    };

    let opts = AudioDecoderOptions::default().verify(true);
    let mut decoder = FlacDecoder::try_new(&params, &opts).unwrap();

    let mut frames = 0u64;

    while let Some(packet) = reader.next_packet().unwrap() {
        let audio = decoder.decode(&packet).unwrap();
        frames += audio.frames() as u64;
    }

    let finalize = decoder.finalize();

    assert_eq!(frames, 5292);
    assert_eq!(finalize.verify_ok, Some(true));
}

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
    if value <= 0x7f {
        out.push(value as u8);
    }
    else if value <= 0x7ff {
        out.push(0xc0 | (value >> 6) as u8);
        out.push(0x80 | (value & 0x3f) as u8);
    }
    else if value <= 0xffff {
        out.push(0xe0 | (value >> 12) as u8);
        out.push(0x80 | ((value >> 6) & 0x3f) as u8);
        out.push(0x80 | (value & 0x3f) as u8);
    }
    else if value <= 0x1f_ffff {
        out.push(0xf0 | (value >> 18) as u8);
        out.push(0x80 | ((value >> 12) & 0x3f) as u8);
        out.push(0x80 | ((value >> 6) & 0x3f) as u8);
        out.push(0x80 | (value & 0x3f) as u8);
    }
    else if value <= 0x3ff_ffff {
        out.push(0xf8 | (value >> 24) as u8);
        out.push(0x80 | ((value >> 18) & 0x3f) as u8);
        out.push(0x80 | ((value >> 12) & 0x3f) as u8);
        out.push(0x80 | ((value >> 6) & 0x3f) as u8);
        out.push(0x80 | (value & 0x3f) as u8);
    }
    else if value <= 0x7fff_ffff {
        out.push(0xfc | (value >> 30) as u8);
        out.push(0x80 | ((value >> 24) & 0x3f) as u8);
        out.push(0x80 | ((value >> 18) & 0x3f) as u8);
        out.push(0x80 | ((value >> 12) & 0x3f) as u8);
        out.push(0x80 | ((value >> 6) & 0x3f) as u8);
        out.push(0x80 | (value & 0x3f) as u8);
    }
    else {
        out.push(0xfe);
        for i in (0..6).rev() {
            out.push(0x80 | ((value >> (6 * i)) & 0x3f) as u8);
        }
    }
}

fn frame_header(
    block_size: u16,
    channels_enc: u8,
    bps_enc: u8,
    variable_block_size: bool,
    sequence: u64,
) -> Vec<u8> {
    let sync = if variable_block_size { 0xfff9u16 } else { 0xfff8u16 };
    // Uncommon block size (16-bit) and 44.1 kHz from the sample rate table.
    let desc =
        (0x7u16 << 12) | (0x9u16 << 8) | (u16::from(channels_enc) << 4) | (u16::from(bps_enc) << 1);

    let mut header = Vec::new();
    header.extend_from_slice(&sync.to_be_bytes());
    header.extend_from_slice(&desc.to_be_bytes());
    write_utf8(&mut header, sequence);
    header.extend_from_slice(&(block_size - 1).to_be_bytes());

    let mut crc8 = Crc8Ccitt::new(0);
    crc8.process_buf_bytes(&header);
    header.push(crc8.crc());

    header
}

fn write_constant_subframe(bw: &mut BitWriter, bps: u32, sample: i64) {
    bw.write_bits(0, 1);
    bw.write_bits(0x00, 6);
    bw.write_bits(0, 1);
    bw.write_bits(sample as u64, bps);
}

fn write_verbatim_subframe(bw: &mut BitWriter, bps: u32, samples: &[i64]) {
    bw.write_bits(0, 1);
    bw.write_bits(0x01, 6);
    bw.write_bits(0, 1);
    for &sample in samples {
        bw.write_bits(sample as u64, bps);
    }
}

fn write_lpc_subframe(
    bw: &mut BitWriter,
    bps: u32,
    block_size: u16,
    order: u32,
    precision: u32,
    coeffs: &[i64],
    warmup: &[i64],
) {
    assert_eq!(coeffs.len(), order as usize);
    assert_eq!(warmup.len(), order as usize);

    bw.write_bits(0, 1);
    bw.write_bits(0x20 | u64::from(order - 1), 6);
    bw.write_bits(0, 1);

    for &sample in warmup {
        bw.write_bits(sample as u64, bps);
    }

    bw.write_bits(u64::from(precision - 1), 4);
    bw.write_bits(0, 5);

    for &coeff in coeffs {
        bw.write_bits(coeff as u64, precision);
    }

    // Rice coded residuals, all zero.
    bw.write_bits(0, 2);
    bw.write_bits(0, 4);
    bw.write_bits(0, 4);
    for _ in order..u32::from(block_size) {
        bw.write_bits(1, 1);
    }
}

fn finish_frame(mut frame: Vec<u8>, bw: BitWriter) -> Vec<u8> {
    frame.extend_from_slice(&bw.finish());

    let mut crc16 = Crc16Ansi::new(0);
    crc16.process_buf_bytes(&frame);
    frame.extend_from_slice(&crc16.crc().to_be_bytes());

    frame
}

fn stream_info_block(bps: u32, channels: u8, sample_rate: u32) -> Vec<u8> {
    let packed = (u64::from(sample_rate) << 44)
        | (u64::from(channels - 1) << 41)
        | (u64::from(bps - 1) << 36);

    let mut block = Vec::new();
    block.extend_from_slice(&4096u16.to_be_bytes());
    block.extend_from_slice(&4096u16.to_be_bytes());
    block.extend_from_slice(&[0u8; 6]);
    block.extend_from_slice(&packed.to_be_bytes());
    block.extend_from_slice(&[0u8; 16]);
    block
}

fn flac_decoder(bps: u32, channels: u8) -> FlacDecoder {
    let block = stream_info_block(bps, channels, 44_100);
    let mut params = AudioCodecParameters::new();
    params.for_codec(CODEC_ID_FLAC).with_extra_data(block.into_boxed_slice());
    FlacDecoder::try_new(&params, &AudioDecoderOptions::default()).expect("valid flac decoder")
}

fn decode_frame(decoder: &mut FlacDecoder, frame: Vec<u8>) -> Vec<i32> {
    let packet = Packet::new(0, Timestamp::ZERO, Duration::from(0u64), frame);
    let audio = decoder.decode(&packet).expect("frame decodes");
    let mut samples = vec![0i32; audio.samples_interleaved()];
    audio.copy_to_slice_interleaved(&mut samples);
    samples
}

fn decode_two_channel_frame(
    channels_enc: u8,
    first_bps: u32,
    second_bps: u32,
    first: &[i64],
    second: &[i64],
) -> Vec<i32> {
    let block_size = first.len() as u16;
    let header = frame_header(block_size, channels_enc, 0x7, false, 0);

    let mut bw = BitWriter::new();
    write_verbatim_subframe(&mut bw, first_bps, first);
    write_verbatim_subframe(&mut bw, second_bps, second);

    let frame = finish_frame(header, bw);
    let mut decoder = flac_decoder(32, 2);
    decode_frame(&mut decoder, frame)
}

#[test]
fn decode_32_bit_left_right_and_mid_side_channel_assignments() {
    let left = [
        i64::from(i32::MAX),
        i64::from(i32::MIN),
        i64::from(i32::MAX),
        i64::from(i32::MIN),
        1_073_741_823,
        -1_073_741_824,
        -1,
        0,
        1,
        i64::from(i32::MAX) - 1,
        i64::from(i32::MIN) + 1,
        -2_000_000_000,
        2_000_000_000,
        42,
        -42,
        7,
    ];
    let right = [
        i64::from(i32::MIN),
        i64::from(i32::MAX),
        i64::from(i32::MAX),
        i64::from(i32::MIN),
        -1_073_741_823,
        1_073_741_824,
        0,
        -1,
        1,
        i64::from(i32::MIN) + 2,
        i64::from(i32::MAX) - 2,
        2_000_000_000,
        -2_000_000_000,
        43,
        -43,
        -7,
    ];

    let side_left: Vec<i64> = left.iter().zip(right.iter()).map(|(l, r)| l - r).collect();
    let side_right: Vec<i64> = side_left.clone();
    let mid: Vec<i64> = left.iter().zip(right.iter()).map(|(l, r)| (l + r) >> 1).collect();
    let side_mid: Vec<i64> = side_left.clone();

    let expected: Vec<i32> =
        left.iter().zip(right.iter()).flat_map(|(&l, &r)| [l as i32, r as i32]).collect();

    // Left-side: left, side.
    let decoded = decode_two_channel_frame(0x8, 32, 33, &left, &side_left);
    assert_eq!(decoded, expected);

    // Right-side: side, right.
    let decoded = decode_two_channel_frame(0x9, 33, 32, &side_right, &right);
    assert_eq!(decoded, expected);

    // Mid-side: mid, side.
    let decoded = decode_two_channel_frame(0xa, 32, 33, &mid, &side_mid);
    assert_eq!(decoded, expected);
}

#[test]
fn decode_large_side_predictor_does_not_overflow() {
    let header = frame_header(32, 0xa, 0x7, false, 0);

    let mut bw = BitWriter::new();
    write_constant_subframe(&mut bw, 32, 0);
    write_lpc_subframe(&mut bw, 33, 32, 1, 15, &[16_383], &[(1i64 << 32) - 1]);

    let frame = finish_frame(header, bw);
    let mut decoder = flac_decoder(32, 2);
    let decoded = decode_frame(&mut decoder, frame);

    assert_eq!(decoded.len(), 64);
}

fn old_variable_frames_stream() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    out.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);

    let packed = (44_100u64 << 44) | ((16u64 - 1) << 36) | 32u64;

    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&32u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]);
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&[0u8; 16]);

    for (sequence, base) in [(0u64, 100i64), (16u64, 200i64)] {
        let header = frame_header(16, 0, 0x4, false, sequence);
        let samples: Vec<i64> = (0..16).map(|i| base + i).collect();
        let mut bw = BitWriter::new();
        write_verbatim_subframe(&mut bw, 16, &samples);
        out.extend_from_slice(&finish_frame(header, bw));
    }

    out
}

#[test]
fn decode_old_variable_block_size_headers() {
    let file = old_variable_frames_stream();
    let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
    let mut reader = FlacReader::try_new(mss, Default::default()).expect("old stream opens");

    let params = match reader.tracks()[0].codec_params.as_ref() {
        Some(CodecParameters::Audio(params)) => params.clone(),
        _ => panic!("expected an audio track"),
    };

    let mut decoder = FlacDecoder::try_new(&params, &AudioDecoderOptions::default()).unwrap();
    let mut samples = Vec::new();
    let mut timestamps = Vec::new();

    while let Some(packet) = reader.next_packet().unwrap() {
        timestamps.push(packet.pts.get());

        let audio = decoder.decode(&packet).unwrap();
        let mut chunk = vec![0i32; audio.samples_interleaved()];
        audio.copy_to_slice_interleaved(&mut chunk);
        samples.extend(chunk);
    }

    assert_eq!(timestamps, vec![0, 16]);

    let expected: Vec<i32> = (100..116).chain(200..216).map(|sample: i32| sample << 16).collect();
    assert_eq!(samples, expected);

    let to = SeekTo::Timestamp { ts: Timestamp::new(16), track_id: 0 };
    let seeked = reader.seek(SeekMode::Accurate, to).unwrap();
    assert_eq!(seeked.actual_ts, Timestamp::new(16));

    let packet = reader.next_packet().unwrap().unwrap();
    assert_eq!(packet.pts, Timestamp::new(16));
}

#[test]
fn decode_gapless_trims_packet_after_md5() {
    let samples = [1i64, 2, 3, 4];
    let header = frame_header(4, 0, 0x4, false, 0);

    let mut bw = BitWriter::new();
    write_verbatim_subframe(&mut bw, 16, &samples);
    let frame = finish_frame(header, bw);

    let mut raw = Vec::new();
    for sample in samples {
        raw.extend_from_slice(&(sample as i16).to_le_bytes());
    }

    let mut md5 = Md5::default();
    md5.process_buf_bytes(&raw);
    let mut block = stream_info_block(16, 1, 44_100);
    block[18..34].copy_from_slice(&md5.md5());

    let mut params = AudioCodecParameters::new();
    params.for_codec(CODEC_ID_FLAC).with_extra_data(block.into_boxed_slice());

    let mut packet = Packet::new(0, Timestamp::ZERO, Duration::new(4), frame);
    packet.trim_start = Duration::new(1);
    packet.trim_end = Duration::new(1);

    let opts = AudioDecoderOptions::default().verify(true).gapless(false);
    let mut decoder = FlacDecoder::try_new(&params, &opts).unwrap();
    let audio = decoder.decode(&packet).unwrap();
    assert_eq!(audio.frames(), 4);
    assert_eq!(decoder.finalize().verify_ok, Some(true));

    let opts = AudioDecoderOptions::default().verify(true).gapless(true);
    let mut decoder = FlacDecoder::try_new(&params, &opts).unwrap();
    let audio = decoder.decode(&packet).unwrap();
    assert_eq!(audio.frames(), 2);
    let mut out = vec![0i32; audio.samples_interleaved()];
    audio.copy_to_slice_interleaved(&mut out);
    assert_eq!(out, vec![2i32 << 16, 3i32 << 16]);
    assert_eq!(decoder.finalize().verify_ok, Some(true));
}
