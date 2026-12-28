// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::{HashMap, VecDeque};
use std::convert::TryFrom;
use std::num::NonZero;

use symphonia_core::errors::{Error, Result, SeekErrorKind, seek_error, unsupported_error};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia_core::formats::well_known::FORMAT_ID_MKV;
use symphonia_core::io::*;
use symphonia_core::meta::{Metadata, MetadataLog, MetadataRevision, RawValue, Tag};
use symphonia_core::support_format;
use symphonia_core::units::TimeBase;

use log::{info, warn};

use crate::codecs::make_track_codec_params;
use crate::ebml::{
    EbmlElementInfo, EbmlError, EbmlIterator, EbmlIteratorState, EbmlSchema, ReadEbml,
};
use crate::lacing::{Frame, extract_frames};
use crate::schema::{MkvElement, MkvSchema};
use crate::segment::{
    AttachmentsElement, BlockGroupElement, ChaptersElement, ContentEncodingElement, CuesElement,
    EbmlHeaderElement, InfoElement, MatroskaTicks, NonZeroMatroskaTicks, SeekHeadElement,
    SegmentTicks, SignedTrackTicks, TagsElement, TargetTagsMap, TracksElement,
    content_encoding_prefix,
};

const MKV_FORMAT_INFO: FormatInfo =
    FormatInfo { format: FORMAT_ID_MKV, short_name: "matroska", long_name: "Matroska / WebM" };

pub struct TrackState {
    /// The Matroska track number (Symphonia's track ID).
    track_num: u32,
    /// The default frame duration.
    pub(crate) default_frame_duration: Option<NonZeroMatroskaTicks>,
    /// The codec delay.
    pub(crate) codec_delay: MatroskaTicks,
    /// The track's timebase.
    pub(crate) track_time_base: TimeBase,
    /// The track's timestamp scale.
    pub(crate) track_timestamp_scale: f64,
    /// The bytes stripped from the start of every frame by header stripping.
    pub(crate) frame_prefix: Box<[u8]>,
    /// Whether the track's content encoding cannot be undone and its frames must be dropped.
    pub(crate) refused: bool,
    /// Whether the track is Opus, whose codec delay and discard padding are carried here.
    pub(crate) is_opus: bool,
}

fn content_encoding_unsupported(encodings: &[ContentEncodingElement]) -> Option<&'static str> {
    for encoding in encodings {
        if encoding.encoding_type != 0 {
            return Some("mkv: encrypted content encoding is not supported");
        }

        let Some(compression) = &encoding.compression
        else {
            return Some("mkv: content encoding without compression is not supported");
        };

        match compression.algo {
            0 => return Some("mkv: zlib content encoding is not supported"),
            1 => return Some("mkv: bzlib content encoding is not supported"),
            2 => return Some("mkv: lzo1x content encoding is not supported"),
            3 => {
                if encoding.scope & !0x3 != 0 {
                    return Some("mkv: content encoding scope is not supported");
                }
            }
            _ => return Some("mkv: unsupported content compression algorithm"),
        }
    }

    None
}

fn revision_has_title(revision: &MetadataRevision) -> bool {
    fn tags_have_title(tags: &[Tag]) -> bool {
        tags.iter().any(|tag| {
            let RawValue::String(value) = &tag.raw.value
            else {
                return false;
            };
            if value.is_empty() {
                return false;
            }
            let (target, name) = tag.raw.key.split_once('@').unwrap_or(("", tag.raw.key.as_str()));
            name == "TITLE" && target != "CHAPTER"
        })
    }

    tags_have_title(&revision.media.tags)
        || revision.per_track.iter().any(|track| tags_have_title(&track.metadata.tags))
}

/// Matroska (MKV) and WebM demultiplexer.
///
/// `MkvReader` implements a demuxer for the Matroska and WebM formats.
pub struct MkvReader<'s> {
    /// Iterator over EBML element headers
    iter: EbmlIterator<MediaSourceStream<'s>, MkvSchema>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    track_states: HashMap<u32, TrackState>,
    attachments: Vec<Attachment>,
    chapters: Option<ChapterGroup>,
    metadata: MetadataLog,
    cues: Option<CuesElement>,
    current_cluster: Option<ClusterState>,
    frames: VecDeque<Frame>,
    /// The start and end of the last frame seen for each track, by track number.
    last_frames: HashMap<u32, FrameSpan>,
    /// Iterator state and cluster state at the start of the first cluster.
    start_state: EbmlIteratorState<MkvSchema>,
    start_cluster: Option<ClusterState>,
    /// Whether the Segment element has an unknown size.
    unknown_size_segment: bool,
    #[cfg(test)]
    frames_held_peak: usize,
}

#[derive(Copy, Clone)]
struct FrameSpan {
    /// The frame's presentation timestamp.
    start: SignedTrackTicks,
    /// The frame's end timestamp, unless it overflows.
    end: Option<SignedTrackTicks>,
}

enum HeldFrame {
    /// A frame still in the old queue, at `index` in it.
    Old(usize, Timestamp),
    /// A frame taken from the new queue and held aside.
    New(Frame, Timestamp),
}

#[derive(Copy, Clone, Debug)]
struct ClusterState {
    /// The cluster timestamp in Segment ticks..
    timestamp: Option<SegmentTicks>,
    /// The start position in bytes of the cluster.
    start: u64,
}

impl<'s> MkvReader<'s> {
    pub fn try_new(mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        // Get the total length of the stream, if possible.
        let (is_seekable, total_len) = (mss.is_seekable(), mss.byte_len());

        match total_len {
            Some(len) if is_seekable => info!("stream is seekable with len={len} bytes."),
            _ => (),
        }

        let mut it = EbmlIterator::new(mss, MkvSchema, total_len);

        // Read the EBML header.
        let ebml = it.next_element::<EbmlHeaderElement>()?;

        if !matches!(ebml.doc_type.as_str(), "matroska" | "webm") {
            return unsupported_error("mkv: not a matroska / webm file");
        }

        // Read the root element, Segment.
        let (segment_pos, unknown_size_segment) = match it.next_header()? {
            Some(elem) if elem.element_type() == MkvElement::Segment => {
                (elem.data_pos(), elem.size().is_none())
            }
            _ => return unsupported_error("mkv: missing segment element"),
        };

        // Descend into the Segment element.
        it.push_element()?;

        let mut segment_tracks = None;
        let mut info = None;
        let mut cues = None;
        let mut current_cluster = None;
        let mut seek_positions = Vec::new();
        let mut tags = Vec::new();
        let mut attachments = None;
        let mut chapters = None;

        while let Ok(Some(header)) = it.next_header_resyncing() {
            match header.element_type() {
                MkvElement::SeekHead => {
                    let seek_head = it.read_master_element::<SeekHeadElement>()?;
                    for element in seek_head.seeks.into_vec() {
                        let (Some(id), Some(position)) = (element.id, element.position)
                        else {
                            continue;
                        };
                        let element_type = match it.schema().get_element_info(id as u32) {
                            Some(info) => info.element_type(),
                            None => continue,
                        };
                        seek_positions.push((element_type, position));
                    }
                }
                MkvElement::Tracks => {
                    segment_tracks = Some(it.read_master_element::<TracksElement>()?);
                }
                MkvElement::Info => {
                    info = Some(it.read_master_element::<InfoElement>()?);
                }
                MkvElement::Cues => {
                    cues = Some(it.read_master_element::<CuesElement>()?);
                }
                MkvElement::Tags => {
                    // Multiple tags element per segment allowed.
                    tags.push(it.read_master_element::<TagsElement>()?);
                }
                MkvElement::Cluster => {
                    // Set state for current cluster for the first call of `next_element`.
                    current_cluster =
                        Some(ClusterState { timestamp: None, start: header.pos() - segment_pos });

                    // Don't look forward into the stream since we can't be sure that we'll
                    // find anything useful.
                    break;
                }
                MkvElement::Attachments => {
                    // Only one attachments element per segment is expected.
                    if attachments.is_some() {
                        log::warn!("unexpected attachments element");
                    }
                    attachments = Some(it.read_master_element::<AttachmentsElement>()?);
                }
                MkvElement::Chapters => {
                    // Only one chapters element per segment is expected.
                    if chapters.is_some() {
                        log::warn!("unexpected chapters element");
                    }
                    chapters = Some(it.read_master_element::<ChaptersElement>()?);
                }
                other => {
                    log::debug!("top-level scan ignored element {other:?}");
                }
            }
        }

        if is_seekable {
            // All elements preceeding the element iterator's current position have already been
            // read and do not need to be revisited.
            seek_positions.retain(|sp| sp.1 >= it.pos());
            // Make sure we don't jump backwards unnecessarily.
            seek_positions.sort_by_key(|sp| sp.1);

            for (_, pos) in seek_positions {
                // Ascend back to the segment element.
                it.pop_elements_upto(MkvElement::Segment)?;

                // Seek the iterator to the child element.
                it.seek_to_child(pos)?;

                // Resume iteration.
                let element_type = match it.next_header()? {
                    Some(header) => header.element_type(),
                    _ => continue,
                };

                // Safety: The element type or position may be incorrect. The element iterator will
                // validate the type (as declared in the header) of the element at the seeked
                // position against the element type asked to be read.
                match element_type {
                    MkvElement::Tracks => {
                        segment_tracks = Some(it.read_master_element::<TracksElement>()?);
                    }
                    MkvElement::Info => {
                        info = Some(it.read_master_element::<InfoElement>()?);
                    }
                    MkvElement::Tags => {
                        // Multiple tags element per segment allowed.
                        tags.push(it.read_master_element::<TagsElement>()?);
                    }
                    MkvElement::Cues => {
                        cues = Some(it.read_master_element::<CuesElement>()?);
                    }
                    MkvElement::Attachments => {
                        // Only one attachments element per segment is expected.
                        if attachments.is_some() {
                            log::warn!("unexpected attachments element after meta seek");
                        }
                        attachments = Some(it.read_master_element::<AttachmentsElement>()?);
                    }
                    MkvElement::Chapters => {
                        // Only one chapters element per segment is expected.
                        if chapters.is_some() {
                            log::warn!("unexpected chapters element after meta seek");
                        }
                        chapters = Some(it.read_master_element::<ChaptersElement>()?)
                    }
                    _ => (),
                }
            }
        }

        let segment_tracks =
            segment_tracks.ok_or(Error::DecodeError("mkv: missing Tracks element"))?;

        // If seekable, seek to the start of the first cluster, if known, or the start of the
        // segment. If unseekable, the element iterator is already positioned at the start of the
        // first cluster.
        if is_seekable {
            let cluster_pos = current_cluster.as_ref().map(|cluster| cluster.start).unwrap_or(0);
            it.seek_to_child(cluster_pos)?;
            let _ = it.next_header()?;
        }

        // Descend into the cluster.
        it.push_element()?;

        // Remember where the first cluster starts so a seek can return here after the end.
        let start_state = it.save_state();
        let start_cluster = current_cluster;

        let info = info.ok_or(Error::DecodeError("mkv: missing Info element"))?;

        // Create a hashmap of all per-target tags (edition, chapter, & attachment tags).
        let mut per_target_tags: TargetTagsMap = Default::default();

        segment_tracks.get_target_uids(&mut per_target_tags);

        if let Some(chapters) = &chapters {
            chapters.get_target_uids(&mut per_target_tags);
        }
        if let Some(attachments) = &attachments {
            attachments.get_target_uids(&mut per_target_tags);
        }

        // Begin with externally provided metadata and chapters.
        let mut metadata = opts.external_data.metadata.unwrap_or_default();

        // Post-process all tag elements into metadata revisions, while also collecting per-target
        // tags.
        let is_video = segment_tracks.tracks.as_ref().iter().any(|t| t.video.is_some());
        let mut tag_revisions = Vec::new();
        for tag in tags {
            tag_revisions.push(tag.into_metadata(&mut per_target_tags, is_video));
        }

        // A title in the Info element is handed on as a tag unless the Tags already name a title
        // of the whole file or of a track.
        if !tag_revisions.iter().any(revision_has_title) {
            if let Some(revision) = info.title_metadata() {
                metadata.push(revision);
            }
        }
        for revision in tag_revisions {
            metadata.push(revision);
        }

        // Post-process chapters element.
        let chapters = chapters
            .map(|chapters| chapters.into_chapter_group(&mut per_target_tags))
            .unwrap_or(opts.external_data.chapters);

        // Process attachments element.
        let attachments = attachments
            .map(|attachments| attachments.into_attachments(&mut per_target_tags))
            .unwrap_or_default();

        // Should TimeBase use a u64/u64 rational?
        // Reduce the timebase to reduce the chance of overflows later.
        let time_base = TimeBase::new(
            info.timestamp_scale
                .try_into()
                .map_err(|_| Error::Unsupported("mkv: timestamp scale too large (report this)"))?,
            NonZero::new(1_000_000_000).expect("1_000_000_000 is non-zero"),
        )
        .reduce();

        let mut tracks = Vec::new();
        let mut track_states = HashMap::new();

        for mut track in segment_tracks.tracks {
            // TODO: This should be 64-bit, but track IDs are 32-bit.
            let track_num = u32::try_from(track.number.get())
                .map_err(|_| Error::Unsupported("mkv: track number too large (report this)"))?;

            let mut refused = content_encoding_unsupported(&track.content_encodings);
            let frame_prefix = content_encoding_prefix(&track.content_encodings, 1);
            let private_prefix = content_encoding_prefix(&track.content_encodings, 2);

            if refused.is_none() && (frame_prefix.is_none() || private_prefix.is_none()) {
                refused = Some("mkv: header removal prefix exceeds limit");
            }

            if let Some(reason) = refused {
                warn!("ignoring track {track_num}: {reason}");
            }
            else if let Some(prefix) = private_prefix.as_deref() {
                if !prefix.is_empty() {
                    if let Some(private) = track.codec_private.as_mut() {
                        let mut buf = Vec::with_capacity(prefix.len() + private.len());
                        buf.extend_from_slice(prefix);
                        buf.extend_from_slice(private);
                        *private = buf.into_boxed_slice();
                    }
                }
            }

            // The track's timebase is scaled by the track timestamp scale.
            let track_time_base = time_base
                .scale(track.track_timestamp_scale)
                .ok_or(Error::DecodeError("mkv: track timebase is invalid"))?;

            let is_opus = track.codec_id == "A_OPUS";

            // Create the track state.
            let state = TrackState {
                track_num,
                default_frame_duration: track.default_duration,
                codec_delay: track.codec_delay,
                track_time_base,
                track_timestamp_scale: track.track_timestamp_scale,
                frame_prefix: frame_prefix.unwrap_or_default(),
                refused: refused.is_some(),
                is_opus,
            };

            // Create the track.
            let mut tr = Track::new(state.track_num);

            tr.with_time_base(track_time_base);

            if let Some(lang_bcp47) = &track.lang_bcp47 {
                tr.with_language(lang_bcp47);
            }
            else {
                tr.with_language(&track.lang);
            }

            tr.with_flags(track.flags);

            if is_opus && track.codec_delay.get() > 0 {
                // Opus always runs at 48 kHz, and Track::delay is in decoded frames.
                let delay =
                    (u128::from(track.codec_delay.get()) * 48_000 + 500_000_000) / 1_000_000_000;
                tr.with_delay(u32::try_from(delay).unwrap_or(u32::MAX));
            }

            if refused.is_none() {
                if let Some(codec_params) = make_track_codec_params(track)? {
                    tr.with_codec_params(codec_params);
                }
            }

            tracks.push(tr);
            track_states.insert(state.track_num, state);
        }

        // Populate media information.
        let mut media_info = MediaInfo::new();

        media_info.with_time_base(time_base);

        if let Some(duration) = info.duration {
            media_info.with_duration(Duration::new(duration.get().round() as u64));
        }

        Ok(Self {
            iter: it,
            media_info,
            tracks,
            track_states,
            attachments,
            chapters,
            metadata,
            cues,
            current_cluster,
            frames: VecDeque::new(),
            last_frames: HashMap::new(),
            start_state,
            start_cluster,
            unknown_size_segment,
            #[cfg(test)]
            frames_held_peak: 0,
        })
    }

    #[cfg(test)]
    fn note_held_frames(&mut self, held: usize) {
        let total = self.frames.len() + held;
        if total > self.frames_held_peak {
            self.frames_held_peak = total;
        }
    }

    #[cfg(test)]
    fn held_frames_peak(&self) -> usize {
        self.frames_held_peak
    }

    fn place_lies_after_end(&self, track_id: u32, ts: Timestamp) -> bool {
        let Some(duration) = self.media_info.duration
        else {
            return false;
        };
        let Some(segment_time_base) = self.media_info.time_base
        else {
            return false;
        };
        let Some(track_time_base) =
            self.tracks.iter().find(|track| track.id == track_id).and_then(|track| track.time_base)
        else {
            return false;
        };
        let Some(segment_ts) =
            SignedTrackTicks::from(ts).try_into_segment_ticks(track_time_base, segment_time_base)
        else {
            return false;
        };
        segment_ts.get() > duration.get()
    }

    fn land_on_old_frame(&mut self, old_frames: &mut VecDeque<Frame>, index: usize) {
        old_frames.drain(..index);
        old_frames.append(&mut self.frames);
        std::mem::swap(&mut self.frames, old_frames);
    }

    fn land_on_old_candidate(&mut self, old_frames: &mut VecDeque<Frame>, index: usize) {
        let candidate = old_frames.remove(index).expect("the candidate frame is queued");
        old_frames.drain(..index);
        old_frames.push_front(candidate);
        old_frames.append(&mut self.frames);
        std::mem::swap(&mut self.frames, old_frames);
    }

    fn seek_track_by_ts_forward(
        &mut self,
        track_id: u32,
        ts: Timestamp,
        old_frames: &mut VecDeque<Frame>,
        use_old: bool,
    ) -> Result<SeekedTo> {
        let old_len = if use_old { old_frames.len() } else { 0 };
        let mut old_pos = 0usize;
        let mut new_pos = 0usize;
        let mut candidate: Option<HeldFrame> = None;
        #[cfg(test)]
        self.note_held_frames(old_frames.len());

        loop {
            if let Some(_candidate) = &candidate {
                if matches!(candidate, Some(HeldFrame::Old(..))) && old_pos < old_len {
                    let frame = &old_frames[old_pos];
                    let index = old_pos;
                    let (frame_track, frame_pts) = (frame.track_num, frame.pts.into_ts());
                    old_pos += 1;
                    if frame_track != track_id {
                        continue;
                    }
                    if frame_pts > ts {
                        let Some(HeldFrame::Old(cand_index, cand_pts)) = candidate.take()
                        else {
                            unreachable!();
                        };
                        self.land_on_old_candidate(old_frames, cand_index);
                        return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: cand_pts });
                    }
                    old_pos = index;
                    candidate = None;
                    continue;
                }

                if new_pos < self.frames.len() {
                    let frame = &self.frames[new_pos];
                    let index = new_pos;
                    let (frame_track, frame_pts) = (frame.track_num, frame.pts.into_ts());
                    new_pos += 1;
                    if frame_track != track_id {
                        continue;
                    }
                    if frame_pts > ts {
                        match candidate.take().expect("a held frame") {
                            HeldFrame::Old(cand_index, cand_pts) => {
                                self.land_on_old_candidate(old_frames, cand_index);
                                return Ok(SeekedTo {
                                    track_id,
                                    required_ts: ts,
                                    actual_ts: cand_pts,
                                });
                            }
                            HeldFrame::New(cand_frame, cand_pts) => {
                                old_frames.clear();
                                self.frames.push_front(cand_frame);
                                return Ok(SeekedTo {
                                    track_id,
                                    required_ts: ts,
                                    actual_ts: cand_pts,
                                });
                            }
                        }
                    }
                    candidate = None;
                    for _ in 0..index {
                        self.frames.pop_front();
                    }
                    new_pos = 0;
                    continue;
                }

                if !self.next_element()? {
                    match candidate.take().expect("a held frame") {
                        HeldFrame::Old(cand_index, cand_pts) => {
                            if self.place_lies_after_end(track_id, ts) {
                                return Err(Error::SeekError(SeekErrorKind::OutOfRange));
                            }
                            self.land_on_old_candidate(old_frames, cand_index);
                            return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: cand_pts });
                        }
                        HeldFrame::New(cand_frame, cand_pts) => {
                            if self.place_lies_after_end(track_id, ts) {
                                return Err(Error::SeekError(SeekErrorKind::OutOfRange));
                            }
                            old_frames.clear();
                            self.frames.push_front(cand_frame);
                            return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: cand_pts });
                        }
                    }
                }
                #[cfg(test)]
                {
                    let extra = usize::from(matches!(candidate, Some(HeldFrame::New(..))));
                    self.note_held_frames(old_frames.len() + extra);
                }
                continue;
            }

            if old_pos < old_len {
                let frame = &old_frames[old_pos];
                let index = old_pos;
                let (frame_track, frame_pts, frame_dur) =
                    (frame.track_num, frame.pts.into_ts(), frame.dur.get());
                old_pos += 1;
                if frame_track != track_id {
                    continue;
                }
                if frame_dur == 0 {
                    if frame_pts <= ts {
                        candidate = Some(HeldFrame::Old(index, frame_pts));
                    }
                    else {
                        self.land_on_old_frame(old_frames, index);
                        return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: frame_pts });
                    }
                    continue;
                }
                let next = frame_pts
                    .checked_add(Duration::new(frame_dur))
                    .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;
                if next >= ts {
                    self.land_on_old_frame(old_frames, index);
                    return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: frame_pts });
                }
                continue;
            }

            if let Some(frame) = self.frames.front() {
                let (frame_track, frame_pts, frame_dur) =
                    (frame.track_num, frame.pts.into_ts(), frame.dur.get());
                if frame_track != track_id {
                    self.frames.pop_front();
                    continue;
                }
                if frame_dur == 0 {
                    if frame_pts <= ts {
                        let frame = self.frames.pop_front().expect("a front frame");
                        candidate = Some(HeldFrame::New(frame, frame_pts));
                        new_pos = 0;
                    }
                    else {
                        old_frames.clear();
                        return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: frame_pts });
                    }
                    continue;
                }
                let next = frame_pts
                    .checked_add(Duration::new(frame_dur))
                    .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;
                if next >= ts {
                    old_frames.clear();
                    return Ok(SeekedTo { track_id, required_ts: ts, actual_ts: frame_pts });
                }
                self.frames.pop_front();
                continue;
            }

            if !self.next_element()? {
                return Err(Error::SeekError(SeekErrorKind::OutOfRange));
            }
            #[cfg(test)]
            self.note_held_frames(old_frames.len());
        }
    }

    fn seek_track_by_ts_atomic(
        &mut self,
        id: u32,
        tb: TimeBase,
        ts: Timestamp,
    ) -> Result<SeekedTo> {
        // Save the iterator, cluster, queued frame, and last frame states to restore on error.
        let iter_state = self.iter.save_state();
        let cluster_state = self.current_cluster;
        let last_frames = self.last_frames.clone();
        let mut frames = std::mem::take(&mut self.frames);

        // Once the end was reached the iterator has left the Segment hierarchy. Seek from the
        // first cluster again.
        if self.iter.parent().is_none() {
            self.iter.restore_state(&self.start_state)?;
            self.current_cluster = self.start_cluster;
            self.last_frames.clear();
        }

        match self.seek_track_by_ts(id, tb, ts, &mut frames) {
            Err(err) => {
                // Restore saved iterator, cluster, queued frame, and last frame states.
                self.iter.restore_state(&iter_state)?;
                self.current_cluster = cluster_state;
                self.last_frames = last_frames;
                self.frames = frames;
                Err(err)
            }
            value => value,
        }
    }

    fn seek_track_by_ts(
        &mut self,
        id: u32,
        tb: TimeBase,
        ts: Timestamp,
        old_frames: &mut VecDeque<Frame>,
    ) -> Result<SeekedTo> {
        log::debug!("seeking track_id={id} to ts={ts}");
        let place = SignedTrackTicks::from(ts);
        let mut cue_led = false;

        // If cues exist, seek to the nearest cue point.
        if let Some(cues) = &self.cues {
            let mut target_cue_point = None;

            // Cue points store timestamps in segment ticks while the timestamp being seeked to
            // is in signed Track ticks. Convert to segment ticks for iterating the cue points.
            // If the timestamp is negative, then this is an error because cue points only
            // contain unsigned ticks.
            let segment_time_base =
                self.media_info.time_base.expect("media info time base always populated");
            let target_ts = place
                .try_into_segment_ticks(tb, segment_time_base)
                .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;

            for cue_point in &cues.points {
                let (Some(time), Some(positions)) = (cue_point.time, &cue_point.positions)
                else {
                    continue;
                };
                let (Some(track), Some(cluster_pos)) = (positions.track, positions.cluster_pos)
                else {
                    continue;
                };
                if time > target_ts {
                    break;
                }
                target_cue_point = Some((time, track, cluster_pos, positions.cluster_rel_pos));
            }

            if let Some((timestamp, track, cluster_pos, cluster_rel_pos)) = target_cue_point {
                cue_led = true;
                log::debug!(
                    "found cue point: track_id={}, ts={}, seg_pos={}",
                    track.get(),
                    timestamp,
                    cluster_pos
                );

                // Ascend back to the segment element.
                self.iter.pop_elements_upto(MkvElement::Segment)?;

                // Seek to the specific cluster element.
                self.iter.seek_to_child(cluster_pos)?;

                // Resume iteration.
                let cluster = match self.iter.next_header()? {
                    // The seeked element is a cluster.
                    Some(header) if header.element_type() == MkvElement::Cluster => header,
                    // The seeked element is not a cluster or there were no more elements at the
                    // cue position. The cue point was malformed.
                    _ => return seek_error(SeekErrorKind::Unseekable),
                };

                // Update the current cluster metadata.
                self.current_cluster =
                    Some(ClusterState { timestamp: Some(timestamp), start: cluster.pos() });

                // Descend into the cluster element.
                self.iter.push_element()?;

                // If a cluster relative position is available, seek to the exact simple block or
                // block group element.
                if let Some(cluster_rel_pos) = cluster_rel_pos {
                    // The timestamps of blocks are relative to the timestamp of their cluster, and
                    // that is not the timestamp of the cue point if the cue point is for a block
                    // further on. The timestamp of a cluster precedes its blocks.
                    while let Some(header) = self.iter.next_header()? {
                        match header.element_type() {
                            MkvElement::Timestamp => {
                                let timestamp = self.iter.read_u64()?.map(SegmentTicks::from);
                                if let (Some(cluster), Some(_)) =
                                    (self.current_cluster.as_mut(), timestamp)
                                {
                                    cluster.timestamp = timestamp;
                                }
                                break;
                            }
                            MkvElement::SimpleBlock | MkvElement::BlockGroup => break,
                            _ => (),
                        }
                    }

                    self.iter.seek_to_child(cluster_rel_pos)?;
                }
            }
        }

        if cue_led {
            self.last_frames.clear();
            return self.seek_track_by_ts_forward(id, ts, old_frames, false);
        }

        // A frame without a duration lasts until the next frame of its track, so a queued one
        // at or before the place is scanned with the frames read after it before deciding.
        let durationless_queued = old_frames
            .iter()
            .any(|frame| frame.track_num == id && frame.dur.get() == 0 && frame.pts <= place);
        if durationless_queued {
            return self.seek_track_by_ts_forward(id, ts, old_frames, true);
        }

        let mut from_queue = None;
        for (index, frame) in old_frames.iter().enumerate() {
            if frame.track_num != id {
                continue;
            }
            let end = frame.pts.checked_add_unsigned(frame.dur);
            if frame.pts <= place && end.is_none_or(|end| end >= place) {
                from_queue = Some((index, frame.pts.into_ts()));
                break;
            }
        }
        if let Some((index, actual_ts)) = from_queue {
            for _ in 0..index {
                old_frames.pop_front();
            }
            self.frames = std::mem::take(old_frames);
            return Ok(SeekedTo { track_id: id, required_ts: ts, actual_ts });
        }

        let can_continue = self
            .last_frames
            .get(&id)
            .is_some_and(|span| span.start < place && span.end.is_some_and(|end| end <= place));
        if !can_continue {
            self.iter.restore_state(&self.start_state)?;
            self.current_cluster = self.start_cluster;
            self.last_frames.clear();
        }

        // Seek to exact block.
        self.seek_track_by_ts_forward(id, ts, old_frames, false)
    }

    /// Ends iteration at the end of an unknown-size Segment once the first cluster was seen.
    fn end_at_eof(&mut self) -> Result<()> {
        while self.iter.parent().is_some() {
            self.iter.pop_element()?;
        }
        self.current_cluster = None;
        Ok(())
    }

    fn next_element(&mut self) -> Result<bool> {
        match self.read_next_element() {
            Err(Error::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof
                    && self.unknown_size_segment
                    && self.start_cluster.is_some() =>
            {
                let truncated = !self.iter.eof_at_boundary() || self.iter.has_unfinished_parent();
                if truncated {
                    warn!("truncated matroska element at end of stream");
                }
                self.end_at_eof()?;
                Ok(false)
            }
            result => result,
        }
    }

    fn read_next_element(&mut self) -> Result<bool> {
        match self.iter.next_header()? {
            None => {
                // The EBML iterator has consumed all child elements at the current level of the
                // document.
                match self.iter.parent() {
                    None => {
                        // The parent is the document. The media has ended.
                        return Ok(false);
                    }
                    Some(parent) if parent.element_type() == MkvElement::Cluster => {
                        // The parent was a cluster element. Reset the cluster state.
                        self.current_cluster = None;
                    }
                    _ => (),
                }

                // Ascend to its parent.
                self.iter.pop_element()?;
            }
            Some(child) => {
                match child.element_type() {
                    // Cluster element.
                    MkvElement::Cluster => {
                        self.current_cluster =
                            Some(ClusterState { timestamp: None, start: child.data_pos() });

                        // Descend into the cluster.
                        self.iter.push_element()?;
                    }
                    // Children of a cluster element.
                    MkvElement::Timestamp => {
                        // Cluster timestamp element.
                        match self.current_cluster.as_mut() {
                            Some(cc) => {
                                cc.timestamp = self.iter.read_u64()?.map(SegmentTicks::from)
                            }
                            _ => log::warn!("expected to have cluster"),
                        }
                    }
                    block_type @ (MkvElement::SimpleBlock | MkvElement::BlockGroup) => {
                        // Get the current cluster information.
                        let Some(cluster) = self.current_cluster.as_ref()
                        else {
                            log::warn!("expected to have cluster");
                            return Ok(true);
                        };

                        // Get the cluster timestamp.
                        let Some(cluster_ts) = cluster.timestamp
                        else {
                            log::warn!("missing cluster timestamp");
                            return Ok(true);
                        };

                        // Get block data, duration, and discard padding.
                        let (data, duration, discard_padding) = match block_type {
                            MkvElement::SimpleBlock => (self.iter.read_binary()?, None, None),
                            MkvElement::BlockGroup => {
                                let group = self.iter.read_master_element::<BlockGroupElement>()?;
                                (group.data, group.duration, group.discard_padding)
                            }
                            _ => unreachable!(),
                        };

                        // Extract frames.
                        let first_new = self.frames.len();
                        let extracted = extract_frames(
                            &data,
                            duration,
                            discard_padding,
                            cluster_ts,
                            &self.track_states,
                            &mut self.frames,
                        )?;
                        let last_new = self.frames.len();
                        for index in first_new..last_new {
                            let frame = &self.frames[index];
                            let end = if frame.dur.get() == 0 {
                                None
                            }
                            else {
                                frame.pts.checked_add_unsigned(frame.dur)
                            };
                            let span = FrameSpan { start: frame.pts, end };
                            let track_num = frame.track_num;
                            self.last_frames.insert(track_num, span);
                        }
                        if !extracted {
                            warn!("pts for block is too large");
                            return Ok(false);
                        }
                    }
                    // All other elements.
                    other => {
                        log::debug!("ignored element {other:?}");
                    }
                }
            }
        }

        Ok(true)
    }
}

impl ProbeableFormat<'_> for MkvReader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>>
    where
        Self: Sized,
    {
        Ok(Box::new(MkvReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[support_format!(
            MKV_FORMAT_INFO,
            &["webm", "mkv"],
            &["video/webm", "video/x-matroska"],
            &[b"\x1A\x45\xDF\xA3"] // Top-level element Ebml element
        )]
    }
}

impl FormatReader for MkvReader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &MKV_FORMAT_INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.chapters.as_ref()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        if self.tracks.is_empty() {
            return seek_error(SeekErrorKind::Unseekable);
        }

        match to {
            SeekTo::Time { time, track_id } => {
                let track = match track_id {
                    Some(id) => self.tracks.iter().find(|track| track.id == id),
                    None => self.tracks.first(),
                };
                let track = track.ok_or(Error::SeekError(SeekErrorKind::InvalidTrack))?;
                let tb = track.time_base.expect("track always has a timebase");
                let ts = match tb.calc_timestamp(time) {
                    Some(ts) => ts,
                    None => {
                        warn!("seek ts is too large");
                        return seek_error(SeekErrorKind::OutOfRange);
                    }
                };
                let track_id = track.id;
                self.seek_track_by_ts_atomic(track_id, tb, ts)
            }
            SeekTo::Timestamp { ts, track_id } => {
                match self.tracks.iter().find(|t| t.id == track_id) {
                    Some(track) => {
                        let tb = track.time_base.expect("track always has a timebase");
                        self.seek_track_by_ts_atomic(track_id, tb, ts)
                    }
                    None => seek_error(SeekErrorKind::InvalidTrack),
                }
            }
        }
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(frame) = self.frames.pop_front() {
                let mut packet = Packet::new(
                    frame.track_num,
                    frame.pts.into_ts(),
                    frame.dur.into_dur(),
                    frame.data,
                );
                packet.trim_start = frame.trim_start.into_dur();
                packet.trim_end = frame.trim_end.into_dur();
                return Ok(Some(packet));
            }

            if !self.next_element()? {
                // Reached the end of stream.
                return Ok(None);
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

impl Scoreable for MkvReader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ReadEbml for MediaSourceStream<'_> {}

impl From<EbmlError> for Error {
    fn from(value: EbmlError) -> Self {
        // All non-IO EBML errors are mapped to a decode error.
        let msg = match value {
            EbmlError::IoError(err) => return Error::IoError(err),
            EbmlError::InvalidEbmlElementIdLength => "mkv (ebml): invalid ebml element id length",
            EbmlError::InvalidEbmlDataLength => "mkv (ebml): invalid ebml vint length",
            EbmlError::UnknownElement => "mkv (ebml): the element is unknown",
            EbmlError::UnknownElementDataSize => "mkv (ebml): the element data size is unknown",
            EbmlError::UnexpectedElement => "mkv (ebml): encountered an unexpected element",
            EbmlError::UnexpectedElementDataType => {
                "mkv (ebml): unexpected element data type for the operation"
            }
            EbmlError::UnexpectedElementDataSize => {
                "mkv (ebml): unexpected data size for the element's data type"
            }
            EbmlError::NoElement => "mkv (ebml): no current element",
            EbmlError::NoParent => "mkv (ebml): no parent element",
            EbmlError::NotAnAncestor => {
                "mkv (ebml): the element is not an ancestor of the current element"
            }
            EbmlError::Overrun => "mkv (ebml): the element was overrun when read",
            EbmlError::ExpectedMasterElement => "mkv (ebml): expected a master element",
            EbmlError::ExpectedNonMasterElement => "mkv (ebml): expected a non-master element",
            EbmlError::SeekOutOfRange => "mkv (ebml): the seek was out of range",
            EbmlError::BufferTooSmall => "mkv (ebml): the buffer is too small",
            EbmlError::MaximumDepthReached => "mkv (ebml): maximum ebml document depth reached",
            EbmlError::ElementError(err) => err,
        };
        Error::DecodeError(msg)
    }
}

#[cfg(test)]
#[path = "demuxer_tests.rs"]
mod seek_tests;

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use symphonia_core::errors::Result;
    use symphonia_core::formats::{FormatOptions, FormatReader, TrackFlags};
    use symphonia_core::io::{MediaSourceStream, MediaSourceStreamOptions};

    use super::MkvReader;

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 8 + payload.len());
        out.extend_from_slice(id);
        out.push(0x01);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(payload);
        out
    }

    fn ebml_header() -> Vec<u8> {
        element(&[0x1a, 0x45, 0xdf, 0xa3], &element(&[0x42, 0x82], b"matroska"))
    }

    fn info(payload: &[u8]) -> Vec<u8> {
        element(&[0x15, 0x49, 0xa9, 0x66], payload)
    }

    fn info_with_apps() -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&element(&[0x4d, 0x80], b"invented muxer"));
        payload.extend_from_slice(&element(&[0x57, 0x41], b"invented writer"));
        info(&payload)
    }

    fn track_entry(flag_default: Option<u8>) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&element(&[0xd7], &[1]));
        payload.extend_from_slice(&element(&[0x73, 0xc5], &[1]));
        payload.extend_from_slice(&element(&[0x86], b"V_INVENTED"));
        if let Some(value) = flag_default {
            payload.extend_from_slice(&element(&[0x88], &[value]));
        }
        element(&[0xae], &payload)
    }

    fn tracks(flag_default: Option<u8>) -> Vec<u8> {
        element(&[0x16, 0x54, 0xae, 0x6b], &track_entry(flag_default))
    }

    fn file_with_info(info: Vec<u8>) -> Vec<u8> {
        let mut segment = info;
        segment.extend_from_slice(&tracks(None));
        let mut file = ebml_header();
        file.extend_from_slice(&element(&[0x18, 0x53, 0x80, 0x67], &segment));
        file
    }

    fn chapters_without_uid() -> Vec<u8> {
        let mut chapter = Vec::new();
        chapter.extend_from_slice(&element(&[0x73, 0xc4], &[7]));
        chapter.extend_from_slice(&element(&[0x91], &[0]));
        chapter.extend_from_slice(&element(&[0x80], &element(&[0x85], b"Invented chapter")));
        let edition = element(&[0x45, 0xb9], &element(&[0xb6], &chapter));
        element(&[0x10, 0x43, 0xa7, 0x70], &edition)
    }

    fn file_with_chapters(chapters: Vec<u8>) -> Vec<u8> {
        let mut segment = info_with_apps();
        segment.extend_from_slice(&chapters);
        segment.extend_from_slice(&tracks(None));
        let mut file = ebml_header();
        file.extend_from_slice(&element(&[0x18, 0x53, 0x80, 0x67], &segment));
        file
    }

    fn file_with_junk_after_unknown_size_segment(junk: &[u8]) -> Vec<u8> {
        let mut file = ebml_header();
        file.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xff]);
        file.extend_from_slice(junk);
        file.extend_from_slice(&info_with_apps());
        file.extend_from_slice(&tracks(None));
        file.extend_from_slice(&element(&[0x1f, 0x43, 0xb6, 0x75], &[]));
        file
    }

    fn read_mkv(bytes: Vec<u8>) -> Result<MkvReader<'static>> {
        let mss = MediaSourceStream::new(
            Box::new(Cursor::new(bytes)),
            MediaSourceStreamOptions::default(),
        );
        MkvReader::try_new(mss, FormatOptions::default())
    }

    #[test]
    fn mkv_without_muxing_or_writing_app_opens() {
        let missing_muxing = info(&element(&[0x57, 0x41], b"invented writer"));
        let missing_writing = info(&element(&[0x4d, 0x80], b"invented muxer"));

        let _ = read_mkv(file_with_info(info_with_apps())).unwrap();
        let _ = read_mkv(file_with_info(missing_muxing)).unwrap();
        let _ = read_mkv(file_with_info(missing_writing)).unwrap();
        let _ = read_mkv(file_with_info(info(&[]))).unwrap();
    }

    #[test]
    fn mkv_chapter_edition_without_uid_opens() {
        let reader = read_mkv(file_with_chapters(chapters_without_uid())).unwrap();
        assert_eq!(reader.chapters().unwrap().items.len(), 1);
    }

    #[test]
    fn mkv_with_junk_after_unknown_size_segment_opens() {
        let reader = read_mkv(file_with_junk_after_unknown_size_segment(&[0x0a; 134])).unwrap();
        assert_eq!(reader.tracks().len(), 1);
    }

    #[test]
    fn mkv_global_elements_in_junk_do_not_hide_tracks() {
        let junk = [0x0a, 0xec, 0x40, 0x64, 0xbf, 0x40, 0x64];
        let reader = read_mkv(file_with_junk_after_unknown_size_segment(&junk)).unwrap();
        assert_eq!(reader.tracks().len(), 1);
    }

    fn file_with_track_flag(flag_default: Option<u8>) -> Vec<u8> {
        let mut segment = info_with_apps();
        segment.extend_from_slice(&tracks(flag_default));
        let mut file = ebml_header();
        file.extend_from_slice(&element(&[0x18, 0x53, 0x80, 0x67], &segment));
        file
    }

    #[test]
    fn mkv_track_without_flag_default_is_default() {
        let reader = read_mkv(file_with_track_flag(None)).unwrap();
        assert!(reader.tracks()[0].flags.contains(TrackFlags::DEFAULT));

        let reader = read_mkv(file_with_track_flag(Some(0))).unwrap();
        assert!(!reader.tracks()[0].flags.contains(TrackFlags::DEFAULT));

        let reader = read_mkv(file_with_track_flag(Some(1))).unwrap();
        assert!(reader.tracks()[0].flags.contains(TrackFlags::DEFAULT));
    }
}
