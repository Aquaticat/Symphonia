use symphonia_codec_aac::{AacDecoder, AdtsReader};
use symphonia_core::audio::{Channels, Position};
use symphonia_core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, well_known::CODEC_ID_AAC,
};
use symphonia_core::errors;
use symphonia_core::formats::probe::ProbeableFormat;
use symphonia_core::io::MediaSourceStream;
use symphonia_core::units::Duration;

fn test_decode(data: Vec<u8>) -> symphonia_core::errors::Result<()> {
    let data = std::io::Cursor::new(data);

    let mss = MediaSourceStream::new(Box::new(data), Default::default());

    let mut reader = AdtsReader::try_probe_new(mss, Default::default())?;

    let mut decoder = AacDecoder::try_new(
        AudioCodecParameters::new().for_codec(CODEC_ID_AAC),
        &AudioDecoderOptions::default(),
    )?;

    loop {
        match reader.next_packet()? {
            Some(packet) => {
                let _ = decoder.decode(&packet);
            }
            None => break,
        };
    }

    Ok(())
}

#[test]
fn aac_gapless_trims_packet() {
    // One small silent AAC-LC frame wrapped in an ADTS header.
    let file = vec![0xff, 0xf1, 0x50, 0x80, 0x01, 0xbf, 0xfc, 0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];

    let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(file)), Default::default());
    let mut reader = AdtsReader::try_probe_new(mss, Default::default()).unwrap();
    let mut packet = reader.next_packet().unwrap().unwrap();

    packet.trim_start = Duration::new(100);
    packet.trim_end = Duration::new(200);

    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_AAC)
        .with_sample_rate(44100)
        .with_channels(Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT));

    let mut decoder =
        AacDecoder::try_new(&params, &AudioDecoderOptions::default().gapless(false)).unwrap();
    assert_eq!(decoder.decode(&packet).unwrap().frames(), 1024);

    let mut decoder =
        AacDecoder::try_new(&params, &AudioDecoderOptions::default().gapless(true)).unwrap();
    assert_eq!(decoder.decode(&packet).unwrap().frames(), 724);
}

#[test]
fn invalid_channels_aac() {
    let file = vec![
        0xff, 0xf1, 0xaf, 0xce, 0x02, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xfb,
        0xaf,
    ];

    let err = test_decode(file).unwrap_err();

    assert!(matches!(err, errors::Error::Unsupported(_)));
}
