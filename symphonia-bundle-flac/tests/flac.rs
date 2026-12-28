use std::io::Cursor;

use symphonia_bundle_flac::{FlacDecoder, FlacReader};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia_core::formats::FormatReader;
use symphonia_core::io::MediaSourceStream;

#[test]
fn decode_32_bit_mid_side_stereo() {
    let file = include_bytes!("assets/loud-32bit-mid-side.flac");
    let mss = MediaSourceStream::new(Box::new(Cursor::new(file.to_vec())), Default::default());
    let mut reader = FlacReader::try_new(mss, Default::default()).unwrap();

    let params = match reader.tracks()[0].codec_params.as_ref() {
        Some(CodecParameters::Audio(params)) => params.clone(),
        _ => panic!("expected an audio track"),
    };

    let opts = AudioDecoderOptions { verify: true, ..Default::default() };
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
