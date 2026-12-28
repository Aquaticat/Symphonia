// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_MP3};
use symphonia_core::support_format;

use symphonia_core::errors::{
    Error, Result, SeekErrorKind, decode_error, seek_error, unsupported_error,
};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia_core::formats::well_known::FORMAT_ID_ISOMP4;
use symphonia_core::io::*;
use symphonia_core::meta::{Metadata, MetadataLog};
use symphonia_core::units::Time;

use std::collections::HashMap;
use std::io::{Seek, SeekFrom};
use std::num::NonZero;
use std::sync::Arc;

use crate::atoms::{AtomError, AtomIterator, AtomType, ReadAtom};
use crate::atoms::{
    ElstAtom, FtypAtom, HandlerType, MetaAtom, MoofAtom, MoovAtom, SidxAtom, TrakAtom,
};
use crate::stream::*;

use log::{debug, info, trace, warn};

const ISOMP4_FORMAT_INFO: FormatInfo = FormatInfo {
    format: FORMAT_ID_ISOMP4,
    short_name: "isomp4",
    long_name: "ISO Base Media File Format",
};

/// Trimming information for a track, in the track's media timebase units.
#[derive(Copy, Clone, Debug)]
struct TrackTrim {
    /// The number of leading media frames before the kept sound starts.
    delay: Duration,
    /// The duration of the kept sound, or `None` if the end is unknown.
    duration: Option<Duration>,
}

pub struct TrackState {
    /// The track number.
    track_num: usize,
    /// The track ID.
    track_id: u32,
    /// The current segment.
    cur_seg: usize,
    /// The current sample index relative to the track.
    next_sample: u32,
    /// The current sample byte position relative to the start of the track.
    next_sample_pos: u64,
    /// Trimming information, if the track is trimmed.
    trim: Option<TrackTrim>,
    /// Whether the codec has a fixed block length.
    is_fixed_block: bool,
    /// The last sample number, if known from the sample table.
    last_sample: Option<u32>,
    /// The total media duration before trimming, if known.
    media_total: Option<u64>,
}

impl TrackState {
    pub fn make(track_num: usize, trak: &TrakAtom, timespan: &TimeSpan) -> (Self, Track) {
        let mut track = Track::new(trak.tkhd.id);

        // Create the codec parameters using the sample description atom.
        if let Some(codec_params) = trak.mdia.minf.stbl.stsd.make_codec_params() {
            track.with_codec_params(codec_params);
        }

        // Populate timing information.
        track
            .with_time_base(TimeBase::from_recip(timespan.timescale))
            .with_duration(timespan.duration);

        // If the track is an audio track, and the timescale is equal to the sample rate, then the
        // number of frames is equal to the duration. This is the case for almost all audio tracks.
        // If not, there is no generic, low overhead, & precise way to determine the number of
        // frames.
        if let Some(CodecParameters::Audio(audio)) = &track.codec_params {
            if let Some(sample_rate) = audio.sample_rate {
                if sample_rate == timespan.timescale.get() {
                    track.with_num_frames(timespan.duration.get());
                }
            }
        }

        let is_fixed_block = match &track.codec_params {
            Some(CodecParameters::Audio(audio)) => {
                audio.codec == CODEC_ID_AAC || audio.codec == CODEC_ID_MP3
            }
            _ => false,
        };

        let state = Self {
            track_num,
            track_id: trak.tkhd.id,
            cur_seg: 0,
            next_sample: 0,
            next_sample_pos: 0,
            trim: None,
            is_fixed_block,
            last_sample: None,
            media_total: None,
        };

        (state, track)
    }
}

/// Information regarding the next sample.
#[derive(Debug)]
struct NextSampleInfo {
    /// The track number of the next sample.
    track_num: usize,
    /// The track id.
    track_id: u32,
    /// The timestamp of the next sample.
    ts: Timestamp,
    /// The timestamp expressed in seconds.
    time: Time,
    /// The duration of the next sample.
    dur: Duration,
    /// The segment containing the next sample.
    seg_idx: usize,
}

/// Information regarding a sample.
#[derive(Debug)]
struct SampleDataInfo {
    /// The position of the sample in the track.
    pos: u64,
    /// The length of the sample.
    len: u32,
}

/// A representation of time, defining a duration relative to a specific frequency
#[derive(Debug)]
pub struct TimeSpan {
    pub timescale: NonZero<u32>,
    pub duration: Duration,
}

impl Default for TimeSpan {
    fn default() -> Self {
        Self { timescale: NonZero::new(1).expect("1 is non-zero"), duration: Duration::ZERO }
    }
}

impl TimeSpan {
    pub fn new(timescale: NonZero<u32>, duration: Duration) -> Self {
        TimeSpan { timescale, duration }
    }
}

fn rescale_duration_floor(value: u64, from_timescale: u32, to_timescale: u32) -> Option<u64> {
    let scaled =
        u128::from(value).checked_mul(u128::from(to_timescale))? / u128::from(from_timescale);
    u64::try_from(scaled).ok()
}

fn parse_itunsmpb(value: &str, total: Option<u64>) -> Option<TrackTrim> {
    let mut fields = [0u64; 4];
    let mut count = 0;

    for token in value.split_ascii_whitespace() {
        if count < fields.len() {
            fields[count] = u64::from_str_radix(token, 16).ok()?;
        }
        count += 1;
        if count == fields.len() {
            break;
        }
    }

    if count < fields.len() {
        warn!("isomp4: ignoring malformed iTunSMPB comment");
        return None;
    }

    let Some(total) = total
    else {
        warn!("isomp4: ignoring iTunSMPB comment without a known track length");
        return None;
    };

    let delay = fields[1];
    let padding = fields[2];
    let duration = fields[3];

    if delay.checked_add(duration)?.checked_add(padding)? != total {
        warn!("isomp4: ignoring iTunSMPB comment that does not match the track length");
        return None;
    }

    Some(TrackTrim { delay: Duration::new(delay), duration: Some(Duration::new(duration)) })
}

fn edit_list_trim(
    elst: &ElstAtom,
    movie_timescale: u32,
    media_timescale: u32,
    total: Option<u64>,
    has_itunsmpb: bool,
) -> Option<TrackTrim> {
    let mut edit = None;
    let mut seen_real_edit = false;

    for entry in &elst.entries {
        if entry.media_time == -1 {
            // An empty edit delays the start of the whole track. The delay is not sound to cut, so
            // leave it out and only use the real edit.
            if seen_real_edit {
                warn!("isomp4: ignoring edit list with an empty edit after a real edit");
                return None;
            }
        }
        else if entry.media_time >= 0 {
            if seen_real_edit {
                warn!("isomp4: ignoring edit list with more than one real edit");
                return None;
            }
            seen_real_edit = true;
            edit = Some(entry);
        }
        else {
            warn!("isomp4: ignoring edit list with an invalid media time");
            return None;
        }
    }

    let edit = edit?;

    if edit.media_rate_int != 1 || edit.media_rate_frac != 0 {
        warn!("isomp4: ignoring edit list with a media rate other than 1");
        return None;
    }

    let delay = u64::try_from(edit.media_time).ok()?;

    if let Some(total) = total {
        if delay >= total {
            warn!("isomp4: ignoring edit list whose start is past the end of the track");
            return None;
        }
    }

    // The movie timescale may be coarser than the media timescale, so a whole-track edit can
    // differ from the media length by less than one movie tick after conversion.
    let tolerance = if movie_timescale == media_timescale {
        0
    }
    else {
        u64::from(media_timescale.div_ceil(movie_timescale))
    };

    let duration = if edit.segment_duration == 0 {
        // The end of the edit is unknown, so only the start can be cut.
        None
    }
    else {
        let mut kept =
            rescale_duration_floor(edit.segment_duration, movie_timescale, media_timescale)?;

        if let Some(total) = total {
            let Some(mut end) = delay.checked_add(kept)
            else {
                warn!("isomp4: ignoring edit list longer than the track");
                return None;
            };

            if !has_itunsmpb
                && end < total
                && u128::from(total - end) * u128::from(movie_timescale)
                    < u128::from(media_timescale)
            {
                // A whole-track edit that rounds down to less than one movie tick before the end
                // of the media cuts nothing.
                kept = total - delay;
                end = total;
            }

            if end > total && end - total > tolerance {
                warn!("isomp4: ignoring edit list longer than the track");
                return None;
            }
        }

        Some(Duration::new(kept))
    };

    let duration = duration.map(|duration| {
        if let Some(total) = total {
            let max_kept = total.saturating_sub(delay);
            duration.min(Duration::new(max_kept))
        }
        else {
            duration
        }
    });

    Some(TrackTrim { delay: Duration::new(delay), duration })
}

fn determine_trim(
    trak: &TrakAtom,
    movie_timescale: u32,
    media_timescale: u32,
    total: Option<u64>,
    itunsmpb: Option<&str>,
) -> Option<TrackTrim> {
    let itun = itunsmpb.and_then(|value| parse_itunsmpb(value, total));

    if let Some(elst) = trak.edts.as_ref().and_then(|edts| edts.elst.as_ref()) {
        let edit = edit_list_trim(elst, movie_timescale, media_timescale, total, itun.is_some());

        if let (Some(edit), Some(itun)) = (edit, itun) {
            let start_diff = edit.delay.get().abs_diff(itun.delay.get());

            let end_diff = match (edit.duration, itun.duration) {
                (Some(edit_dur), Some(itun_dur)) => {
                    let edit_end = edit.delay.get().saturating_add(edit_dur.get());
                    let itun_end = itun.delay.get().saturating_add(itun_dur.get());
                    Some(edit_end.abs_diff(itun_end))
                }
                _ => None,
            };

            let within_tick = |diff: u64| {
                u128::from(diff) * u128::from(movie_timescale) <= u128::from(media_timescale)
            };

            if within_tick(start_diff) && end_diff.is_some_and(within_tick) {
                return Some(itun);
            }
        }

        return edit;
    }

    itun
}

fn apply_track_trim(track: &mut Track, trim: TrackTrim, total: Option<u64>, media_timescale: u32) {
    let delay = trim.delay.get();

    if delay > 0 {
        if let Ok(delay_ts) = i64::try_from(delay) {
            track.with_start_ts(Timestamp::from(-delay_ts));
        }
    }

    let sample_rate_matches = match &track.codec_params {
        Some(CodecParameters::Audio(audio)) => audio.sample_rate == Some(media_timescale),
        _ => false,
    };

    if sample_rate_matches {
        if let Ok(delay32) = u32::try_from(delay) {
            if delay32 > 0 {
                track.with_delay(delay32);
            }
        }

        if let Some(duration) = trim.duration {
            let kept = duration.get();

            if let Some(total) = total {
                let padding = total.saturating_sub(delay).saturating_sub(kept);
                if let Ok(padding32) = u32::try_from(padding) {
                    if padding32 > 0 {
                        track.with_padding(padding32);
                    }
                }
            }

            track.with_num_frames(kept);
            track.with_duration(duration);
        }
        else if let Some(total) = total {
            let kept = total.saturating_sub(delay);
            track.with_num_frames(kept);
            track.with_duration(Duration::new(kept));
        }
    }
    else if let Some(duration) = trim.duration {
        track.with_duration(duration);
    }
}

/// ISO Base Media File Format (MP4, M4A, MOV, etc.) demultiplexer.
///
/// `IsoMp4Reader` implements a demuxer for the ISO Base Media File Format.
pub struct IsoMp4Reader<'s> {
    iter: AtomIterator<MediaSourceStream<'s>>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    metadata: MetadataLog,
    /// Segments of the movie. Sorted in ascending order by sequence number.
    segs: Vec<Box<dyn StreamSegment>>,
    /// State tracker for each track.
    track_states: Vec<TrackState>,
    /// Optional, movie extends atom used for fragmented streams.
    moov: Arc<MoovAtom>,
}

impl<'s> IsoMp4Reader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        // To get to beginning of the atom.
        mss.seek_buffered_rel(-4);

        let is_seekable = mss.is_seekable();

        let mut ftyp = None;
        let mut moov = None;

        // Get the total length of the stream, if possible.
        let total_len = if is_seekable {
            let pos = mss.pos();
            let len = mss.seek(SeekFrom::End(0))?;
            mss.seek(SeekFrom::Start(pos))?;
            info!("stream is seekable with len={len} bytes.");
            Some(len)
        }
        else {
            None
        };

        let mut metadata = opts.external_data.metadata.unwrap_or_default();
        let mut itunsmpb = None;

        // Parse all atoms if the stream is seekable, otherwise parse all atoms up-to the mdat atom.
        let mut it = AtomIterator::new(mss, total_len);
        // Maps each track id to its cumulative duration (TimeSpan) as parsed from the segment
        // index.
        let mut sidx_timespans: HashMap<u32, TimeSpan> = HashMap::new();

        while let Some(header) = it.next_header()? {
            // Top-level atoms.
            match header.atom_type() {
                AtomType::FileType => {
                    ftyp = Some(it.read_atom::<FtypAtom>()?);
                }
                AtomType::Movie => {
                    moov = Some(it.read_atom::<MoovAtom>()?);
                }
                AtomType::SegmentIndex => {
                    let sidx = it.read_atom::<SidxAtom>()?;

                    // Calculate the total duration, per track, from the segment index atoms.
                    let sidx_timespan = sidx_timespans
                        .entry(sidx.reference_id)
                        .or_insert(TimeSpan::new(sidx.timescale, Duration::ZERO));

                    if sidx_timespan.timescale != sidx.timescale {
                        return unsupported_error(
                            "isomp4: different sidx timescale for the same track",
                        );
                    }

                    // Don't overflow.
                    // TODO: Duration should maybe be None since SIDX is non-authoritative.
                    sidx_timespan.duration = sidx_timespan
                        .duration
                        .checked_add(Duration::new(sidx.total_duration))
                        .ok_or(Error::DecodeError("isomp4: sidx total duration overflow"))?
                }
                AtomType::MediaData | AtomType::MovieFragment => {
                    // The mdat atom contains the codec bitstream data. For fragmented streams, a
                    // moof + mdat pair is required. If the ftyp and moov atoms have been read, then
                    // the top-level atom scan can exit here and begin playback immediately as an
                    // optimization. If not, then the scan must continue.
                    //
                    // The scan must also exit if the source is unseekable because in that case
                    // the format reader cannot skip past these atoms without dropping packets.
                    let is_playable = moov.is_some() && ftyp.is_some();

                    if is_playable || !is_seekable {
                        if !is_playable {
                            warn!("mp4 is not streamable.");
                        }
                        break;
                    }
                }
                AtomType::Meta => {
                    // Read the metadata atom and append it to the log.
                    let mut meta = it.read_atom::<MetaAtom>()?;

                    if meta.itunsmpb.is_some() {
                        itunsmpb = meta.itunsmpb.take();
                    }

                    if let Some(rev) = meta.take_metadata() {
                        metadata.push(rev);
                    }
                }
                AtomType::Free => (),
                AtomType::Skip => (),
                _ => {
                    info!("skipping top-level atom: {:?}.", header.atom_type());
                }
            }
        }

        if ftyp.is_none() {
            return unsupported_error("isomp4: missing ftyp atom");
        }

        if moov.is_none() {
            return unsupported_error("isomp4: missing moov atom");
        }

        // If the top-level atom scan iterated across the entire source (e.g., if moov was the last
        // atom), then the iterator must return to the first moof or mdat atom. This is only
        // possible if the source is seekable. If it's not, then the media will be effectively
        // unplayable.
        if is_seekable && it.pending().is_none() {
            let mut mss = it.into_inner();
            mss.seek(SeekFrom::Start(0))?;

            it = AtomIterator::new(mss, total_len);

            while let Some(header) = it.next_header()? {
                if let AtomType::MovieFragment | AtomType::MediaData = header.atom_type() {
                    break;
                }
            }
        }

        // Fragments (moof + mdat pairs) are streamed. So if the pending atom is a moof, seek the
        // iterator to the start of the moof atom.
        if let Some(atom) = it.pending() {
            if atom.atom_type() == AtomType::MovieFragment {
                it.seek_atom_start()?;
            }
        }

        let mut moov = moov.expect("moov is checked for None above");

        if moov.is_fragmented() {
            if !sidx_timespans.is_empty() {
                info!("stream is segmented with a segment index.");
            }
            else {
                info!("stream is segmented without a segment index.");
            }
        }

        if let Some(udta) = moov.udta.as_mut() {
            if let Some(meta) = udta.meta.as_mut() {
                if meta.itunsmpb.is_some() {
                    itunsmpb = meta.itunsmpb.take();
                }
            }
        }

        if let Some(rev) = moov.take_metadata() {
            metadata.push(rev);
        }

        let is_fragmented = moov.is_fragmented();
        let movie_timescale = moov.mvhd.timescale.get();

        // Create a track and track state for each Track (trak) atom.
        let mut tracks = Vec::with_capacity(moov.traks.len());
        let mut track_states = Vec::with_capacity(moov.traks.len());

        for (t, trak) in moov.traks.iter().enumerate() {
            // Determine the timespan of the track.
            let timespan = if is_fragmented {
                // If fragmented, prefer the duration from the sidx, if it is provided. Otherwise,
                // fallback to the mdhd.
                sidx_timespans
                    .get(&trak.tkhd.id)
                    .map(|sidx_tspan| TimeSpan::new(sidx_tspan.timescale, sidx_tspan.duration))
                    .unwrap_or_else(|| {
                        TimeSpan::new(trak.mdia.mdhd.timescale, trak.mdia.mdhd.duration.into())
                    })
            }
            else {
                // If non-fragmented, use the total duration (media timescale) from the track's
                // stts atom. This is the duration of all samples that will be yielded before any
                // edit list or gapless comment is applied.
                let duration = Duration::from(trak.mdia.minf.stbl.stts.total_duration);

                TimeSpan::new(trak.mdia.mdhd.timescale, duration)
            };

            let media_total = if is_fragmented {
                if timespan.duration == Duration::ZERO {
                    None
                }
                else {
                    Some(timespan.duration.get())
                }
            }
            else {
                Some(trak.mdia.minf.stbl.stts.total_duration)
            };

            let (mut track_state, mut track) = TrackState::make(t, trak, &timespan);

            track_state.media_total = media_total;

            if !is_fragmented {
                track_state.last_sample = trak.mdia.minf.stbl.stsz.sample_count.checked_sub(1);
            }

            if trak.mdia.hdlr.handler_type == HandlerType::Sound {
                if let Some(trim) = determine_trim(
                    trak,
                    movie_timescale,
                    trak.mdia.mdhd.timescale.get(),
                    media_total,
                    itunsmpb.as_deref(),
                ) {
                    apply_track_trim(&mut track, trim, media_total, trak.mdia.mdhd.timescale.get());
                    track_state.trim = Some(trim);
                }
            }

            tracks.push(track);
            track_states.push(track_state);
        }

        // The number of tracks specified in the moov atom must match the number in the mvex atom.
        if let Some(mvex) = &moov.mvex {
            if mvex.trexs.len() != moov.traks.len() {
                return decode_error("isomp4: mvex and moov track number mismatch");
            }
        }

        // The moov atom will be shared among all segments and the demuxer using an Arc.
        let moov = Arc::new(moov);

        let segs: Vec<Box<dyn StreamSegment>> = vec![Box::new(MoovSegment::new(moov.clone()))];

        // Populate media information.
        let mut media_info = MediaInfo::new();
        media_info.with_time_base(TimeBase::from_recip(moov.mvhd.timescale));
        media_info.with_duration(Duration::new(moov.mvhd.duration));

        Ok(IsoMp4Reader { iter: it, media_info, tracks, metadata, track_states, segs, moov })
    }

    /// Idempotently gets information regarding the next sample of the media stream. This function
    /// selects the next sample with the lowest timestamp of all tracks.
    fn next_sample_info(&self) -> Result<Option<NextSampleInfo>> {
        let mut earliest = None;

        // TODO: Consider returning samples based on lowest byte position in the track instead of
        // timestamp. This may be important if video tracks are ever decoded (i.e., DTS vs. PTS).

        for (state, track) in self.track_states.iter().zip(&self.tracks) {
            // Get the timebase of the track used to calculate the presentation time.
            let tb = track.time_base.expect("track always created with a timebase");

            // Get the next timestamp for the next sample of the current track. The next sample may
            // be in a future segment.
            for (seg_idx_delta, seg) in self.segs[state.cur_seg..].iter().enumerate() {
                // Try to get the timestamp for the next sample of the track from the segment.
                if let Some(timing) = seg.sample_timing(state.track_num, state.next_sample)? {
                    // Calculate the presentation time using the timestamp.
                    let Some(ts) = timing.ts.try_into().ok()
                    else {
                        return Ok(None);
                    };

                    let Some(sample_time) = tb.calc_time(ts)
                    else {
                        return Ok(None);
                    };

                    // Compare the presentation time of the sample from this track to other tracks,
                    // and select the track with the earliest presentation time.
                    match earliest {
                        Some(NextSampleInfo { time, .. }) if time <= sample_time => {
                            // Earliest is less than or equal to the track's next sample
                            // presentation time. No need to update earliest.
                        }
                        _ => {
                            // Earliest was either None, or greater than the track's next sample
                            // presentation time. Update earliest.
                            earliest = Some(NextSampleInfo {
                                track_num: state.track_num,
                                track_id: state.track_id,
                                ts,
                                time: sample_time,
                                dur: Duration::from(timing.dur),
                                seg_idx: seg_idx_delta + state.cur_seg,
                            });
                        }
                    }

                    // Either the next sample of the track had the earliest presentation time seen
                    // thus far, or it was greater than those from other tracks, but there is no
                    // reason to check samples in future segments.
                    break;
                }
            }
        }

        Ok(earliest)
    }

    fn fixed_block_shortfall(
        &self,
        track_num: usize,
        sample_num: u32,
        timing_ts: u64,
        timing_dur: u32,
    ) -> Duration {
        let state = &self.track_states[track_num];

        if !state.is_fixed_block {
            return Duration::ZERO;
        }

        let Some(total) = state.media_total
        else {
            return Duration::ZERO;
        };

        let is_last = match state.last_sample {
            Some(last) => sample_num == last,
            None => timing_ts.checked_add(u64::from(timing_dur)) == Some(total),
        };

        if !is_last || sample_num == 0 {
            return Duration::ZERO;
        }

        let prev_sample = sample_num - 1;
        let mut prev_dur = None;

        for seg in &self.segs {
            if seg.track_sample_range(track_num).contains(&prev_sample) {
                if let Ok(Some(prev_timing)) = seg.sample_timing(track_num, prev_sample) {
                    prev_dur = Some(prev_timing.dur);
                }
                break;
            }
        }

        match prev_dur {
            Some(prev_dur) if prev_dur > timing_dur => {
                Duration::new(u64::from(prev_dur - timing_dur))
            }
            _ => Duration::ZERO,
        }
    }

    fn consume_next_sample(&mut self, info: &NextSampleInfo) -> Result<Option<SampleDataInfo>> {
        // Get the track state.
        let track = &mut self.track_states[info.track_num];

        // Get the segment associated with the sample.
        let seg = &self.segs[info.seg_idx];

        // Get the sample data descriptor.
        let sample_data_desc = seg.sample_data(track.track_num, track.next_sample, false)?;

        // The sample base position in the sample data descriptor remains constant if the sample
        // followed immediately after the previous sample. In this case, the track state's
        // next_sample_pos is the position of the current sample. If the base position has jumped,
        // then the base position is the position of current the sample.
        let pos = if sample_data_desc.base_pos > track.next_sample_pos {
            sample_data_desc.base_pos
        }
        else {
            track.next_sample_pos
        };

        // Advance the track's current segment to the next sample's segment.
        track.cur_seg = info.seg_idx;

        // Advance the track's next sample number and position.
        track.next_sample += 1;
        track.next_sample_pos = pos + u64::from(sample_data_desc.size);

        Ok(Some(SampleDataInfo { pos, len: sample_data_desc.size }))
    }

    fn try_read_more_segments(&mut self) -> Result<bool> {
        // If all tracks ended in the last segment, then do not try to read anymore segments.
        //
        // Note, there will always be one segment because the moov atom was converted into a segment
        // when the reader was instantiated.
        let last_seg = self.segs.last().expect("always at least one segment from moov atom");
        if last_seg.all_tracks_ended() {
            return Ok(false);
        }

        // Remember the last top-level atom in case the walk ends without a new segment.
        let mut last_header = self.iter.pending().copied();

        // The inner reader of the atom iterator has been used/seeked around to read packets, so
        // resync the reader and iterator by seeking to the end of the current pending atom. Under
        // regular circumstances, no actual expensive seek operation is performed since the reader
        // should be at the end of the last iterated atom if we are trying to read another.
        match self.iter.seek_atom_end() {
            Ok(_) | Err(AtomError::NoPendingAtom) => (),
            Err(_) => return decode_error("sync lost"),
        };

        // Continue iterating over atoms until a segment (a moof + mdat atom pair) is found. All
        // other atoms will be ignored.
        loop {
            let header = match self.iter.next_header() {
                Ok(Some(header)) => *header,
                Ok(None) => break,
                // If fragmented, an EOF is the only way to truly detect the end of stream.
                Err(AtomError::Other(Error::IoError(err)))
                    if self.moov.is_fragmented()
                        && err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                // Passthrough other errors.
                Err(err) => return Err(err.into()),
            };

            last_header = Some(header);

            match header.atom_type() {
                AtomType::MediaData => {
                    return Ok(true);
                }
                AtomType::MovieFragment => {
                    let moof = self.iter.read_atom::<MoofAtom>()?;

                    // A moof segment can only be created if the media is fragmented.
                    if self.moov.is_fragmented() {
                        // Get the last segment.
                        let last_seg =
                            self.segs.last().expect("always at least one segment from moov atom");

                        // Create a new segment for the moof atom.
                        let seg = MoofSegment::new(moof, self.moov.clone(), last_seg.as_ref());

                        // Segments should have a monotonic sequence number.
                        if seg.sequence_num() <= last_seg.sequence_num() {
                            warn!("moof fragment has a non-monotonic sequence number.");
                        }

                        // Push the segment.
                        self.segs.push(Box::new(seg));
                    }
                    else {
                        return decode_error("isomp4: moof atom present without mvex atom");
                    }
                }
                _ => {
                    trace!("skipping atom: {:?}.", header.atom_type());
                }
            }
        }

        // If a top-level atom was pending, keep it pending so that samples can still be read and a
        // later walk resumes at its end.
        if let Some(header) = last_header {
            self.iter.restart_atom(header);
        }

        // If no atoms were returned above, then the end-of-stream has been reached.
        Ok(false)
    }

    fn seek_track_by_time(&mut self, track_num: usize, time: Time) -> Result<SeekedTo> {
        // Convert time to timestamp for the track.
        if let Some(track) = self.tracks.get(track_num) {
            let tb = track.time_base.expect("track always created with a timebase");
            let ts = tb.calc_timestamp(time).ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;
            self.seek_track_by_ts(track_num, ts)
        }
        else {
            seek_error(SeekErrorKind::Unseekable)
        }
    }

    fn seek_track_by_ts(&mut self, track_num: usize, ts: Timestamp) -> Result<SeekedTo> {
        debug!("seeking track_num={track_num} to frame_ts={ts}");

        struct SeekLocation {
            seg_idx: usize,
            sample_num: u32,
        }

        let trim = self.track_states[track_num].trim;
        let delay = trim.map_or(Duration::ZERO, |trim| trim.delay);

        // The requested timestamp is in the kept sound, which starts at 0. Translate it to the
        // media timeline, where the lead-in lies below 0.
        let media_ts = ts.checked_add(delay).ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;

        if media_ts.is_negative() {
            return seek_error(SeekErrorKind::OutOfRange);
        }

        if let Some(trim) = trim {
            if let Some(duration) = trim.duration {
                if let Ok(max_ts) = i64::try_from(duration.get()) {
                    if ts > Timestamp::new(max_ts) {
                        return seek_error(SeekErrorKind::OutOfRange);
                    }
                }
            }
        }

        let mut seg_skip = 0;

        let seek_loc = 'locate: loop {
            // Iterate over all segments and attempt to find the segment and sample number that
            // contains the desired timestamp. Skip segments already examined.
            for (seg_idx, seg) in self.segs.iter().enumerate().skip(seg_skip) {
                if let Some(sample_num) = seg.ts_sample(track_num, media_ts.get() as u64)? {
                    break 'locate SeekLocation { seg_idx, sample_num };
                }

                // Mark the segment as examined.
                seg_skip = seg_idx + 1;
            }

            // Otherwise, try to read more segments from the stream.
            if !self.try_read_more_segments()? {
                return seek_error(SeekErrorKind::OutOfRange);
            }
        };

        let seg = &self.segs[seek_loc.seg_idx];

        // Get the sample timing.
        let timing = match seg.sample_timing(track_num, seek_loc.sample_num)? {
            Some(t) => t,
            None => return seek_error(SeekErrorKind::OutOfRange),
        };

        // Try to convert the sample timing to a timestamp.
        let actual_media_ts = match Timestamp::try_from(timing.ts) {
            Ok(ts) => ts,
            _ => return seek_error(SeekErrorKind::OutOfRange),
        };

        let actual_ts = actual_media_ts.saturating_sub(delay);

        // Get the sample information.
        let data_desc = seg.sample_data(track_num, seek_loc.sample_num, true)?;

        // Update the track's next sample information to point to the seeked sample.
        let track = &mut self.track_states[track_num];
        track.cur_seg = seek_loc.seg_idx;
        track.next_sample = seek_loc.sample_num;
        track.next_sample_pos = data_desc.base_pos
            + match data_desc.offset {
                Some(o) => o,
                None => return seek_error(SeekErrorKind::OutOfRange),
            };

        debug!(
            "seeked track_num={} (track_id={}) to packet_ts={} (delta={})",
            track_num,
            track.track_id,
            actual_ts,
            actual_ts.saturating_delta(ts),
        );

        Ok(SeekedTo { track_id: track.track_id, required_ts: ts, actual_ts })
    }
}

impl Scoreable for IsoMp4Reader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for IsoMp4Reader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(IsoMp4Reader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[support_format!(
            ISOMP4_FORMAT_INFO,
            &["mp4", "m4a", "m4p", "m4b", "m4r", "m4v", "mov"],
            &["video/mp4", "audio/m4a"],
            &[b"ftyp"] // Top-level atoms
        )]
    }
}

impl FormatReader for IsoMp4Reader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &ISOMP4_FORMAT_INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        // Get the index of the track with the next-nearest (minimum) timestamp.
        let next_sample_info = loop {
            // Using the current set of segments, try to get the next sample info.
            if let Some(info) = self.next_sample_info()? {
                break info;
            }
            else {
                // No more segments. If the stream is unseekable, it may be the case that there are
                // more segments coming. If the stream is seekable it might be fragmented and no
                // segments are found in the moov atom. Iterate atoms until a new segment is found
                // or the end-of-stream is reached
                if !self.try_read_more_segments()? {
                    return Ok(None);
                }
            }
        };

        let track_num = next_sample_info.track_num;
        let sample_num = self.track_states[track_num].next_sample;

        let shortfall = self.fixed_block_shortfall(
            track_num,
            sample_num,
            u64::try_from(next_sample_info.ts.get()).unwrap_or(0),
            u32::try_from(next_sample_info.dur.get()).unwrap_or(u32::MAX),
        );

        // Get the position and length information of the next sample.
        let sample_info = match self.consume_next_sample(&next_sample_info)? {
            Some(s) => s,
            None => return decode_error("isomp4: failed to get next sample data"),
        };

        let data =
            self.iter.read_raw_boxed_slice_exact(sample_info.pos, sample_info.len as usize)?;

        let trim = self.track_states[track_num].trim;
        let has_shortfall = shortfall > Duration::ZERO;

        if trim.is_some() || has_shortfall {
            let delay = trim.map_or(Duration::ZERO, |trim| trim.delay);
            let pts = next_sample_info.ts.saturating_sub(delay);
            let block_dur = next_sample_info.dur.saturating_add(shortfall);

            let mut end = trim.and_then(|trim| trim.duration);

            if has_shortfall && end.is_none() {
                // The end of the media, counted from the start of the kept sound like `pts`.
                end = self.track_states[track_num]
                    .media_total
                    .map(|total| Duration::new(total.saturating_sub(delay.get())));
            }

            let end_pts = end.and_then(|duration| {
                let end = i64::try_from(duration.get()).ok()?;
                let end = Timestamp::new(end);

                // If the whole packet lies past the end, pass its own timestamp as the end so that
                // the whole block is trimmed.
                Some(if pts >= end { pts } else { end })
            });

            let packet = PacketBuilder::new()
                .track_id(next_sample_info.track_id)
                .pts(pts)
                .trimmed_dur(block_dur, end_pts)
                .data(data)
                .build();

            Ok(Some(packet))
        }
        else {
            Ok(Some(Packet::new(
                next_sample_info.track_id,
                next_sample_info.ts,
                next_sample_info.dur,
                data,
            )))
        }
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        if self.tracks.is_empty() {
            return seek_error(SeekErrorKind::Unseekable);
        }

        match to {
            SeekTo::Timestamp { ts, track_id } => {
                // The seek timestamp is in timebase units specific to the selected track. Get the
                // selected track and use the timebase to convert the timestamp into time units so
                // that the other tracks can be seeked.
                if let Some((track_num, track)) =
                    self.tracks.iter().enumerate().find(|(_, track)| track.id == track_id)
                {
                    // Convert to time units.
                    let tb = match track.time_base {
                        Some(tb) => tb,
                        None => return seek_error(SeekErrorKind::Unseekable),
                    };
                    let time =
                        tb.calc_time(ts).ok_or(Error::SeekError(SeekErrorKind::Unseekable))?;

                    // Seek all tracks excluding the primary track to the desired time.
                    for t in 0..self.track_states.len() {
                        if t != track_num {
                            self.seek_track_by_time(t, time)?;
                        }
                    }

                    // Seek the primary track and return the result.
                    self.seek_track_by_ts(track_num, ts)
                }
                else {
                    seek_error(SeekErrorKind::InvalidTrack)
                }
            }
            SeekTo::Time { time, track_id } => {
                // If provided, find the track number of the track with the desired track_id, or
                // default to the first track.
                let track_num = match track_id {
                    Some(id) => self
                        .tracks
                        .iter()
                        .position(|track| track.id == id)
                        .ok_or(Error::SeekError(SeekErrorKind::InvalidTrack))?,
                    None => 0,
                };

                // Seek all tracks excluding the selected track and discard the result.
                for t in 0..self.track_states.len() {
                    if t != track_num {
                        self.seek_track_by_time(t, time)?;
                    }
                }

                // Seek the primary track and return the result.
                self.seek_track_by_time(track_num, time)
            }
        }
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.iter.into_inner()
    }
}

impl ReadAtom for MediaSourceStream<'_> {}

impl From<AtomError> for Error {
    fn from(value: AtomError) -> Self {
        // Map all atom iteration errors to decode errors.
        let msg = match value {
            AtomError::InvalidAtomSize => "isomp4: invalid atom size",
            AtomError::InvalidUtf8 => "isomp4: invalid utf-8 string",
            AtomError::MaximumDepthReached => "isomp4: maximum recursion depth reached",
            AtomError::NoParentAtom => "isomp4: no parent atom",
            AtomError::NoPendingAtom => "isomp4: no atom pending read",
            AtomError::Overrun => "isomp4: overrun while reading atom",
            AtomError::SeekOutOfRange => "isomp4: out-of-bounds seek for a non-seekable stream",
            AtomError::UnexpectedEndOfAtom => "isomp4: unexpected end of atom",
            AtomError::UnexpectedPosition => "isomp4: unexpected position",
            AtomError::UnexpectedUnknownSizeAtom => "isomp4: unknown size atom has sized parent",
            AtomError::UnexpectedReadOperation => "isomp4: unexpected read operation",
            AtomError::UnknownAtomSize => "isomp4: unknown atom size",
            AtomError::Other(err) => return err,
        };
        Error::DecodeError(msg)
    }
}

// fn convert_timescale(
//     duration: u64,
//     src_timescale: NonZero<u32>,
//     dst_timescale: NonZero<u32>,
// ) -> Duration {
//     if src_timescale == dst_timescale {
//         return Duration::from(duration);
//     }
//     Duration::from(
//         ((duration as u128 * dst_timescale.get() as u128) / src_timescale.get() as u128) as u64,
//     )
// }

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use symphonia_core::formats::prelude::*;
    use symphonia_core::io::MediaSourceStream;

    use super::IsoMp4Reader;

    fn atom(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    fn full_atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        full_atom_flags(tag, 0, body)
    }

    fn full_atom_flags(tag: &[u8; 4], flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = flags.to_be_bytes().to_vec();
        payload.extend_from_slice(body);
        atom(tag, &payload)
    }

    fn push_u16(v: &mut Vec<u8>, x: u16) {
        v.extend_from_slice(&x.to_be_bytes());
    }

    fn push_u32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_be_bytes());
    }

    fn elst_atom(entries: &[(u64, i64)]) -> Vec<u8> {
        let mut body = Vec::new();
        push_u32(&mut body, entries.len() as u32);

        for &(segment_duration, media_time) in entries {
            push_u32(&mut body, segment_duration as u32);
            push_u32(&mut body, media_time as i32 as u32);
            push_u16(&mut body, 1);
            push_u16(&mut body, 0);
        }

        full_atom(b"elst", &body)
    }

    fn itunsmpb_udta(value: &str) -> Vec<u8> {
        let mean = full_atom(b"mean", b"com.apple.iTunes");
        let name = full_atom(b"name", b"iTunSMPB");

        let mut data_body = vec![0; 4];
        data_body.extend_from_slice(value.as_bytes());
        let data = full_atom_flags(b"data", 1, &data_body);

        let freeform = atom(b"----", &[mean, name, data].concat());
        let ilst = atom(b"ilst", &freeform);
        let meta = full_atom(b"meta", &ilst);

        atom(b"udta", &meta)
    }

    fn test_m4a(chunk_offset: u32) -> Vec<u8> {
        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(b"M4A ");
        ftyp.extend_from_slice(&[0; 4]);
        ftyp.extend_from_slice(b"M4A isom");

        let mut mvhd = Vec::new();
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 1000);
        push_u32(&mut mvhd, 2000);
        push_u32(&mut mvhd, 0x0001_0000);
        push_u16(&mut mvhd, 0x0100);
        mvhd.extend_from_slice(&[0; 10]);

        let mut tkhd = Vec::new();
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 1);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 2000);
        tkhd.extend_from_slice(&[0; 8]);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0x0100);
        tkhd.extend_from_slice(&[0; 4]);

        let mut mdhd = Vec::new();
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 1000);
        push_u32(&mut mdhd, 2000);
        push_u16(&mut mdhd, 0x55c4);
        push_u16(&mut mdhd, 0);

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&[0; 4]);
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.push(0);

        let mut entry = Vec::new();
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 1);
        push_u16(&mut entry, 0);
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 2);
        push_u16(&mut entry, 16);
        push_u16(&mut entry, 0);
        push_u16(&mut entry, 0);
        push_u32(&mut entry, 44100 << 16);

        let mut stsd = Vec::new();
        push_u32(&mut stsd, 0);
        push_u32(&mut stsd, 1);
        stsd.extend_from_slice(&atom(b".mp3", &entry));

        let mut stts = Vec::new();
        push_u32(&mut stts, 0);
        push_u32(&mut stts, 1);
        push_u32(&mut stts, 4);
        push_u32(&mut stts, 500);

        let mut stsc = Vec::new();
        push_u32(&mut stsc, 0);
        push_u32(&mut stsc, 1);
        push_u32(&mut stsc, 1);
        push_u32(&mut stsc, 4);
        push_u32(&mut stsc, 1);

        let mut stsz = Vec::new();
        push_u32(&mut stsz, 0);
        push_u32(&mut stsz, 4);
        push_u32(&mut stsz, 4);

        let mut stco = Vec::new();
        push_u32(&mut stco, 0);
        push_u32(&mut stco, 1);
        push_u32(&mut stco, chunk_offset);

        let stbl = atom(
            b"stbl",
            &[
                atom(b"stsd", &stsd),
                atom(b"stts", &stts),
                atom(b"stsc", &stsc),
                atom(b"stsz", &stsz),
                atom(b"stco", &stco),
            ]
            .concat(),
        );

        let minf = atom(b"minf", &[full_atom(b"smhd", &[0; 4]), stbl].concat());
        let mdia =
            atom(b"mdia", &[full_atom(b"mdhd", &mdhd), full_atom(b"hdlr", &hdlr), minf].concat());
        let trak = atom(b"trak", &[full_atom(b"tkhd", &tkhd), mdia].concat());
        let moov = atom(b"moov", &[full_atom(b"mvhd", &mvhd), trak].concat());

        let mut file = atom(b"ftyp", &ftyp);
        file.extend_from_slice(&moov);
        file.extend_from_slice(&atom(b"mdat", b"abcdefghijklmnop"));
        file
    }

    fn fragmented_moof_durations(seq: u32, data_offset: u32, durations: Option<&[u32]>) -> Vec<u8> {
        let mut mfhd = Vec::new();
        push_u32(&mut mfhd, seq);
        let mfhd = full_atom(b"mfhd", &mfhd);

        let mut tfhd = Vec::new();
        push_u32(&mut tfhd, 1);
        let tfhd = full_atom(b"tfhd", &tfhd);

        let mut trun = Vec::new();
        push_u32(&mut trun, 2);
        push_u32(&mut trun, data_offset);

        let flags = if durations.is_some() { 0x101 } else { 0x1 };
        if let Some(durations) = durations {
            for &duration in durations {
                push_u32(&mut trun, duration);
            }
        }

        let trun = full_atom_flags(b"trun", flags, &trun);

        let traf = atom(b"traf", &[tfhd, trun].concat());
        atom(b"moof", &[mfhd, traf].concat())
    }

    fn fragmented_fragment_durations(seq: u32, data: &[u8], durations: Option<&[u32]>) -> Vec<u8> {
        let moof_len = fragmented_moof_durations(seq, 0, durations).len();
        let mut out = fragmented_moof_durations(seq, (moof_len + 8) as u32, durations);
        out.extend_from_slice(&atom(b"mdat", data));
        out
    }

    fn test_fragmented_m4a() -> Vec<u8> {
        fragmented_audio_m4a(None)
    }

    fn fragmented_audio_m4a(edit: Option<&[(u64, i64)]>) -> Vec<u8> {
        fragmented_audio_m4a_custom(edit, 2000, None)
    }

    fn fragmented_audio_m4a_custom(
        edit: Option<&[(u64, i64)]>,
        duration: u32,
        durations: Option<(&[u32], &[u32])>,
    ) -> Vec<u8> {
        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(b"M4A ");
        ftyp.extend_from_slice(&[0; 4]);
        ftyp.extend_from_slice(b"M4A isom");

        let mut mvhd = Vec::new();
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 1000);
        push_u32(&mut mvhd, duration);
        push_u32(&mut mvhd, 0x0001_0000);
        push_u16(&mut mvhd, 0x0100);
        mvhd.extend_from_slice(&[0; 10]);

        let mut tkhd = Vec::new();
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 1);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, duration);
        tkhd.extend_from_slice(&[0; 8]);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0x100);
        tkhd.extend_from_slice(&[0; 4]);

        let mut mdhd = Vec::new();
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 44100);
        push_u32(&mut mdhd, duration);
        push_u16(&mut mdhd, 0x55c4);
        push_u16(&mut mdhd, 0);

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&[0; 4]);
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.push(0);

        let mut entry = Vec::new();
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 1);
        push_u16(&mut entry, 0);
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 2);
        push_u16(&mut entry, 16);
        push_u16(&mut entry, 0);
        push_u16(&mut entry, 0);
        push_u32(&mut entry, 44100 << 16);

        let mut stsd = Vec::new();
        push_u32(&mut stsd, 0);
        push_u32(&mut stsd, 1);
        stsd.extend_from_slice(&atom(b".mp3", &entry));

        let stts = vec![0, 0, 0, 0, 0, 0, 0, 0];

        let mut stsc = Vec::new();
        push_u32(&mut stsc, 0);
        push_u32(&mut stsc, 1);
        push_u32(&mut stsc, 1);
        push_u32(&mut stsc, 4);
        push_u32(&mut stsc, 1);

        let mut stsz = Vec::new();
        push_u32(&mut stsz, 0);
        push_u32(&mut stsz, 4);
        push_u32(&mut stsz, 0);

        let stbl = atom(
            b"stbl",
            &[
                atom(b"stsd", &stsd),
                atom(b"stts", &stts),
                atom(b"stsc", &stsc),
                atom(b"stsz", &stsz),
            ]
            .concat(),
        );

        let minf = atom(b"minf", &[full_atom(b"smhd", &[0; 4]), stbl].concat());
        let mdia =
            atom(b"mdia", &[full_atom(b"mdhd", &mdhd), full_atom(b"hdlr", &hdlr), minf].concat());

        let mut trak_parts = vec![full_atom(b"tkhd", &tkhd)];
        if let Some(edit) = edit {
            trak_parts.push(atom(b"edts", &elst_atom(edit)));
        }
        trak_parts.push(mdia);
        let trak = atom(b"trak", &trak_parts.concat());

        let mut trex = Vec::new();
        push_u32(&mut trex, 1);
        push_u32(&mut trex, 1);
        push_u32(&mut trex, 500);
        push_u32(&mut trex, 4);
        push_u32(&mut trex, 0);
        let mvex = atom(b"mvex", &full_atom(b"trex", &trex));

        let moov = atom(b"moov", &[full_atom(b"mvhd", &mvhd), trak, mvex].concat());

        let first_durations = durations.map(|d| d.0);
        let second_durations = durations.map(|d| d.1);

        let mut file = atom(b"ftyp", &ftyp);
        file.extend_from_slice(&moov);
        file.extend_from_slice(&fragmented_fragment_durations(1, b"abcdefgh", first_durations));
        file.extend_from_slice(&fragmented_fragment_durations(2, b"ijklmnop", second_durations));
        file
    }

    fn alac_magic_cookie(sample_rate: u32) -> Vec<u8> {
        let mut cookie = Vec::new();
        push_u32(&mut cookie, 4096);
        cookie.extend_from_slice(&[0, 16, 40, 10, 14, 2]);
        push_u16(&mut cookie, 255);
        push_u32(&mut cookie, 0);
        push_u32(&mut cookie, 0);
        push_u32(&mut cookie, sample_rate);
        assert_eq!(cookie.len(), 24);
        cookie
    }

    fn build_audio_m4a(
        chunk_offset: u32,
        entries: &[(u32, u32)],
        movie_timescale: u32,
        media_timescale: u32,
        sample_rate: u32,
        edit: Option<&[(u64, i64)]>,
        itunsmpb: Option<&str>,
        alac: bool,
    ) -> Vec<u8> {
        let total_samples: u32 = entries.iter().map(|&(count, _)| count).sum();
        let total_duration: u64 =
            entries.iter().map(|&(count, delta)| u64::from(count) * u64::from(delta)).sum();

        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(b"M4A ");
        ftyp.extend_from_slice(&[0; 4]);
        ftyp.extend_from_slice(b"M4A isom");

        let mut mvhd = Vec::new();
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, 0);
        push_u32(&mut mvhd, movie_timescale);
        push_u32(&mut mvhd, total_duration as u32);
        push_u32(&mut mvhd, 0x0001_0000);
        push_u16(&mut mvhd, 0x0100);
        mvhd.extend_from_slice(&[0; 10]);

        let mut tkhd = Vec::new();
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, 1);
        push_u32(&mut tkhd, 0);
        push_u32(&mut tkhd, total_duration as u32);
        tkhd.extend_from_slice(&[0; 8]);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0);
        push_u16(&mut tkhd, 0x0100);
        tkhd.extend_from_slice(&[0; 4]);

        let mut mdhd = Vec::new();
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, media_timescale);
        push_u32(&mut mdhd, total_duration as u32);
        push_u16(&mut mdhd, 0x55c4);
        push_u16(&mut mdhd, 0);

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&[0; 4]);
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.push(0);

        let mut entry = Vec::new();
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 1);
        push_u16(&mut entry, 0);
        entry.extend_from_slice(&[0; 6]);
        push_u16(&mut entry, 2);
        push_u16(&mut entry, 16);
        push_u16(&mut entry, 0);
        push_u16(&mut entry, 0);
        push_u32(&mut entry, sample_rate << 16);

        let sample_entry = if alac {
            let cookie = alac_magic_cookie(sample_rate);
            entry.extend_from_slice(&full_atom_flags(b"alac", 0, &cookie));
            atom(b"alac", &entry)
        }
        else {
            atom(b".mp3", &entry)
        };

        let mut stsd = Vec::new();
        push_u32(&mut stsd, 0);
        push_u32(&mut stsd, 1);
        stsd.extend_from_slice(&sample_entry);

        let mut stts_body = Vec::new();
        push_u32(&mut stts_body, entries.len() as u32);
        for &(count, delta) in entries {
            push_u32(&mut stts_body, count);
            push_u32(&mut stts_body, delta);
        }
        let stts = full_atom(b"stts", &stts_body);

        let mut stsc_body = Vec::new();
        push_u32(&mut stsc_body, 1);
        push_u32(&mut stsc_body, 1);
        push_u32(&mut stsc_body, total_samples);
        push_u32(&mut stsc_body, 1);
        let stsc = full_atom(b"stsc", &stsc_body);

        let mut stsz_body = Vec::new();
        push_u32(&mut stsz_body, 4);
        push_u32(&mut stsz_body, total_samples);
        let stsz = full_atom(b"stsz", &stsz_body);

        let mut stco_body = Vec::new();
        push_u32(&mut stco_body, 1);
        push_u32(&mut stco_body, chunk_offset);
        let stco = full_atom(b"stco", &stco_body);

        let stbl = atom(b"stbl", &[atom(b"stsd", &stsd), stts, stsc, stsz, stco].concat());

        let minf = atom(b"minf", &[full_atom(b"smhd", &[0; 4]), stbl].concat());
        let mdia =
            atom(b"mdia", &[full_atom(b"mdhd", &mdhd), full_atom(b"hdlr", &hdlr), minf].concat());

        let mut trak_parts = vec![full_atom(b"tkhd", &tkhd)];
        if let Some(edit) = edit {
            trak_parts.push(atom(b"edts", &elst_atom(edit)));
        }
        trak_parts.push(mdia);
        let trak = atom(b"trak", &trak_parts.concat());

        let mut moov_parts = vec![full_atom(b"mvhd", &mvhd), trak];
        if let Some(value) = itunsmpb {
            moov_parts.push(itunsmpb_udta(value));
        }
        let moov = atom(b"moov", &moov_parts.concat());

        let mut data = Vec::with_capacity(total_samples as usize * 4);
        for i in 0..total_samples {
            data.extend_from_slice(&[i as u8, 0, 0, 0]);
        }

        let mut file = atom(b"ftyp", &ftyp);
        file.extend_from_slice(&moov);
        file.extend_from_slice(&atom(b"mdat", &data));
        file
    }

    fn audio_m4a_file_scaled(
        entries: &[(u32, u32)],
        movie_timescale: u32,
        media_timescale: u32,
        sample_rate: u32,
        edit: Option<&[(u64, i64)]>,
        itunsmpb: Option<&str>,
        alac: bool,
    ) -> Vec<u8> {
        let total_samples: u32 = entries.iter().map(|&(count, _)| count).sum();
        let data_len = total_samples as usize * 4;

        let file = build_audio_m4a(
            0,
            entries,
            movie_timescale,
            media_timescale,
            sample_rate,
            edit,
            itunsmpb,
            alac,
        );
        let chunk_offset = (file.len() - data_len) as u32;

        build_audio_m4a(
            chunk_offset,
            entries,
            movie_timescale,
            media_timescale,
            sample_rate,
            edit,
            itunsmpb,
            alac,
        )
    }

    fn audio_m4a_file(
        entries: &[(u32, u32)],
        edit: Option<&[(u64, i64)]>,
        itunsmpb: Option<&str>,
        alac: bool,
    ) -> Vec<u8> {
        audio_m4a_file_scaled(entries, 1000, 1000, 1000, edit, itunsmpb, alac)
    }

    fn open_audio(data: Vec<u8>) -> IsoMp4Reader<'static> {
        let mss = MediaSourceStream::new(Box::new(Cursor::new(data)), Default::default());
        IsoMp4Reader::try_new(mss, FormatOptions::default()).unwrap()
    }

    fn read_packets(reader: &mut IsoMp4Reader<'_>) -> Vec<Packet> {
        let mut packets = Vec::new();
        while let Some(packet) = reader.next_packet().unwrap() {
            packets.push(packet);
        }
        packets
    }

    #[test]
    fn mp4_edit_list_cuts_start() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(6000, 2000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(2000));
        assert_eq!(reader.tracks()[0].padding, None);
        assert_eq!(reader.tracks()[0].num_frames, Some(6000));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(6000)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-2000));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 8);
        assert_eq!(packets[0].pts, Timestamp::new(-2000));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[0].dur, Duration::ZERO);
        assert_eq!(packets[1].pts, Timestamp::new(-1000));
        assert_eq!(packets[1].trim_start, Duration::new(1000));
        assert_eq!(packets[1].dur, Duration::ZERO);
        assert_eq!(packets[2].pts, Timestamp::new(0));
        assert_eq!(packets[2].trim_start, Duration::ZERO);
        assert_eq!(packets[2].dur, Duration::new(1000));
        assert_eq!(packets[7].pts, Timestamp::new(5000));
        assert_eq!(packets[7].trim_end, Duration::ZERO);
        assert_eq!(packets[7].dur, Duration::new(1000));
    }

    #[test]
    fn mp4_edit_list_cuts_tail() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(5500, 0)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, None);
        assert_eq!(reader.tracks()[0].padding, Some(2500));
        assert_eq!(reader.tracks()[0].num_frames, Some(5500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(5500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(0));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 8);
        assert_eq!(packets[5].pts, Timestamp::new(5000));
        assert_eq!(packets[5].trim_start, Duration::ZERO);
        assert_eq!(packets[5].trim_end, Duration::new(500));
        assert_eq!(packets[5].dur, Duration::new(500));
        assert_eq!(packets[6].pts, Timestamp::new(6000));
        assert_eq!(packets[6].trim_end, Duration::new(1000));
        assert_eq!(packets[6].dur, Duration::ZERO);
        assert_eq!(packets[6].block_dur(), Duration::new(1000));
    }

    #[test]
    fn mp4_edit_list_cuts_start_and_tail() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(3500, 2000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(2000));
        assert_eq!(reader.tracks()[0].padding, Some(2500));
        assert_eq!(reader.tracks()[0].num_frames, Some(3500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-2000));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[0].pts, Timestamp::new(-2000));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[1].pts, Timestamp::new(-1000));
        assert_eq!(packets[1].trim_start, Duration::new(1000));
        assert_eq!(packets[2].pts, Timestamp::new(0));
        assert_eq!(packets[2].dur, Duration::new(1000));
        assert_eq!(packets[5].pts, Timestamp::new(3000));
        assert_eq!(packets[5].trim_end, Duration::new(500));
        assert_eq!(packets[5].dur, Duration::new(500));
        assert_eq!(packets[6].pts, Timestamp::new(4000));
        assert_eq!(packets[6].trim_end, Duration::new(1000));
        assert_eq!(packets[6].dur, Duration::ZERO);
    }

    #[test]
    fn mp4_itunsmpb_cuts_without_edit_list() {
        let comment = format!(" 00000000 {:08X} {:08X} {:016X} 00000000", 2000, 2500, 3500);
        let file = audio_m4a_file(&[(8, 1000)], None, Some(&comment), false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(2000));
        assert_eq!(reader.tracks()[0].padding, Some(2500));
        assert_eq!(reader.tracks()[0].num_frames, Some(3500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-2000));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[0].pts, Timestamp::new(-2000));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[2].pts, Timestamp::new(0));
        assert_eq!(packets[2].trim_start, Duration::ZERO);
        assert_eq!(packets[5].trim_end, Duration::new(500));
        assert_eq!(packets[5].dur, Duration::new(500));
    }

    #[test]
    fn mp4_edit_list_ignores_leading_empty_edit() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(500, -1), (3500, 2000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(2000));
        assert_eq!(reader.tracks()[0].padding, Some(2500));
        assert_eq!(reader.tracks()[0].num_frames, Some(3500));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-2000));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[0].pts, Timestamp::new(-2000));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[2].pts, Timestamp::new(0));
        assert_eq!(packets[5].trim_end, Duration::new(500));
    }

    #[test]
    fn mp4_edit_list_takes_precedence_over_itunsmpb() {
        let comment = format!(" 00000000 {:08X} {:08X} {:016X} 00000000", 1000, 2000, 5000);
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(3500, 2000)]), Some(&comment), false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(2000));
        assert_eq!(reader.tracks()[0].padding, Some(2500));
        assert_eq!(reader.tracks()[0].num_frames, Some(3500));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[0].pts, Timestamp::new(-2000));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[5].trim_end, Duration::new(500));
    }

    #[test]
    fn mp4_edit_list_with_two_real_edits_is_ignored() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(3000, 1000), (3000, 2000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, None);
        assert_eq!(reader.tracks()[0].padding, None);
        assert_eq!(reader.tracks()[0].num_frames, Some(8000));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(8000)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(0));

        let packets = read_packets(&mut reader);
        for (i, packet) in packets.iter().enumerate() {
            assert_eq!(packet.pts, Timestamp::new(i as i64 * 1000));
            assert_eq!(packet.trim_start, Duration::ZERO);
            assert_eq!(packet.trim_end, Duration::ZERO);
            assert_eq!(packet.dur, Duration::new(1000));
        }
    }

    #[test]
    fn mp4_nonsense_edit_list_is_ignored() {
        let cases: [&[(u64, i64)]; 2] = [&[(1000, 8000)], &[(7000, 2000)]];

        for edit in cases {
            let file = audio_m4a_file(&[(8, 1000)], Some(edit), None, false);
            let mut reader = open_audio(file);

            assert_eq!(reader.tracks()[0].delay, None);
            assert_eq!(reader.tracks()[0].padding, None);
            assert_eq!(reader.tracks()[0].num_frames, Some(8000));
            assert_eq!(reader.tracks()[0].duration, Some(Duration::new(8000)));
            assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(0));

            let packets = read_packets(&mut reader);
            for (i, packet) in packets.iter().enumerate() {
                assert_eq!(packet.pts, Timestamp::new(i as i64 * 1000));
                assert_eq!(packet.trim_start, Duration::ZERO);
                assert_eq!(packet.trim_end, Duration::ZERO);
                assert_eq!(packet.dur, Duration::new(1000));
            }
        }
    }

    #[test]
    fn fragmented_mp4_edit_list_cuts_start_only() {
        let file = fragmented_audio_m4a(Some(&[(0, 500)]));
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(500));
        assert_eq!(reader.tracks()[0].padding, None);
        assert_eq!(reader.tracks()[0].num_frames, Some(1500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(1500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-500));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0].pts, Timestamp::new(-500));
        assert_eq!(packets[0].trim_start, Duration::new(500));
        assert_eq!(packets[0].dur, Duration::ZERO);
        assert_eq!(packets[1].pts, Timestamp::new(0));
        assert_eq!(packets[1].trim_start, Duration::ZERO);
        assert_eq!(packets[1].trim_end, Duration::ZERO);
        assert_eq!(packets[1].dur, Duration::new(500));
        assert_eq!(packets[3].pts, Timestamp::new(1000));
        assert_eq!(packets[3].trim_end, Duration::ZERO);
        assert_eq!(packets[3].dur, Duration::new(500));
    }

    #[test]
    fn fragmented_mp4_short_last_sample_trims_to_known_end() {
        let file = fragmented_audio_m4a_custom(None, 1550, Some((&[500, 500], &[500, 50])));
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(1550)));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[2].dur, Duration::new(500));
        assert_eq!(packets[3].pts, Timestamp::new(1500));
        assert_eq!(packets[3].block_dur(), Duration::new(500));
        assert_eq!(packets[3].trim_end, Duration::new(450));
        assert_eq!(packets[3].dur, Duration::new(50));
    }

    #[test]
    fn mp4_seek_to_zero_lands_before_first_kept_sample() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(4000, 1500)]), None, false);
        let mut reader = open_audio(file);

        let seeked = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(0), track_id: 1 })
            .unwrap();
        assert_eq!(seeked.actual_ts, Timestamp::new(-500));
        assert!(seeked.actual_ts <= Timestamp::new(0));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(-500));
        assert_eq!(packet.trim_start, Duration::new(500));
        assert_eq!(packet.trim_end, Duration::ZERO);
        assert_eq!(packet.dur, Duration::new(500));
    }

    #[test]
    fn mp4_seek_to_middle_and_near_end_keeps_trims() {
        let file = audio_m4a_file(&[(8, 1000)], Some(&[(4000, 1500)]), None, false);
        let mut reader = open_audio(file);

        let seeked = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(2500), track_id: 1 })
            .unwrap();
        assert_eq!(seeked.actual_ts, Timestamp::new(2500));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(2500));
        assert_eq!(packet.trim_start, Duration::ZERO);
        assert_eq!(packet.trim_end, Duration::ZERO);
        assert_eq!(packet.dur, Duration::new(1000));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(3500));
        assert_eq!(packet.trim_end, Duration::new(500));
        assert_eq!(packet.dur, Duration::new(500));

        let seeked = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(3800), track_id: 1 })
            .unwrap();
        assert_eq!(seeked.actual_ts, Timestamp::new(3500));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(3500));
        assert_eq!(packet.trim_start, Duration::ZERO);
        assert_eq!(packet.trim_end, Duration::new(500));
        assert_eq!(packet.dur, Duration::new(500));
    }

    #[test]
    fn mp4_edit_list_without_cuts_leaves_alac_track_unchanged() {
        let file =
            audio_m4a_file_scaled(&[(1, 1024)], 1000, 44100, 44100, Some(&[(23, 0)]), None, true);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, None);
        assert_eq!(reader.tracks()[0].padding, None);
        assert_eq!(reader.tracks()[0].num_frames, Some(1024));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(1024)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(0));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].pts, Timestamp::new(0));
        assert_eq!(packets[0].trim_start, Duration::ZERO);
        assert_eq!(packets[0].trim_end, Duration::ZERO);
        assert_eq!(packets[0].dur, Duration::new(1024));
    }

    #[test]
    fn mp4_itunsmpb_exact_wins_within_movie_tick() {
        let comment = format!(" 00000000 {:08X} {:08X} {:016X} 00000000", 1500, 3000, 3500);
        let file = audio_m4a_file_scaled(
            &[(8, 1000)],
            1000,
            44100,
            44100,
            Some(&[(79, 1510)]),
            Some(&comment),
            false,
        );
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(1500));
        assert_eq!(reader.tracks()[0].padding, Some(3000));
        assert_eq!(reader.tracks()[0].num_frames, Some(3500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-1500));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[0].pts, Timestamp::new(-1500));
        assert_eq!(packets[0].trim_start, Duration::new(1000));
        assert_eq!(packets[1].pts, Timestamp::new(-500));
        assert_eq!(packets[1].trim_start, Duration::new(500));
        assert_eq!(packets[1].dur, Duration::new(500));
    }

    #[test]
    fn mp4_edit_list_wins_when_itunsmpb_disagrees_beyond_tick() {
        let comment = format!(" 00000000 {:08X} {:08X} {:016X} 00000000", 1500, 3100, 3400);
        let file = audio_m4a_file_scaled(
            &[(8, 1000)],
            1000,
            44100,
            44100,
            Some(&[(80, 1500)]),
            Some(&comment),
            false,
        );
        let reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(1500));
        assert_eq!(reader.tracks()[0].padding, Some(2972));
        assert_eq!(reader.tracks()[0].num_frames, Some(3528));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3528)));
    }

    #[test]
    fn mp4_coarse_edit_list_rounds_down_to_end_with_delay() {
        let file = audio_m4a_file_scaled(
            &[(8, 1000)],
            1000,
            44100,
            44100,
            Some(&[(147, 1500)]),
            None,
            false,
        );
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(1500));
        assert_eq!(reader.tracks()[0].padding, None);
        assert_eq!(reader.tracks()[0].num_frames, Some(6500));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(6500)));
        assert_eq!(reader.tracks()[0].start_ts, Timestamp::new(-1500));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[7].pts, Timestamp::new(5500));
        assert_eq!(packets[7].trim_end, Duration::ZERO);
        assert_eq!(packets[7].dur, Duration::new(1000));
    }

    #[test]
    fn mp4_short_last_stts_sample_without_edit_list() {
        let file = audio_m4a_file(&[(3, 1000), (1, 50)], None, None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].num_frames, Some(3050));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3050)));

        let packets = read_packets(&mut reader);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0].dur, Duration::new(1000));
        assert_eq!(packets[0].trim_end, Duration::ZERO);
        assert_eq!(packets[3].pts, Timestamp::new(3000));
        assert_eq!(packets[3].block_dur(), Duration::new(1000));
        assert_eq!(packets[3].trim_end, Duration::new(950));
        assert_eq!(packets[3].dur, Duration::new(50));
    }

    #[test]
    fn mp4_short_last_stts_sample_with_edit_list() {
        let file = audio_m4a_file(&[(3, 1000), (1, 50)], Some(&[(2025, 1000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(1000));
        assert_eq!(reader.tracks()[0].padding, Some(25));
        assert_eq!(reader.tracks()[0].num_frames, Some(2025));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(2025)));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[3].pts, Timestamp::new(2000));
        assert_eq!(packets[3].trim_start, Duration::ZERO);
        assert_eq!(packets[3].block_dur(), Duration::new(1000));
        assert_eq!(packets[3].trim_end, Duration::new(975));
        assert_eq!(packets[3].dur, Duration::new(25));
    }

    #[test]
    fn mp4_short_last_stts_sample_with_edit_list_of_open_end() {
        // A segment duration of 0 names no end, so the kept sound ends where the media ends.
        let file = audio_m4a_file(&[(3, 1000), (1, 50)], Some(&[(0, 1000)]), None, false);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].delay, Some(1000));
        assert_eq!(reader.tracks()[0].num_frames, Some(2050));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[3].pts, Timestamp::new(2000));
        assert_eq!(packets[3].block_dur(), Duration::new(1000));
        assert_eq!(packets[3].trim_end, Duration::new(950));
        assert_eq!(packets[3].dur, Duration::new(50));
    }

    #[test]
    fn mp4_short_last_sample_of_alac_is_not_expanded() {
        let file = audio_m4a_file(&[(3, 1000), (1, 50)], None, None, true);
        let mut reader = open_audio(file);

        assert_eq!(reader.tracks()[0].num_frames, Some(3050));
        assert_eq!(reader.tracks()[0].duration, Some(Duration::new(3050)));

        let packets = read_packets(&mut reader);
        assert_eq!(packets[3].pts, Timestamp::new(3000));
        assert_eq!(packets[3].block_dur(), Duration::new(50));
        assert_eq!(packets[3].trim_end, Duration::ZERO);
        assert_eq!(packets[3].dur, Duration::new(50));
    }

    #[test]
    fn mp4_seek_to_short_last_sample_keeps_trim() {
        let file = audio_m4a_file(&[(3, 1000), (1, 50)], None, None, false);
        let mut reader = open_audio(file);

        let seeked = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(3000), track_id: 1 })
            .unwrap();
        assert_eq!(seeked.actual_ts, Timestamp::new(3000));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(3000));
        assert_eq!(packet.block_dur(), Duration::new(1000));
        assert_eq!(packet.trim_end, Duration::new(950));
        assert_eq!(packet.dur, Duration::new(50));

        let file = audio_m4a_file(&[(3, 1000), (1, 50)], Some(&[(2025, 1000)]), None, false);
        let mut reader = open_audio(file);

        let seeked = reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(2000), track_id: 1 })
            .unwrap();
        assert_eq!(seeked.actual_ts, Timestamp::new(2000));

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(packet.pts, Timestamp::new(2000));
        assert_eq!(packet.block_dur(), Duration::new(1000));
        assert_eq!(packet.trim_end, Duration::new(975));
        assert_eq!(packet.dur, Duration::new(25));
    }

    #[test]
    fn mp4_seeks_and_reads_after_end() {
        let file = test_m4a(0);
        let data_pos = (file.len() - 16) as u32;
        let file = test_m4a(data_pos);

        let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
        let mut reader = IsoMp4Reader::try_new(mss, FormatOptions::default()).unwrap();

        for expected in [&b"abcd"[..], b"efgh", b"ijkl", b"mnop"] {
            let packet = reader.next_packet().unwrap().unwrap();
            assert_eq!(&packet.data[..], expected);
        }
        assert!(reader.next_packet().unwrap().is_none());

        reader
            .seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(0), track_id: 1 })
            .unwrap();

        let packet = reader.next_packet().unwrap().unwrap();
        assert_eq!(&packet.data[..], b"abcd");
    }

    #[test]
    fn fragmented_mp4_seeks_and_reads_after_end() {
        let file = test_fragmented_m4a();
        let mss = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
        let mut reader = IsoMp4Reader::try_new(mss, FormatOptions::default()).unwrap();
        let expected: Vec<Vec<u8>> =
            [&b"abcd"[..], b"efgh", b"ijkl", b"mnop"].iter().map(|p| p.to_vec()).collect();

        for round in 0..3 {
            let mut got = Vec::new();
            while let Some(packet) = reader.next_packet().unwrap() {
                got.push(packet.data.to_vec());
            }
            assert_eq!(got, expected);

            if round < 2 {
                reader
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Timestamp { ts: Timestamp::new(0), track_id: 1 },
                    )
                    .unwrap();
            }
        }
    }
}
