// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::{Seek, SeekFrom};

use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::AudioCodecParameters;
use symphonia_core::errors::{Error, Result, SeekErrorKind};
use symphonia_core::errors::{decode_error, seek_error, unsupported_error};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia_core::formats::well_known::FORMAT_ID_WAVE;
use symphonia_core::io::*;
use symphonia_core::meta::well_known::METADATA_ID_WAVE;
use symphonia_core::meta::{Metadata, MetadataInfo, MetadataLog};
use symphonia_core::support_format;

use log::{debug, error};

use crate::common::{
    ByteOrder, ChunksReader, PacketInfo, append_data_params, append_format_params, next_packet,
};
mod chunks;
use chunks::*;

/// WAVE is actually a RIFF stream, with a "RIFF" ASCII stream marker.
const WAVE_STREAM_MARKER: [u8; 4] = *b"RIFF";
/// A possible RIFF form is "wave".
const WAVE_RIFF_FORM: [u8; 4] = *b"WAVE";

const WAVE_FORMAT_INFO: FormatInfo = FormatInfo {
    format: FORMAT_ID_WAVE,
    short_name: "wave",
    long_name: "Waveform Audio File Format",
};

const WAVE_METADATA_INFO: MetadataInfo = MetadataInfo {
    metadata: METADATA_ID_WAVE,
    short_name: "wave",
    long_name: "Waveform Audio File Format",
};

/// Waveform Audio File Format (WAV) format reader.
///
/// `WavReader` implements a demuxer for the WAVE container format.
pub struct WavReader<'s> {
    reader: MediaSourceStream<'s>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    chapters: Option<ChapterGroup>,
    metadata: MetadataLog,
    packet_info: PacketInfo,
    data_start_pos: u64,
    data_end_pos: Option<u64>,
}

impl<'s> WavReader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        // A Wave file is one large RIFF chunk, with the actual meta and audio data contained in
        // nested chunks. Therefore, the file starts with a RIFF chunk header (chunk ID & size).

        // The top-level chunk has the RIFF chunk ID. This is also the file marker.
        let marker = mss.read_quad_bytes()?;

        if marker != WAVE_STREAM_MARKER {
            return unsupported_error("wav: missing wave riff stream marker");
        }

        // The length of the top-level RIFF chunk. Must be atleast 4 bytes.
        let riff_len = mss.read_u32()?;

        if riff_len < 4 {
            return decode_error("wav: invalid riff length");
        }

        // The form type. Only the WAVE form is supported.
        let riff_form = mss.read_quad_bytes()?;

        if riff_form != WAVE_RIFF_FORM {
            error!("riff form is not wave ({})", String::from_utf8_lossy(&riff_form));

            return unsupported_error("wav: riff form is not wave");
        }

        // When ffmpeg encodes wave to stdout the riff (parent) and data (child) chunk lengths are
        // (2^32)-1 since the size is not known ahead of time.
        let mut riff_data_len =
            if riff_len < u32::MAX { Some(u64::from(riff_len - 4)) } else { None };

        // Some files declare a RIFF length shorter than the actual stream. If the length of the
        // stream is known, do not let a short RIFF length hide chunks that are present in it.
        if let Some(stream_len) = mss.byte_len() {
            let stream_data_len = stream_len.saturating_sub(mss.pos());
            riff_data_len =
                Some(riff_data_len.map_or(stream_data_len, |len| len.max(stream_data_len)));
        }

        let mut riff_chunks =
            ChunksReader::<RiffWaveChunks>::new(riff_data_len, ByteOrder::LittleEndian);

        let mut codec_params = AudioCodecParameters::new();
        let mut metadata: MetadataLog = Default::default();
        let mut packet_info = None;
        let mut fact = None;

        loop {
            let chunk = riff_chunks.next(&mut mss)?;

            // The last chunk should always be a data chunk, if it is not, then the stream is
            // unsupported.
            let Some(chunk) = chunk
            else {
                return unsupported_error("wav: missing data chunk");
            };

            match chunk {
                RiffWaveChunks::Format(fmt) => {
                    let format = fmt.parse(&mut mss)?;

                    // The Format chunk contains the block_align field and possible additional
                    // information to handle packetization and seeking.
                    let info = format.packet_info()?;
                    codec_params
                        .with_max_frames_per_packet(info.max_frames_per_packet.get())
                        .with_frames_per_block(info.frames_per_block.get());

                    // Append Format chunk fields to codec parameters.
                    append_format_params(&mut codec_params, format.format_data, format.sample_rate);

                    packet_info = Some(info);
                }
                RiffWaveChunks::Fact(fct) => {
                    fact = Some(fct.parse(&mut mss)?);
                }
                RiffWaveChunks::List(lst) => {
                    let list = lst.parse(&mut mss)?;

                    // Riff Lists can have many different forms, but WavReader only supports Info
                    // lists.
                    match &list.form {
                        b"INFO" => metadata.push(read_info_chunk(&mut mss, list.len)?),
                        _ => list.skip(&mut mss)?,
                    }
                }
                RiffWaveChunks::Data(dat) => {
                    let data = dat.parse(&mut mss)?;

                    // Record the bounds of the data chunk.
                    let data_start_pos = mss.pos();
                    let data_end_pos = data.len.map(|len| data_start_pos + u64::from(len));

                    // Create the track.
                    let mut track = Track::new(0);

                    track.with_codec_params(CodecParameters::Audio(codec_params));

                    let Some(packet_info) = packet_info
                    else {
                        return decode_error("wav: missing format chunk");
                    };

                    // Append Fact chunk fields to track.
                    if let Some(fact) = &fact {
                        append_fact_params(&mut track, fact);
                    }

                    // Append Data chunk fields to track.
                    if let Some(data_len) = data.len {
                        append_data_params(&mut track, u64::from(data_len), &packet_info);
                    }

                    // Instantiate the reader.
                    return Ok(WavReader {
                        reader: mss,
                        media_info: MediaInfo::from_track(&track),
                        tracks: vec![track],
                        chapters: opts.external_data.chapters,
                        metadata: opts.external_data.metadata.unwrap_or_default(),
                        packet_info,
                        data_start_pos,
                        data_end_pos,
                    });
                }
            }
        }
    }
}

impl Scoreable for WavReader<'_> {
    fn score(mut src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        // Perform simple scoring by testing that the RIFF stream marker and RIFF form are both
        // valid for WAVE.
        let riff_marker = src.read_quad_bytes()?;
        src.ignore_bytes(4)?;
        let riff_form = src.read_quad_bytes()?;

        if riff_marker != WAVE_STREAM_MARKER || riff_form != WAVE_RIFF_FORM {
            return Ok(Score::Unsupported);
        }

        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for WavReader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(WavReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[
            // WAVE RIFF form
            support_format!(
                WAVE_FORMAT_INFO,
                &["wav", "wave"],
                &["audio/vnd.wave", "audio/x-wav", "audio/wav", "audio/wave"],
                &[b"RIFF"]
            ),
        ]
    }
}

impl FormatReader for WavReader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &WAVE_FORMAT_INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        next_packet(
            &mut self.reader,
            &self.packet_info,
            &self.tracks,
            self.data_start_pos,
            self.data_end_pos.unwrap_or(u64::MAX),
        )
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.chapters.as_ref()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        if self.tracks.is_empty() {
            return seek_error(SeekErrorKind::Unseekable);
        }

        let track = &self.tracks[0];

        let required_ts = match to {
            // Frame timestamp given.
            SeekTo::Timestamp { ts, .. } => ts,
            // Time value given, calculate frame timestamp using the time base.
            SeekTo::Time { time, .. } => {
                // The timebase is required to calculate the timestamp.
                let tb = track.time_base.ok_or(Error::SeekError(SeekErrorKind::Unseekable))?;

                // If the timestamp overflows, the seek if out-of-range.
                tb.calc_timestamp(time).ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?
            }
        };

        // Negative timestamps are not allowed.
        if required_ts.is_negative() {
            return seek_error(SeekErrorKind::OutOfRange);
        }

        // If the total number of frames in the track is known, verify the desired frame timestamp
        // does not exceed it.
        if let Some(num_frames) = track.num_frames {
            if required_ts.get() as u64 > num_frames {
                return seek_error(SeekErrorKind::OutOfRange);
            }
        }

        debug!("seeking to frame_ts={required_ts}");

        // WAVE is not internally packetized for PCM codecs. Packetization is simulated by trying to
        // read a constant number of samples or blocks every call to next_packet. Therefore, a
        // packet begins wherever the data stream is currently positioned. Since timestamps on
        // packets should be determinstic, instead of seeking to the exact timestamp requested and
        // starting the next packet there, seek to a packet boundary. In this way, packets will have
        // the same timestamps regardless if the stream was seeked or not.
        let actual_ts = self.packet_info.get_actual_ts(required_ts);

        // Calculate the absolute byte offset of the desired audio frame.
        let seek_pos = self
            .packet_info
            .get_byte_pos(actual_ts)
            .and_then(|offset| self.data_start_pos.checked_add(offset))
            .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;

        // If the reader supports seeking we can seek directly to the frame's offset wherever it may
        // be.
        if self.reader.is_seekable() {
            self.reader.seek(SeekFrom::Start(seek_pos))?;
        }
        // If the reader does not support seeking, we can only emulate forward seeks by consuming
        // bytes. If the reader has to seek backwards, return an error.
        else {
            let current_pos = self.reader.pos();
            if seek_pos >= current_pos {
                self.reader.ignore_bytes(seek_pos - current_pos)?;
            }
            else {
                return seek_error(SeekErrorKind::ForwardOnly);
            }
        }

        debug!(
            "seeked to packet_ts={} (delta={})",
            actual_ts,
            actual_ts.saturating_delta(required_ts)
        );

        Ok(SeekedTo { track_id: 0, actual_ts, required_ts })
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.reader
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use symphonia_core::errors::{Error, SeekErrorKind};
    use symphonia_core::formats::prelude::*;
    use symphonia_core::io::MediaSourceStream;

    use super::WavReader;

    fn riff_chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(tag);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() & 1 == 1 {
            out.push(0);
        }
        out
    }

    fn pcm_wav(riff_len_short_by: u32) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&8000u32.to_le_bytes());
        fmt.extend_from_slice(&16000u32.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        let fmt = riff_chunk(b"fmt ", &fmt);

        let samples: Vec<u8> = (0..8i16).flat_map(|v| v.to_le_bytes()).collect();
        let data = riff_chunk(b"data", &samples);

        let body_len = 4 + fmt.len() + data.len();
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&((body_len as u32) - riff_len_short_by).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(&fmt);
        file.extend_from_slice(&data);
        file
    }

    fn ima_adpcm_wav(bits_per_sample: u16) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&17u16.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&44100u32.to_le_bytes());
        fmt.extend_from_slice(&33192u32.to_le_bytes());
        fmt.extend_from_slice(&8u16.to_le_bytes());
        fmt.extend_from_slice(&bits_per_sample.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&[0, 0]);
        let fmt = riff_chunk(b"fmt ", &fmt);

        let data = riff_chunk(b"data", &[0u8; 16]);

        let body_len = 4 + fmt.len() + data.len();
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&(body_len as u32).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(&fmt);
        file.extend_from_slice(&data);
        file
    }

    #[test]
    fn wav_ima_adpcm_reads_blocks_with_bits_per_sample_3() {
        let file = ima_adpcm_wav(3);
        let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
        let mut reader = WavReader::try_new(mss, FormatOptions::default()).unwrap();

        match &reader.tracks()[0].codec_params {
            Some(symphonia_core::codecs::CodecParameters::Audio(audio)) => {
                assert_eq!(audio.frames_per_block, Some(9));
            }
            _ => panic!("expected audio codec parameters"),
        }

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.data.len(), 16);
        assert_eq!(packet.dur.get(), 18);
        assert!(reader.next_packet().unwrap().is_none());
    }

    #[test]
    fn wav_reads_when_riff_length_is_short() {
        let file = pcm_wav(12);
        let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
        let mut reader = WavReader::try_new(mss, FormatOptions::default()).unwrap();

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.data.len(), 16);
        assert!(reader.next_packet().unwrap().is_none());
    }
    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31) ^ (i >> 8)) as u8).collect()
    }

    fn adpcm_wav(format_tag: u16, channels: u16, block_align: u16, data: &[u8]) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&format_tag.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&44100u32.to_le_bytes());
        fmt.extend_from_slice(&44100u32.to_le_bytes());
        fmt.extend_from_slice(&block_align.to_le_bytes());
        fmt.extend_from_slice(&4u16.to_le_bytes());
        let extra_size: u16 = if format_tag == 2 { 32 } else { 2 };
        fmt.extend_from_slice(&extra_size.to_le_bytes());
        fmt.extend_from_slice(&vec![0u8; usize::from(extra_size)]);
        let fmt = riff_chunk(b"fmt ", &fmt);

        let data = riff_chunk(b"data", data);

        let body_len = 4 + fmt.len() + data.len();
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&(body_len as u32).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(&fmt);
        file.extend_from_slice(&data);
        file
    }

    fn pcm_wav_with_data(data: &[u8]) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&8000u32.to_le_bytes());
        fmt.extend_from_slice(&16000u32.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        let fmt = riff_chunk(b"fmt ", &fmt);

        let data = riff_chunk(b"data", data);

        let body_len = 4 + fmt.len() + data.len();
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&(body_len as u32).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(&fmt);
        file.extend_from_slice(&data);
        file
    }

    fn open_wav(file: Vec<u8>) -> WavReader<'static> {
        let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
        WavReader::try_new(mss, FormatOptions::default()).unwrap()
    }

    fn packets_from_start(reader: &mut WavReader<'_>) -> Vec<(i64, Vec<u8>)> {
        let mut packets = Vec::new();
        while let Some(packet) = reader.next_packet().unwrap() {
            packets.push((packet.pts.get(), packet.data.to_vec()));
        }
        packets
    }

    fn check_seek_and_back(
        reader: &mut WavReader<'_>,
        from_start: &[(i64, Vec<u8>)],
        packet_frames: i64,
    ) {
        let place = 2 * packet_frames + packet_frames / 2;
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(place), track_id: 0 })
            .unwrap();
        assert_eq!(landed.actual_ts.get(), 2 * packet_frames);
        assert!(landed.actual_ts.get() <= place);

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts.get(), landed.actual_ts.get());
        assert!(packet.pts.get() <= place);
        let expected = from_start
            .iter()
            .find(|(pts, _)| *pts == packet.pts.get())
            .expect("the packet was read from the start");
        assert_eq!(&packet.data[..], &expected.1[..]);

        let back = packet_frames + packet_frames / 4;
        let landed = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(back), track_id: 0 })
            .unwrap();
        assert_eq!(landed.actual_ts.get(), packet_frames);
        assert!(landed.actual_ts.get() <= back);

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts.get(), landed.actual_ts.get());
        assert!(packet.pts.get() <= back);
        let expected = from_start
            .iter()
            .find(|(pts, _)| *pts == packet.pts.get())
            .expect("the packet was read from the start");
        assert_eq!(&packet.data[..], &expected.1[..]);
    }

    fn check_end_and_after(reader: &mut WavReader<'_>, num_frames: i64) {
        let landed = reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp { ts: Timestamp::new(num_frames), track_id: 0 },
            )
            .unwrap();
        assert_eq!(landed.actual_ts.get(), num_frames);
        assert!(reader.next_packet().unwrap().is_none());

        let refused = reader.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp { ts: Timestamp::new(num_frames + 1), track_id: 0 },
        );
        assert!(matches!(refused, Err(Error::SeekError(SeekErrorKind::OutOfRange))));
    }

    fn check_adpcm_seek(
        format_tag: u16,
        channels: u16,
        block_align: u16,
        blocks_per_packet: usize,
        frames_per_block: u64,
    ) {
        let packet_frames = blocks_per_packet as u64 * frames_per_block;
        let data = pattern(6 * blocks_per_packet * usize::from(block_align));
        let file = adpcm_wav(format_tag, channels, block_align, &data);
        let mut reader = open_wav(file);
        let from_start = packets_from_start(&mut reader);
        assert_eq!(from_start.len(), 6);
        assert_eq!(from_start[0].0, 0);
        assert_eq!(from_start[1].0, packet_frames as i64);

        check_seek_and_back(&mut reader, &from_start, packet_frames as i64);
        check_end_and_after(&mut reader, 6 * packet_frames as i64);
    }

    #[test]
    fn wav_ima_adpcm_mono_seeks() {
        check_adpcm_seek(0x0011, 1, 8, 128, 9);
    }

    #[test]
    fn wav_ima_adpcm_stereo_seeks() {
        check_adpcm_seek(0x0011, 2, 16, 128, 9);
    }

    #[test]
    fn wav_ms_adpcm_seeks() {
        check_adpcm_seek(0x0002, 1, 8, 288, 4);
    }

    #[test]
    fn wav_pcm_seek_stays_as_it_is() {
        let packet_frames = 1152u64;
        let data = pattern(6 * 1152 * 2);
        let file = pcm_wav_with_data(&data);
        let mut reader = open_wav(file);
        let from_start = packets_from_start(&mut reader);
        assert_eq!(from_start.len(), 6);

        check_seek_and_back(&mut reader, &from_start, packet_frames as i64);
        check_end_and_after(&mut reader, 6 * packet_frames as i64);
    }
}
