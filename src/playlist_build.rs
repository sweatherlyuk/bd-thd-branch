//! Playlist-level TrueHD and AC-3 stream construction.
//! Strategy estimates are accumulated from the same live selector decisions.
//!
//! PCM matching compares decoded audio at PlayItem joins; the TrueHD output-timing
//! strategy uses the native decoder's duplicate-time flag for every trimmed AU.
//! Retained compressed access units are copied unchanged; lossless-check repair
//! and output validation run before the candidate elementary stream is published.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::{BTreeMap, HashMap, VecDeque}, fs, io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}, rc::Rc};

use crate::{
    ac3_timeline_from_frames, assemble_interleaved_track_to_writer, assemble_selected_track_to_writer, find_ac3_candidates,
    repair_truehd_file, scan_disc_folder, split_mixed_clip_for_playitem_bounded_stream, split_mixed_clip_for_playitem_diagnostics_stream, TrueHdStreamValidator,
    trim_playitem_timeline, truehd_timeline_from_compact_frames, AssembledTrackReport,
    DiscScanReport, DiscPlayItemReport, PlaylistFrameSelectionPlan, PlayItemFrameSelection,
    ConnectionPlanEntry, PTS_SUBTICKS_PER_TICK, PlaylistStreamPlan,
    PlaylistStreamSourceItem, PlayItemTiming, PlaylistFrameObserver,
    FrameSelectionDecision, FrameDisposition, FrameMatchingStrategy, StreamCodec, StreamFrame, BoundaryFrameQueue,
};


/// Sum codec/header-derived durations for every observed frame. A total is only
/// available when every expected frame contributed one positive duration.
fn sum_frame_durations(histogram: &BTreeMap<i64, usize>, expected_count: usize) -> Option<i64> {
    let observed = histogram.values().try_fold(0usize, |sum, count| sum.checked_add(*count))?;
    if observed != expected_count { return None; }
    let total = histogram.iter().try_fold(0i128, |sum, (&duration, &count)| {
        if duration <= 0 { return None; }
        sum.checked_add(i128::from(duration).checked_mul(i128::try_from(count).ok()?)?)
    })?;
    i64::try_from(total).ok()
}

fn duration_for_frame_count(frame_count: usize, frame_duration_90khz_subticks: Option<i64>) -> Option<i64> {
    if frame_count == 0 { return Some(0); }
    let frames = i128::try_from(frame_count).ok()?;
    let duration = frames.checked_mul(i128::from(frame_duration_90khz_subticks?))?;
    i64::try_from(duration).ok()
}

/// Matcher output duration is the input duration minus the exact durations of
/// the frames this selector dropped; no representative-frame estimate is used.
#[derive(Debug, Clone)]
struct MatcherExclusionAccumulator {
    excluded_frame_count: usize,
    excluded_duration_90khz_subticks: i128,
    durations_complete: bool,
}
impl MatcherExclusionAccumulator {
    fn new() -> Self {
        Self { excluded_frame_count: 0, excluded_duration_90khz_subticks: 0, durations_complete: true }
    }
    fn observe(&mut self, decision: &FrameSelectionDecision) {
        if decision.disposition == FrameDisposition::Dropped {
            self.excluded_frame_count = self.excluded_frame_count.saturating_add(1);
            match decision.duration_90khz_subticks.filter(|duration| *duration > 0) {
                Some(duration) if self.durations_complete => {
                    if let Some(total) = self.excluded_duration_90khz_subticks.checked_add(i128::from(duration)) {
                        self.excluded_duration_90khz_subticks = total;
                    } else {
                        self.durations_complete = false;
                    }
                }
                _ => self.durations_complete = false,
            }
        }
    }
    fn report(&self) -> MatcherExclusionSummary {
        MatcherExclusionSummary {
            excluded_frame_count: self.excluded_frame_count,
            excluded_duration_90khz_subticks: self.durations_complete
                .then(|| i64::try_from(self.excluded_duration_90khz_subticks).ok())
                .flatten(),
        }
    }
}
fn estimate_matcher_output(
    input_frame_count: usize,
    input_duration_90khz_subticks: Option<i64>,
    exclusions: &MatcherExclusionSummary,
) -> Result<FrameMatcherOutputEstimate> {
    let output_frame_count = input_frame_count.checked_sub(exclusions.excluded_frame_count)
        .context("matcher dropped-frame count exceeds the MPLS-trimmed input frame count")?;
    let output_duration_90khz_subticks = input_duration_90khz_subticks
        .zip(exclusions.excluded_duration_90khz_subticks)
        .and_then(|(input, excluded)| input.checked_sub(excluded));
    Ok(FrameMatcherOutputEstimate {
        excluded_frame_count: exclusions.excluded_frame_count,
        output_frame_count,
        output_duration_90khz_subticks,
    })
}

/// Apply decisions from PlaylistStreamWriter to the compact legacy diagnostic
/// timeline. This does not re-run PCM matching: source offset + PlayItem index
/// identify the exact frame that the authoritative selector kept or dropped.
fn apply_stream_selection_decisions(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &mut PlaylistFrameSelectionPlan,
    dropped_decisions: &[FrameSelectionDecision],
    codec: StreamCodec,
    elementary_bases: &[Option<u64>],
    expected_decision_count: usize,
) -> Result<usize> {
    ensure!(timelines.len() == plan.play_items.len()
        && timelines.len() == elementary_bases.len(),
        "streamed decision/timeline PlayItem counts differ");
    let expected_frames = timelines.iter().map(|timeline| timeline.frame_count).sum::<usize>();
    ensure!(expected_decision_count == expected_frames,
        "shared {:?} selector emitted {} decisions for {} trimmed frames",
        codec, expected_decision_count, expected_frames);

    let mut dropped = 0usize;
    for decision in dropped_decisions.iter().filter(|decision| decision.codec == codec) {
        ensure!(decision.disposition == FrameDisposition::Dropped,
            "diagnostic capture retained a non-drop {:?} decision", codec);
        let item_index = decision.play_item_index.checked_sub(1)
            .context("streamed selection decision has a non-one-based PlayItem index")?;
        let timeline = timelines.get(item_index)
            .context("streamed selection decision references an unknown PlayItem")?;
        ensure!(timeline.play_item_index == Some(decision.play_item_index),
            "streamed selection decision PlayItem identity does not match diagnostic timeline");
        let base = elementary_bases[item_index]
            .context("missing elementary-stream base for a dropped frame's PlayItem")?;
        let local_offset = decision.source_offset.checked_sub(base)
            .context("dropped frame precedes its PlayItem elementary-stream base")?;
        let frame_index = timeline.frame_index_for_source_offset(local_offset)
            .context("shared selector dropped a frame absent from retained boundary context")?;

        let selection = &mut plan.play_items[item_index];
        let selected = selection.selected_frame_indices.iter()
            .position(|index| *index == frame_index)
            .context("shared selector emitted a duplicate drop decision for one frame")?;
        selection.selected_frame_indices.remove(selected);
        selection.dropped_frame_indices.push(frame_index);
        dropped += 1;
    }

    for selection in &mut plan.play_items {
        selection.selected_frame_indices.sort_unstable();
        selection.dropped_frame_indices.sort_unstable();
    }
    Ok(dropped)
}




/// Write one JSONL record to the full TrueHD internal-timing scratch spool.
/// The returned length includes the terminating LF byte.
fn write_truehd_internal_timing_spool_record<W: Write>(
    writer: &mut W,
    range: &crate::audio_split::TrueHdRange,
) -> Result<usize> {
    let encoded = serde_json::to_vec(range)
        .context("serializing streamed TrueHD internal-timing metadata")?;
    writer.write_all(&encoded)
        .context("writing streamed TrueHD internal-timing metadata")?;
    writer.write_all(b"\n")
        .context("terminating streamed TrueHD internal-timing metadata row")?;
    Ok(encoded.len() + 1)
}

/// Explicitly close and remove the full-report scratch spool once it has been
/// consumed. NamedTempFile also cleans up on drop; close makes successful-run
/// cleanup immediate and reports filesystem errors instead of silently
/// leaving a large diagnostic artifact behind.
fn close_truehd_internal_timing_spool(
    spool: Option<tempfile::NamedTempFile>,
) -> Result<()> {
    if let Some(spool) = spool {
        let path = spool.path().to_path_buf();
        spool.close()
            .with_context(|| format!("removing TrueHD internal-timing scratch file {}", path.display()))?;
    }
    Ok(())
}

fn retain_first_last_two<T>(frames: &mut Vec<T>, frame_index: usize, frame: T) {
    if frame_index < 2 { frames.push(frame); }
    else { if frames.len() == 4 { frames.remove(2); } frames.push(frame); }
}

#[derive(Default)]
struct PlaylistDiagnosticItemCapture {
    truehd_all_frames: usize,
    ac3_all_frames: usize,
    truehd_trimmed_frames: usize,
    ac3_trimmed_frames: usize,
    truehd_timeline_edges: Vec<crate::audio_split::TrueHdTimelineFrame>,
    truehd_pcm_first: Vec<TrueHdPcmFrameEdge>,
    truehd_pcm_last: VecDeque<TrueHdPcmFrameEdge>,
    ac3_candidates: Vec<crate::audio_split::Ac3Candidate>,
    ac3_pcm_first: Vec<Ac3PcmFrameEdge>,
    ac3_pcm_last: VecDeque<Ac3PcmFrameEdge>,
}

impl PlaylistDiagnosticItemCapture {
    /// Return a codec-local index that advances only for frames delivered after
    /// playlist-global MPLS interval trimming. Candidates wholly outside the
    /// playlist timeline must never consume one of the first-two PCM edge slots.
    fn next_trimmed_frame_index(&mut self, codec: StreamCodec) -> usize {
        let counter = match codec {
            StreamCodec::TrueHd => &mut self.truehd_trimmed_frames,
            StreamCodec::Ac3 => &mut self.ac3_trimmed_frames,
        };
        let index = *counter;
        *counter = counter.saturating_add(1);
        index
    }
}

const MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES: usize = 64 * 1024 * 1024;
const MAX_BOUNDARY_CAPTURE_INCOMING_BYTES: usize = 64 * 1024 * 1024;
const MAX_BOUNDARY_CAPTURE_TOTAL_BYTES: usize = 512 * 1024 * 1024;
const BOUNDARY_CAPTURE_OUTGOING_AC3_FRAMES: usize = 20;
const BOUNDARY_CAPTURE_INCOMING_POST_IN_FRAMES: usize = 20;
const BOUNDARY_CAPTURE_PLAYLIST_END_FRAMES_PER_CODEC: usize = 20;
#[derive(Debug, Clone, serde::Serialize)]
struct BoundaryCaptureFrame {
    codec: String, play_item_index: usize, clip_id: String, frame_index: usize,
    region: String, local_pts_90khz_subticks: i64, pts_90khz_subticks: Option<i64>,
    duration_90khz_subticks: Option<i64>, in_time_45khz: u64, out_time_45khz: u64,
    relative_to_in_90khz_subticks: i128, relative_to_out_90khz_subticks: i128,
    within_mpls_in_out_window: bool, source_offset: u64,
    local_elementary_start: u64, local_elementary_end: u64,
    global_elementary_start: u64, global_elementary_end: u64,
    truehd_filtered_offset: Option<usize>, truehd_initial_timestamp_prefix: bool,
    truehd_input_timing_16: Option<u16>,
    truehd_restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    truehd_effective_output_timing_16: Option<u16>,
    parser_branch_advance_samples: Option<usize>, parser_branch_valid: Option<bool>,
    parser_branch_failed_conditions: Vec<String>, truehd_decoder_duplicate: Option<bool>,
    major_sync: Option<bool>, ac3_frame_complete: Option<bool>,
    ac3_crc1_valid: Option<bool>, ac3_crc2_valid: Option<bool>,
    ac3_header: Option<crate::audio_split::Ac3FrameHeader>,
    decoded_sample_count: Option<usize>, decoded_sample_rate_hz: Option<u32>,
    decoded_channel_count: Option<usize>,
    payload_offset: usize, payload_length: usize, provenance: crate::FrameProvenance,
}
#[derive(Debug, Default)]
struct BoundaryCaptureSideCapture { bytes: Vec<u8>, frames: Vec<BoundaryCaptureFrame> }
struct BoundaryCapturePendingFrame {
    frame: StreamFrame, frame_index: usize, local_offset: usize, local_pts: i64,
    in_time_45khz: u64, out_time_45khz: u64,
}
struct BoundaryCaptureRawCapture {
    outgoing_play_item: usize, incoming_play_item: usize, total_play_items: usize,
    outgoing_started: bool, outgoing: BoundaryCaptureSideCapture,
    incoming: BoundaryCaptureSideCapture, playlist_start: BoundaryCaptureSideCapture,
    playlist_end: BoundaryCaptureSideCapture,
    outgoing_ac3_tail: VecDeque<BoundaryCapturePendingFrame>,
    playlist_end_tail: VecDeque<BoundaryCapturePendingFrame>,
    playlist_end_tail_counts: [usize; 2],
    playlist_end_tail_flushed: bool,
    incoming_post_in_count: [usize; 2],
}
impl BoundaryCaptureRawCapture {
    fn new(outgoing_play_item: usize, incoming_play_item: usize, total_play_items: usize) -> Self {
        Self {
            outgoing_play_item, incoming_play_item, total_play_items, outgoing_started: false,
            outgoing: BoundaryCaptureSideCapture::default(),
            incoming: BoundaryCaptureSideCapture::default(),
            playlist_start: BoundaryCaptureSideCapture::default(),
            playlist_end: BoundaryCaptureSideCapture::default(),
            outgoing_ac3_tail: VecDeque::new(),
            playlist_end_tail: VecDeque::new(),
            playlist_end_tail_counts: [0; 2],
            playlist_end_tail_flushed: false,
            incoming_post_in_count: [0; 2],
        }
    }
    fn push_frame(
        side: &mut BoundaryCaptureSideCapture, frame: &StreamFrame, frame_index: usize,
        local_offset: usize, local_pts: i64, in_time_45khz: u64,
        out_time_45khz: u64, region: &str, limit: usize,
    ) -> Result<()> {
        let next_len = side.bytes.len().checked_add(frame.compressed_bytes.len())
            .context("boundary capture byte count overflow")?;
        anyhow::ensure!(next_len <= limit,
            "boundary capture exceeded its {} MiB per-side safety limit; no partial archive was written",
            limit / (1024 * 1024));
        let payload_offset = side.bytes.len();
        side.bytes.extend_from_slice(&frame.compressed_bytes);
        let in_pts = i128::from(in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let out_pts = i128::from(out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let pts = i128::from(local_pts);
        side.frames.push(BoundaryCaptureFrame {
            codec: match frame.codec { StreamCodec::TrueHd => "truehd", StreamCodec::Ac3 => "ac3" }.to_owned(),
            play_item_index: frame.play_item_index, clip_id: frame.clip_id.clone(),
            frame_index, region: region.to_owned(), local_pts_90khz_subticks: local_pts,
            pts_90khz_subticks: frame.pts_90khz_subticks,
            duration_90khz_subticks: frame.duration_90khz_subticks,
            in_time_45khz, out_time_45khz,
            relative_to_in_90khz_subticks: pts - in_pts,
            relative_to_out_90khz_subticks: pts - out_pts,
            within_mpls_in_out_window: pts > in_pts && pts <= out_pts,
            source_offset: frame.source_offset,
            local_elementary_start: local_offset as u64,
            local_elementary_end: (local_offset as u64).saturating_add(frame.compressed_bytes.len() as u64),
            global_elementary_start: frame.provenance.elementary_start,
            global_elementary_end: frame.provenance.elementary_end,
            truehd_filtered_offset: frame.truehd_filtered_offset,
            truehd_initial_timestamp_prefix: frame.truehd_initial_timestamp_prefix,
            truehd_input_timing_16: frame.truehd_input_timing_16,
            truehd_restart_output_timings: frame.truehd_restart_output_timings.clone(),
            truehd_effective_output_timing_16: frame.truehd_effective_output_timing_16,
            parser_branch_advance_samples: frame.parser_branch_advance_samples,
            parser_branch_valid: frame.parser_branch_valid,
            parser_branch_failed_conditions: frame.parser_branch_failed_conditions.clone(),
            truehd_decoder_duplicate: frame.truehd_decoder_duplicate,
            major_sync: frame.major_sync, ac3_frame_complete: frame.ac3_frame_complete,
            ac3_crc1_valid: frame.ac3_crc1_valid, ac3_crc2_valid: frame.ac3_crc2_valid,
            ac3_header: frame.ac3_header,
            decoded_sample_count: frame.pcm.as_ref().map(|pcm| pcm.samples.len() / pcm.channel_count),
            decoded_sample_rate_hz: frame.pcm.as_ref().map(|pcm| pcm.sample_rate_hz),
            decoded_channel_count: frame.pcm.as_ref().map(|pcm| pcm.channel_count),
            payload_offset, payload_length: frame.compressed_bytes.len(),
            provenance: frame.provenance.clone(),
        });
        Ok(())
    }
    fn flush_outgoing_ac3_tail(&mut self) -> Result<()> {
        while let Some(p) = self.outgoing_ac3_tail.pop_front() {
            Self::push_frame(&mut self.outgoing, &p.frame, p.frame_index, p.local_offset,
                p.local_pts, p.in_time_45khz, p.out_time_45khz, "outgoing_ac3_tail_context",
                MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
        }
        Ok(())
    }
    fn observe_outgoing_context(
        &mut self, frame: &StreamFrame, frame_index: usize, local_offset: usize,
        local_pts: i64, in_time_45khz: u64, out_time_45khz: u64,
    ) -> Result<()> {
        if frame.play_item_index != self.outgoing_play_item { return Ok(()); }
        let in_pts = i128::from(in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let out_pts = i128::from(out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let pts = i128::from(local_pts);
        match frame.codec {
            StreamCodec::TrueHd => {
                if pts > out_pts {
                    Self::push_frame(&mut self.outgoing, frame, frame_index, local_offset,
                        local_pts, in_time_45khz, out_time_45khz, "after_out",
                        MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
                    return Ok(());
                }
                if frame.major_sync == Some(true) {
                    self.outgoing = BoundaryCaptureSideCapture::default();
                    self.outgoing_started = true;
                }
                if self.outgoing_started {
                    Self::push_frame(&mut self.outgoing, frame, frame_index, local_offset,
                        local_pts, in_time_45khz, out_time_45khz, "outgoing_truehd_restart_context",
                        MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
                }
            }
            StreamCodec::Ac3 => {
                if pts > out_pts {
                    self.flush_outgoing_ac3_tail()?;
                    Self::push_frame(&mut self.outgoing, frame, frame_index, local_offset,
                        local_pts, in_time_45khz, out_time_45khz, "after_out",
                        MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
                } else if pts > in_pts {
                    let retained = frame.clone();
                    self.outgoing_ac3_tail.push_back(BoundaryCapturePendingFrame {
                        frame: retained, frame_index, local_offset, local_pts,
                        in_time_45khz, out_time_45khz,
                    });
                    while self.outgoing_ac3_tail.len() > BOUNDARY_CAPTURE_OUTGOING_AC3_FRAMES {
                        self.outgoing_ac3_tail.pop_front();
                    }
                }
            }
        }
        Ok(())
    }
    fn observe_incoming_context(
        &mut self, frame: &StreamFrame, frame_index: usize, local_offset: usize,
        local_pts: i64, in_time_45khz: u64, out_time_45khz: u64,
    ) -> Result<()> {
        if frame.play_item_index != self.incoming_play_item { return Ok(()); }
        let in_pts = i128::from(in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let out_pts = i128::from(out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let pts = i128::from(local_pts);
        if pts <= in_pts {
            Self::push_frame(&mut self.incoming, frame, frame_index, local_offset,
                local_pts, in_time_45khz, out_time_45khz, "before_or_at_in",
                MAX_BOUNDARY_CAPTURE_INCOMING_BYTES)?;
        } else if pts <= out_pts {
            let slot = match frame.codec { StreamCodec::TrueHd => 0, StreamCodec::Ac3 => 1 };
            if self.incoming_post_in_count[slot] < BOUNDARY_CAPTURE_INCOMING_POST_IN_FRAMES {
                Self::push_frame(&mut self.incoming, frame, frame_index, local_offset,
                    local_pts, in_time_45khz, out_time_45khz, "first_after_in",
                    MAX_BOUNDARY_CAPTURE_INCOMING_BYTES)?;
                self.incoming_post_in_count[slot] += 1;
            }
        }
        Ok(())
    }
    /// Also capture the outer playlist edges when this capture set includes
    /// the first or final internal join. These are distinct from join context.
    fn flush_playlist_end_tail(&mut self) -> Result<()> {
        while let Some(pending) = self.playlist_end_tail.pop_front() {
            Self::push_frame(&mut self.playlist_end, &pending.frame, pending.frame_index,
                pending.local_offset, pending.local_pts, pending.in_time_45khz,
                pending.out_time_45khz, "playlist_end_out_tail_context",
                MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
        }
        self.playlist_end_tail_flushed = true;
        Ok(())
    }

    fn observe_playlist_edge_context(
        &mut self, frame: &StreamFrame, frame_index: usize, local_offset: usize,
        local_pts: i64, in_time_45khz: u64, out_time_45khz: u64,
    ) -> Result<()> {
        let in_pts = i128::from(in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let out_pts = i128::from(out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let pts = i128::from(local_pts);
        if self.outgoing_play_item == 1 && frame.play_item_index == 1 && pts <= in_pts {
            Self::push_frame(&mut self.playlist_start, frame, frame_index, local_offset,
                local_pts, in_time_45khz, out_time_45khz, "playlist_start_before_or_at_in",
                MAX_BOUNDARY_CAPTURE_INCOMING_BYTES)?;
        }
        if self.incoming_play_item == self.total_play_items
            && frame.play_item_index == self.total_play_items
        {
            if pts > out_pts {
                // Flush the bounded in-window tail before appending post-OUT
                // frames, preserving elementary-stream order in the archive.
                if !self.playlist_end_tail_flushed {
                    self.flush_playlist_end_tail()?;
                }
                Self::push_frame(&mut self.playlist_end, frame, frame_index, local_offset,
                    local_pts, in_time_45khz, out_time_45khz, "playlist_end_after_out",
                    MAX_BOUNDARY_CAPTURE_OUTGOING_BYTES)?;
            } else if !self.playlist_end_tail_flushed {
                let slot = match frame.codec {
                    StreamCodec::TrueHd => 0,
                    StreamCodec::Ac3 => 1,
                };
                self.playlist_end_tail.push_back(BoundaryCapturePendingFrame {
                    frame: frame.clone(),
                    frame_index,
                    local_offset,
                    local_pts,
                    in_time_45khz,
                    out_time_45khz,
                });
                self.playlist_end_tail_counts[slot] =
                    self.playlist_end_tail_counts[slot].saturating_add(1);
                while self.playlist_end_tail_counts[slot]
                    > BOUNDARY_CAPTURE_PLAYLIST_END_FRAMES_PER_CODEC
                {
                    let oldest = self.playlist_end_tail.iter().position(|pending| {
                        matches!(
                            (slot, pending.frame.codec),
                            (0, StreamCodec::TrueHd) | (1, StreamCodec::Ac3)
                        )
                    }).context("playlist end tail count has no matching queued frame")?;
                    self.playlist_end_tail.remove(oldest);
                    self.playlist_end_tail_counts[slot] -= 1;
                }
            }
        }
        Ok(())
    }

    fn write_archive(mut self, items: &[DiscPlayItemReport], output_dir: &Path, playlist_path: &Path) -> Result<PathBuf> {
        self.flush_outgoing_ac3_tail()?;
        if self.incoming_play_item == self.total_play_items && !self.playlist_end_tail_flushed {
            self.flush_playlist_end_tail()?;
        }
        let outgoing = items.get(self.outgoing_play_item - 1).context("outgoing capture PlayItem is unavailable")?;
        let incoming = items.get(self.incoming_play_item - 1).context("incoming capture PlayItem is unavailable")?;
        let output = output_dir.join(format!("boundary-capture-{:03}-to-{:03}.zip",
            self.outgoing_play_item, self.incoming_play_item));
        let metadata = serde_json::json!({
            "schema_version": 3,
            "description": "Codec-independent frame-aligned boundary capture from the authoritative playlist diagnostic pipeline",
            "playlist": playlist_path.display().to_string(),
            "outgoing": {
                "play_item_index": outgoing.index, "clip_id": outgoing.clip_id,
                "m2ts": outgoing.stream_path, "audio_pid": outgoing.matched_truehd_pids.first().copied(),
                "frame_count_captured": self.outgoing.frames.len(), "payload_bytes": self.outgoing.bytes.len(),
                "regions": ["outgoing_truehd_restart_context", "outgoing_ac3_tail_context", "after_out"],
                "truehd_context_status": if self.outgoing_started { "major_sync_restart_point_captured" } else { "no_major_sync_restart_point_captured" },
                "ac3_tail_frame_limit": BOUNDARY_CAPTURE_OUTGOING_AC3_FRAMES
            },
            "incoming": {
                "play_item_index": incoming.index, "clip_id": incoming.clip_id,
                "m2ts": incoming.stream_path, "audio_pid": incoming.matched_truehd_pids.first().copied(),
                "frame_count_captured": self.incoming.frames.len(), "payload_bytes": self.incoming.bytes.len(),
                "regions": ["before_or_at_in", "first_after_in"],
                "pre_in_frames_are_uncapped": true,
                "post_in_frame_limit_per_codec": BOUNDARY_CAPTURE_INCOMING_POST_IN_FRAMES
            },
            "playlist_edges": {
                "start_before_in": {
                    "included": self.outgoing_play_item == 1,
                    "frame_count": self.playlist_start.frames.len(),
                    "payload_bytes": self.playlist_start.bytes.len(),
                    "payload_file": "playlist-start-before-in.frames"
                },
                "end_out_tail_and_after_out": {
                    "included": self.incoming_play_item == self.total_play_items,
                    "frame_count": self.playlist_end.frames.len(),
                    "payload_bytes": self.playlist_end.bytes.len(),
                    "payload_file": "playlist-end-out-tail-and-after-out.frames",
                    "in_window_tail_frames_per_codec": BOUNDARY_CAPTURE_PLAYLIST_END_FRAMES_PER_CODEC
                }
            },
            "payload_layout": {
                "outgoing": "outgoing.frames", "incoming": "incoming.frames",
                "offset_semantics": "payload_offset and payload_length address complete compressed frames in the corresponding side file"
            },
            "notes": [
                "TrueHD access units and AC-3 frames are copied unchanged from the shared complete-frame observer path.",
                "Every incoming frame at or before MPLS IN is captured; the first 20 frames after IN are captured for each codec.",
                "The final 20 in-window outgoing AC-3 frames and every outgoing frame after MPLS OUT are captured.",
                "The final playlist edge archive also includes the last 20 frames at or before MPLS OUT for each codec, followed by every frame starting after OUT. The in-window tail deliberately includes frames whose presentation interval straddles OUT.",
                "Outgoing TrueHD capture starts at the most recent major-sync AU and continues through the final in-window AU; all outgoing TrueHD frames after OUT are also captured.",
                "Each record includes PES anchors, timestamp-prefix provenance, physical M2TS source spans, and elementary-stream coordinates.",
                "Capture bytes are diagnostic only and do not participate in frame selection, trimming, or output assembly."
            ]
        });
        let frames = serde_json::json!({
            "outgoing": self.outgoing.frames,
            "incoming": self.incoming.frames,
            "playlist_start_before_in": self.playlist_start.frames,
            "playlist_end_out_tail_and_after_out": self.playlist_end.frames
        });
        let mut entries = vec![
            ("capture.json", serde_json::to_vec_pretty(&metadata)?),
            ("frames.json", serde_json::to_vec_pretty(&frames)?),
            ("outgoing.frames", self.outgoing.bytes),
            ("incoming.frames", self.incoming.bytes),
        ];
        if self.outgoing_play_item == 1 {
            entries.push(("playlist-start-before-in.frames", self.playlist_start.bytes));
        }
        if self.incoming_play_item == self.total_play_items {
            entries.push(("playlist-end-out-tail-and-after-out.frames", self.playlist_end.bytes));
        }
        crate::fragment_extract::write_zip(&output, entries)?;
        Ok(output)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MplsTrimCounts {
    // Codec slot: TrueHD=0, AC-3=1. Reason slot: before-playlist-IN=0, after-playlist-OUT=1.
    by_codec: [[usize; 2]; 2],
}

impl MplsTrimCounts {
    fn record(
        &mut self,
        codec: StreamCodec,
        reason: crate::stream_playlist::MplsTrimReason,
    ) {
        let codec_slot = match codec {
            StreamCodec::TrueHd => 0,
            StreamCodec::Ac3 => 1,
        };
        let reason_slot = match reason {
            crate::stream_playlist::MplsTrimReason::BeforeIn => 0,
            crate::stream_playlist::MplsTrimReason::AfterOut => 1,
        };
        self.by_codec[codec_slot][reason_slot] =
            self.by_codec[codec_slot][reason_slot].saturating_add(1);
    }

    fn for_codec(self, codec: StreamCodec) -> [usize; 2] {
        self.by_codec[match codec {
            StreamCodec::TrueHd => 0,
            StreamCodec::Ac3 => 1,
        }]
    }
}

fn finish_video_before_audio_validation<T>(
    finish_video: impl FnOnce() -> Result<T>,
    validate_audio: impl FnOnce() -> Result<()>,
) -> Result<T> {
    // VideoTimingPacketStream::finish drops the sender, joins its worker, and
    // therefore waits for the video CSV writers to flush before audio checks
    // are allowed to return an error.
    let video_report = finish_video()?;
    validate_audio()?;
    Ok(video_report)
}

struct PlaylistDiagnosticCapture {
    items: Vec<DiscPlayItemReport>,
    source_ranges: Vec<(u64, u64)>,
    playlist_bases: Vec<i128>,
    elementary_bases: Vec<Option<u64>>,
    active_pes_anchors: Vec<Option<crate::PesFrameAnchor>>,
    truehd_anchor_ids: Vec<Option<u64>>,
    truehd_anchor_frame_indices: Vec<Option<usize>>,
    ac3_anchor_ids: Vec<Option<u64>>,
    ac3_anchor_frame_indices: Vec<Option<usize>>,
    pusi_prefix: Vec<PusiPrefixPlayItemDiagnostic>,
    pusi_global_ranges: Vec<(Option<u64>, Option<u64>)>,
    active_pes_start_items: HashMap<u64, usize>,
    truehd_frame_provenance: FrameProvenanceSummary,
    ac3_frame_provenance: FrameProvenanceSummary,
    truehd_frame_duration_histogram: BTreeMap<i64, usize>,
    ac3_frame_duration_histogram: BTreeMap<i64, usize>,
    truehd_trimmed_duration_histogram: BTreeMap<i64, usize>,
    ac3_trimmed_duration_histogram: BTreeMap<i64, usize>,
    item_captures: Vec<PlaylistDiagnosticItemCapture>,
    mpls_trim_counts: Vec<MplsTrimCounts>,
    mpls_trimming_writer: Option<BufWriter<fs::File>>,
    last_truehd_match_frame: Option<StreamFrame>,
    last_ac3_match_frame: Option<StreamFrame>,
    frame_matching_boundaries: Vec<FrameMatchingBoundaryDiagnostic>,
    pcm_truehd_queue: BoundaryFrameQueue,
    pcm_ac3_queue: BoundaryFrameQueue,
    output_timing_truehd_queue: BoundaryFrameQueue,
    pcm_truehd_exclusions: MatcherExclusionAccumulator,
    pcm_ac3_exclusions: MatcherExclusionAccumulator,
    output_timing_truehd_exclusions: MatcherExclusionAccumulator,
    output_timing_truehd_summary: DecoderDuplicateSummary,
    output_timing_truehd_dropped_aus: Vec<DecoderDuplicateAuDiagnostic>,
    output_timing_truehd_retained_for_safety_aus: Vec<DecoderDuplicateAuDiagnostic>,
    decisions: Vec<FrameSelectionDecision>,
    truehd_decision_count: usize,
    ac3_decision_count: usize,
    truehd_recent_filtered_items: Vec<VecDeque<(usize, u64, usize)>>,
    include_truehd_internal_timing: bool,
    truehd_internal_timing_spool: Option<tempfile::NamedTempFile>,
    truehd_internal_timing_writer: Option<BufWriter<fs::File>>,
    truehd_internal_timing_capture: Option<crate::truehd_internal_timing::TrueHdInternalTimingCapture>,
    truehd_internal_item_ranges: Vec<Option<(u64, u64)>>,
    truehd_internal_spool_offset: u64,
    audio_timing_writer: Option<BufWriter<fs::File>>,
    boundary_captures: Vec<BoundaryCaptureRawCapture>,
    parser_signatures_enabled: bool,
}

impl PlaylistDiagnosticCapture {
    fn new(
        items: &[DiscPlayItemReport],
        audio_timing_writer: Option<BufWriter<fs::File>>,
        include_truehd_internal_timing: bool,
        truehd_internal_timing_spool: Option<tempfile::NamedTempFile>,
        boundary_capture_outgoing: &[usize],
        parser_signatures_enabled: bool,
    ) -> Result<Self> {
        let mut source_ranges = Vec::with_capacity(items.len());
        let mut playlist_bases = Vec::with_capacity(items.len());
        let mut source_offset = 0u64;
        let mut playlist_base = 0i128;
        for item in items {
            let source_len = fs::metadata(&item.stream_path)
                .with_context(|| format!("reading source length for {}", item.stream_path))?
                .len();
            let source_end = source_offset.checked_add(source_len)
                .context("playlist source byte range overflow")?;
            source_ranges.push((source_offset, source_end));
            source_offset = source_end;
            playlist_bases.push(playlist_base);
            playlist_base = playlist_base.checked_add(
                i128::from(item.out_time_45khz - item.in_time_45khz)
                    * 2 * i128::from(PTS_SUBTICKS_PER_TICK)
            ).context("playlist diagnostic PTS base overflow")?;
        }

        let truehd_internal_timing_writer = truehd_internal_timing_spool.as_ref()
            .map(|spool| spool.reopen().map(BufWriter::new))
            .transpose()
            .context("opening TrueHD internal-timing metadata scratch file")?;
        let compact_internal_timing_capture = include_truehd_internal_timing
            && truehd_internal_timing_spool.is_none();
        let pusi_prefix = items.iter().map(|item| PusiPrefixPlayItemDiagnostic {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            pid: item.matched_truehd_pids.first().copied().unwrap_or_default(),
            leading_unanchored_bytes: 0,
            leading_unanchored_packets: 0,
            pes_started_in_previous_play_item_payload_bytes: 0,
            pes_started_in_previous_play_item_payload_packets: 0,
            elementary_start: None,
            elementary_end: None,
            truehd_access_units_overlapping_prefix: 0,
            prefix_bytes_before_first_truehd_au: None,
            first_truehd_au_source_offset: None,
            last_truehd_au_source_offset: None,
        }).collect();
        let count = items.len();
        Ok(Self {
            items: items.to_vec(),
            source_ranges,
            playlist_bases,
            elementary_bases: vec![None; count],
            active_pes_anchors: vec![None; count],
            truehd_anchor_ids: vec![None; count],
            truehd_anchor_frame_indices: vec![None; count],
            ac3_anchor_ids: vec![None; count],
            ac3_anchor_frame_indices: vec![None; count],
            pusi_prefix,
            pusi_global_ranges: vec![(None, None); count],
            active_pes_start_items: HashMap::new(),
            truehd_frame_provenance: FrameProvenanceSummary::default(),
            ac3_frame_provenance: FrameProvenanceSummary::default(),
            truehd_frame_duration_histogram: BTreeMap::new(),
            ac3_frame_duration_histogram: BTreeMap::new(),
            truehd_trimmed_duration_histogram: BTreeMap::new(),
            ac3_trimmed_duration_histogram: BTreeMap::new(),
            item_captures: (0..count).map(|_| PlaylistDiagnosticItemCapture::default()).collect(),
            mpls_trim_counts: vec![MplsTrimCounts::default(); count],
            mpls_trimming_writer: None,
            last_truehd_match_frame: None,
            last_ac3_match_frame: None,
            frame_matching_boundaries: Vec::new(),
            pcm_truehd_queue: BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::Pcm),
            pcm_ac3_queue: BoundaryFrameQueue::new_with_strategy(StreamCodec::Ac3, FrameMatchingStrategy::Pcm),
            output_timing_truehd_queue: BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::OutputTiming),
            pcm_truehd_exclusions: MatcherExclusionAccumulator::new(),
            pcm_ac3_exclusions: MatcherExclusionAccumulator::new(),
            output_timing_truehd_exclusions: MatcherExclusionAccumulator::new(),
            output_timing_truehd_summary: DecoderDuplicateSummary::default(),
            output_timing_truehd_dropped_aus: Vec::new(),
            output_timing_truehd_retained_for_safety_aus: Vec::new(),
            decisions: Vec::new(),
            truehd_decision_count: 0,
            ac3_decision_count: 0,
            truehd_recent_filtered_items: (0..count).map(|_| VecDeque::new()).collect(),
            include_truehd_internal_timing,
            truehd_internal_timing_spool,
            truehd_internal_timing_writer,
            truehd_internal_timing_capture: compact_internal_timing_capture.then(||
                crate::truehd_internal_timing::TrueHdInternalTimingCapture::new(count)),
            truehd_internal_item_ranges: vec![None; count],
            truehd_internal_spool_offset: 0,
            audio_timing_writer,
            boundary_captures: boundary_capture_outgoing.iter()
                .map(|&outgoing| BoundaryCaptureRawCapture::new(outgoing, outgoing + 1, count))
                .collect(),
            parser_signatures_enabled,
        })
    }

    fn ensure_boundary_capture_memory_limit(&self) -> Result<()> {
        let total = self.boundary_captures.iter().try_fold(0usize, |total, capture| {
            total.checked_add(capture.outgoing.bytes.len())
                .and_then(|value| value.checked_add(capture.incoming.bytes.len()))
                .and_then(|value| value.checked_add(capture.playlist_start.bytes.len()))
                .and_then(|value| value.checked_add(capture.playlist_end.bytes.len()))
                .and_then(|value| capture.outgoing_ac3_tail.iter().try_fold(value, |sum, pending|
                    sum.checked_add(pending.frame.compressed_bytes.len())))
                .and_then(|value| capture.playlist_end_tail.iter().try_fold(value, |sum, pending|
                    sum.checked_add(pending.frame.compressed_bytes.len())))
                .context("aggregate boundary capture byte count overflow")
        })?;
        ensure!(total <= MAX_BOUNDARY_CAPTURE_TOTAL_BYTES,
            "requested boundary captures exceeded the aggregate {} MiB in-memory safety limit; no partial archive set was written",
            MAX_BOUNDARY_CAPTURE_TOTAL_BYTES / (1024 * 1024));
        Ok(())
    }

    fn item_for_packet(&self, packet_offset: u64) -> Option<usize> {
        let index = self.source_ranges.partition_point(|(_, end)| *end <= packet_offset);
        self.source_ranges.get(index)
            .filter(|(start, end)| packet_offset >= *start && packet_offset < *end)
            .map(|_| index)
    }

    fn observe_payload(&mut self, packet_offset: u64, elementary_offset: u64) {
        if let Some(index) = self.item_for_packet(packet_offset) {
            self.elementary_bases[index].get_or_insert(elementary_offset);
        }
    }

    fn observe_pes_event(&mut self, event: crate::PesEvent<'_>) -> Result<()> {
        match event {
            crate::PesEvent::Start { index, source, .. } => {
                if let Some(item_index) = self.item_for_packet(source.packet_byte_offset) {
                    self.active_pes_start_items.insert(index, item_index);
                }
            }
            crate::PesEvent::Payload {
                index, pts_90khz, pts_unwrapped_90khz, pes_payload_start,
                elementary_offset, bytes, source,
            } => {
                self.observe_payload(source.packet_byte_offset, elementary_offset);
                if let Some(item_index) = self.item_for_packet(source.packet_byte_offset) {
                    self.active_pes_anchors[item_index] = Some(crate::PesFrameAnchor {
                        index,
                        elementary_start: pes_payload_start,
                        pts_90khz,
                        pts_unwrapped_90khz,
                    });
                    if self.active_pes_start_items.get(&index)
                        .is_some_and(|start_item| *start_item != item_index)
                    {
                        let row = &mut self.pusi_prefix[item_index];
                        row.pes_started_in_previous_play_item_payload_bytes =
                            row.pes_started_in_previous_play_item_payload_bytes.saturating_add(bytes.len());
                        row.pes_started_in_previous_play_item_payload_packets =
                            row.pes_started_in_previous_play_item_payload_packets.saturating_add(1);
                    }
                }
            }
            crate::PesEvent::End { index, .. } => {
                self.active_pes_start_items.remove(&index);
            }
            crate::PesEvent::UnanchoredPayload {
                elementary_offset, bytes, source, leading,
            } => {
                self.observe_payload(source.packet_byte_offset, elementary_offset);
                if leading {
                    if let Some(index) = self.item_for_packet(source.packet_byte_offset) {
                        let row = &mut self.pusi_prefix[index];
                        let range = &mut self.pusi_global_ranges[index];
                        row.leading_unanchored_bytes = row.leading_unanchored_bytes.saturating_add(bytes.len());
                        row.leading_unanchored_packets = row.leading_unanchored_packets.saturating_add(1);
                        range.0.get_or_insert(elementary_offset);
                        range.1 = Some(elementary_offset.saturating_add(bytes.len() as u64));
                    }
                }
            }
        }
        Ok(())
    }

    fn local_offset(&mut self, frame: &StreamFrame) -> Result<(usize, usize)> {
        let index = frame.play_item_index.checked_sub(1)
            .context("diagnostic frame has a non-one-based PlayItem index")?;
        let item = self.items.get(index).context("diagnostic frame references unknown PlayItem")?;
        ensure!(item.index == frame.play_item_index, "diagnostic frame PlayItem identity mismatch");
        let base = *self.elementary_bases[index].get_or_insert(frame.provenance.elementary_start);
        let local = frame.provenance.elementary_start.checked_sub(base)
            .context("frame starts before its PlayItem elementary-stream base")?;
        Ok((index, usize::try_from(local).context("PlayItem-local elementary offset exceeds usize")?))
    }

    fn local_pts(&self, item_index: usize, frame: &StreamFrame) -> Result<i64> {
        let playlist_pts = frame.pts_90khz_subticks
            .context("observed diagnostic frame has no mapped playlist PTS")?;
        let in_pts = i128::from(self.items[item_index].in_time_45khz)
            * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        i64::try_from(i128::from(playlist_pts) - self.playlist_bases[item_index] + in_pts)
            .context("PlayItem-local diagnostic PTS exceeds signed 64-bit range")
    }

    fn anchor_fields(&mut self, item_index: usize, frame_index: usize, frame: &StreamFrame)
        -> (Option<String>, Option<usize>, Option<u64>, Option<i64>, Option<i64>)
    {
        let initial_prefix_anchor = frame.provenance.initial_timestamp_prefix_anchor.clone()
            .filter(|anchor| anchor.pts_unwrapped_90khz.is_some());
        let active = initial_prefix_anchor.clone()
            .or_else(|| self.active_pes_anchors[item_index].clone()
                .filter(|anchor| anchor.elementary_start <= frame.provenance.elementary_start));
        let is_truehd = frame.codec == StreamCodec::TrueHd;
        let (last_id, last_frame) = if is_truehd {
            (&mut self.truehd_anchor_ids[item_index], &mut self.truehd_anchor_frame_indices[item_index])
        } else {
            (&mut self.ac3_anchor_ids[item_index], &mut self.ac3_anchor_frame_indices[item_index])
        };
        if let Some(anchor) = active.as_ref() {
            if *last_id != Some(anchor.index) {
                *last_id = Some(anchor.index);
                *last_frame = Some(frame_index);
            }
        }
        let anchor = active;
        let provenance = if initial_prefix_anchor.is_some() {
            Some("initial_timestamp_prefix".to_owned())
        } else if frame.provenance.exact_pes_start_anchor().is_some() {
            Some("pes_payload_start".to_owned())
        } else if anchor.is_some() {
            Some("forward_propagated_from_anchor".to_owned())
        } else if frame.pts_90khz_subticks.is_some() {
            Some("forward_propagated_from_playlist_state".to_owned())
        } else {
            None
        };
        let local_anchor = anchor.as_ref().and_then(|value|
            self.elementary_bases[item_index]
                .and_then(|base| value.elementary_start.checked_sub(base))
        );
        let delta = (*last_frame).map(|anchor_index|
            frame_index.saturating_sub(anchor_index) as i64
        );
        (
            provenance,
            anchor.as_ref().map(|value| value.index as usize),
            local_anchor,
            anchor.as_ref().and_then(|value| value.pts_unwrapped_90khz),
            delta,
        )
    }

    fn pcm_truehd(pcm: &crate::PcmFrame) -> Result<Vec<[i32; 16]>> {
        ensure!(pcm.channel_count > 0 && pcm.channel_count <= 16,
            "TrueHD diagnostic PCM channel count is outside 1..=16");
        ensure!(pcm.samples.len() % pcm.channel_count == 0,
            "TrueHD diagnostic PCM is not sample aligned");
        let mut samples = Vec::with_capacity(pcm.samples.len() / pcm.channel_count);
        for values in pcm.samples.chunks_exact(pcm.channel_count) {
            let mut sample = [0i32; 16];
            for (channel, value) in values.iter().enumerate() {
                ensure!(value.is_finite() && value.fract() == 0.0
                    && *value >= i32::MIN as f64 && *value <= i32::MAX as f64,
                    "TrueHD observer PCM value cannot be represented losslessly as i32");
                sample[channel] = *value as i32;
            }
            samples.push(sample);
        }
        Ok(samples)
    }

    fn pcm_local_stats(samples: &[[i32; 16]], channels: usize) -> (Option<i64>, Option<u64>, usize) {
        let mut peak = 0i64;
        let mut sum_squares = 0u64;
        let mut count = 0usize;
        for pair in samples.windows(2) {
            for channel in 0..channels.min(16) {
                let delta = i64::from(pair[1][channel]) - i64::from(pair[0][channel]);
                peak = peak.max(delta.saturating_abs());
                let square = (delta as i128 * delta as i128).min(i128::from(u64::MAX)) as u64;
                sum_squares = sum_squares.saturating_add(square);
                count += 1;
            }
        }
        if count == 0 { (None, None, 0) } else { (Some(peak), Some(sum_squares), count) }
    }

    fn truehd_pcm_summary(
        frame: &StreamFrame,
    ) -> Result<(
        Option<[i32; 16]>, Option<[i32; 16]>,
        Option<i64>, Option<u64>, usize, Option<i64>, Option<u64>, usize, Option<usize>
    )> {
        let Some(pcm) = frame.pcm.as_ref() else {
            return Ok((None, None, None, None, 0, None, None, 0, None));
        };
        ensure!(pcm.channel_count > 0 && pcm.channel_count <= 16
            && pcm.samples.len() % pcm.channel_count == 0,
            "TrueHD observer PCM shape is invalid");
        let sample_count = pcm.samples.len() / pcm.channel_count;
        let convert = |values: &[f64]| -> Result<[i32; 16]> {
            let mut sample = [0i32; 16];
            for (channel, value) in values.iter().enumerate() {
                ensure!(value.is_finite() && value.fract() == 0.0
                    && *value >= i32::MIN as f64 && *value <= i32::MAX as f64,
                    "TrueHD observer PCM value cannot be represented losslessly as i32");
                sample[channel] = *value as i32;
            }
            Ok(sample)
        };
        let first = if sample_count > 0 {
            Some(convert(&pcm.samples[..pcm.channel_count])?)
        } else { None };
        let last = if sample_count > 0 {
            let start = (sample_count - 1) * pcm.channel_count;
            Some(convert(&pcm.samples[start..start + pcm.channel_count])?)
        } else { None };
        let stats = |start_sample: usize, end_sample: usize| -> Result<(Option<i64>, Option<u64>, usize)> {
            if end_sample.saturating_sub(start_sample) < 2 { return Ok((None, None, 0)); }
            let mut peak = 0i64;
            let mut sum_squares = 0u64;
            let mut count = 0usize;
            let mut previous = convert(&pcm.samples[start_sample * pcm.channel_count
                ..(start_sample + 1) * pcm.channel_count])?;
            for sample_index in start_sample + 1..end_sample {
                let next = convert(&pcm.samples[sample_index * pcm.channel_count
                    ..(sample_index + 1) * pcm.channel_count])?;
                for channel in 0..pcm.channel_count {
                    let delta = i64::from(next[channel]) - i64::from(previous[channel]);
                    peak = peak.max(delta.saturating_abs());
                    let square = (delta as i128 * delta as i128).min(i128::from(u64::MAX)) as u64;
                    sum_squares = sum_squares.saturating_add(square);
                    count += 1;
                }
                previous = next;
            }
            Ok((Some(peak), Some(sum_squares), count))
        };
        let head = stats(0, sample_count.min(16))?;
        let tail = stats(sample_count.saturating_sub(16), sample_count)?;
        Ok((first, last, head.0, head.1, head.2, tail.0, tail.1, tail.2, Some(pcm.channel_count)))
    }

    fn truehd_edge(frame: &StreamFrame, source_offset: u64) -> Result<TrueHdPcmFrameEdge> {
        let samples = frame.pcm.as_ref().map(Self::pcm_truehd).transpose()?;
        let channel_count = frame.pcm.as_ref().map(|pcm| pcm.channel_count);
        let sample_rate_hz = frame.pcm.as_ref().map(|pcm| pcm.sample_rate_hz);
        let first_sample = samples.as_ref().and_then(|values| values.first().copied());
        let last_sample = samples.as_ref().and_then(|values| values.last().copied());
        let (head_peak, head_sum, head_count) = samples.as_ref().map(|values| {
            Self::pcm_local_stats(&values[..values.len().min(16)], channel_count.unwrap_or(0))
        }).unwrap_or((None, None, 0));
        let (tail_peak, tail_sum, tail_count) = samples.as_ref().map(|values| {
            let start = values.len().saturating_sub(16);
            Self::pcm_local_stats(&values[start..], channel_count.unwrap_or(0))
        }).unwrap_or((None, None, 0));
        Ok(TrueHdPcmFrameEdge {
            source_offset,
            sample_rate_hz,
            channel_count,
            first_sample,
            last_sample,
            head_local_peak_abs_delta: head_peak,
            head_local_sum_squares: head_sum,
            head_local_delta_count: head_count,
            tail_local_peak_abs_delta: tail_peak,
            tail_local_sum_squares: tail_sum,
            tail_local_delta_count: tail_count,
            pcm_samples: samples,
        })
    }

    fn ac3_edge(frame: &StreamFrame, source_offset: u64) -> Ac3PcmFrameEdge {
        let (sample_rate_hz, channel_count, pcm_channels) = if let Some(pcm) = frame.pcm.as_ref() {
            let mut channels = vec![Vec::with_capacity(pcm.samples.len() / pcm.channel_count); pcm.channel_count];
            for sample in pcm.samples.chunks_exact(pcm.channel_count) {
                for (channel, value) in sample.iter().enumerate() {
                    channels[channel].push(*value as f32);
                }
            }
            (pcm.sample_rate_hz, pcm.channel_count, channels)
        } else {
            (frame.ac3_header.map(|header| header.sample_rate_hz).unwrap_or(0), 0, Vec::new())
        };
        Ac3PcmFrameEdge {
            source_offset,
            sample_rate_hz,
            channel_count,
            frame_complete: frame.ac3_frame_complete.unwrap_or(false),
            crc1_valid: frame.ac3_crc1_valid,
            crc2_valid: frame.ac3_crc2_valid,
            pcm_channels,
            decode_error: frame.pcm_decode_error.clone(),
        }
    }

    fn observe_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        match frame.codec {
            StreamCodec::TrueHd => record_frame_provenance(&mut self.truehd_frame_provenance, frame.compressed_bytes.len(), &frame.provenance)?,
            StreamCodec::Ac3 => record_frame_provenance(&mut self.ac3_frame_provenance, frame.compressed_bytes.len(), &frame.provenance)?,
        }
        let (item_index, local_offset) = self.local_offset(frame)?;
        if let Some(duration) = frame.duration_90khz_subticks.filter(|duration| *duration > 0) {
            let histogram = match frame.codec {
                StreamCodec::TrueHd => &mut self.truehd_frame_duration_histogram,
                StreamCodec::Ac3 => &mut self.ac3_frame_duration_histogram,
            };
            let count = histogram.entry(duration).or_insert(0);
            *count = count.saturating_add(1);
        }
        let frame_index = match frame.codec {
            StreamCodec::TrueHd => self.item_captures[item_index].truehd_all_frames,
            StreamCodec::Ac3 => self.item_captures[item_index].ac3_all_frames,
        };
        let (pts_provenance, anchor_pes_index, anchor_offset, anchor_unwrapped, anchor_delta) =
            self.anchor_fields(item_index, frame_index, frame);

        let prefix_range = self.pusi_global_ranges[item_index];
        let local_pts = self.local_pts(item_index, frame)?;
        for capture in &mut self.boundary_captures {
            capture.observe_outgoing_context(
                frame, frame_index, local_offset, local_pts,
                self.items[item_index].in_time_45khz, self.items[item_index].out_time_45khz,
            )?;
            capture.observe_incoming_context(
                frame, frame_index, local_offset, local_pts,
                self.items[item_index].in_time_45khz, self.items[item_index].out_time_45khz,
            )?;
            capture.observe_playlist_edge_context(
                frame, frame_index, local_offset, local_pts,
                self.items[item_index].in_time_45khz, self.items[item_index].out_time_45khz,
            )?;
        }
        self.ensure_boundary_capture_memory_limit()?;
        if frame.codec == StreamCodec::TrueHd {
            let pcm = frame.pcm.as_ref();
            let containing = frame.provenance.pes_anchors.first();
            if let Some(filtered_offset) = frame.truehd_filtered_offset {
                let recent = &mut self.truehd_recent_filtered_items[item_index];
                if recent.len() == 2 { recent.pop_front(); }
                recent.push_back((filtered_offset, local_offset as u64, frame.compressed_bytes.len()));
            }
            if self.include_truehd_internal_timing {
                // Internal-clock reports do not use the PES/PTS provenance or
                // PCM-edge summary fields carried by TrueHdRange. Keep the
                // spool lean in full-report mode and avoid building it at all
                // in compact mode.
                let range = crate::audio_split::TrueHdRange {
                    offset: local_offset,
                    length: frame.compressed_bytes.len(),
                    major_sync: frame.major_sync.unwrap_or(false),
                    input_timing_16: frame.truehd_input_timing_16,
                    restart_output_timings: frame.truehd_restart_output_timings.clone(),
                    parser_branch_advance_samples: frame.parser_branch_advance_samples,
                    parser_branch_valid: frame.parser_branch_valid,
                    parser_branch_failed_conditions: frame.parser_branch_failed_conditions.clone(),
                    decoded_samples: frame.pcm.as_ref().map(|value| value.samples.len() / value.channel_count),
                    sample_rate_hz: frame.pcm.as_ref().map(|value| value.sample_rate_hz),
                    ..crate::audio_split::TrueHdRange::default()
                };
                if let Some(writer) = self.truehd_internal_timing_writer.as_mut() {
                    let record_len = write_truehd_internal_timing_spool_record(writer, &range)?;
                    let start = self.truehd_internal_spool_offset;
                    let end = start.checked_add(record_len as u64)
                        .context("TrueHD internal-timing scratch offset overflow")?;
                    if let Some((_, item_end)) = &mut self.truehd_internal_item_ranges[item_index] {
                        *item_end = end;
                    } else {
                        self.truehd_internal_item_ranges[item_index] = Some((start, end));
                    }
                    self.truehd_internal_spool_offset = end;
                } else if let Some(capture) = self.truehd_internal_timing_capture.as_mut() {
                    capture.observe(
                        &self.items[item_index],
                        self.item_captures[item_index].truehd_all_frames,
                        range,
                        local_pts,
                    )?;
                } else {
                    anyhow::bail!("TrueHD internal-timing capture is unavailable");
                }
            }
            self.item_captures[item_index].truehd_all_frames += 1;

            if let (Some(prefix_start), Some(prefix_end)) = prefix_range {
                let frame_start = frame.provenance.elementary_start;
                let frame_end = frame.provenance.elementary_end;
                if frame_start < prefix_end && frame_end > prefix_start {
                    let row = &mut self.pusi_prefix[item_index];
                    row.truehd_access_units_overlapping_prefix =
                        row.truehd_access_units_overlapping_prefix.saturating_add(1);
                    row.last_truehd_au_source_offset = Some(local_offset);
                }
            }
            if self.pusi_prefix[item_index].first_truehd_au_source_offset.is_none() {
                self.pusi_prefix[item_index].first_truehd_au_source_offset = Some(local_offset);
                if let Some((Some(prefix_start), _)) = self.pusi_global_ranges.get(item_index).copied() {
                    let base = self.elementary_bases[item_index].unwrap_or(prefix_start);
                    let local_prefix_start = prefix_start.saturating_sub(base);
                    self.pusi_prefix[item_index].prefix_bytes_before_first_truehd_au =
                        Some(local_offset.saturating_sub(local_prefix_start as usize));
                }
            }
        } else {
            self.item_captures[item_index].ac3_all_frames += 1;
        }
        Ok(())
    }

    fn observe_trimmed_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        self.observe_strategy_queues(frame)?;
        self.observe_matcher_boundary(frame)?;
        let (item_index, local_offset) = self.local_offset(frame)?;
        let frame_index = self.item_captures[item_index]
            .next_trimmed_frame_index(frame.codec);
        let duration = frame.duration_90khz_subticks
            .context("trimmed frame has no duration")?;
        ensure!(duration > 0, "trimmed frame has a non-positive duration");
        let all_frame_index = match frame.codec {
            StreamCodec::TrueHd => self.item_captures[item_index].truehd_all_frames,
            StreamCodec::Ac3 => self.item_captures[item_index].ac3_all_frames,
        };
        let (pts_provenance, anchor_pes_index, anchor_offset, anchor_unwrapped, anchor_delta) =
            self.anchor_fields(item_index, all_frame_index, frame);
        let local_pts = self.local_pts(item_index, frame)?;
        let duration = frame.duration_90khz_subticks
            .context("trimmed diagnostic frame has no decoded/header-derived duration")?;
        ensure!(duration > 0, "trimmed diagnostic frame has a non-positive duration");
        let trimmed_histogram = match frame.codec {
            StreamCodec::TrueHd => &mut self.truehd_trimmed_duration_histogram,
            StreamCodec::Ac3 => &mut self.ac3_trimmed_duration_histogram,
        };
        let trimmed_duration_count = trimmed_histogram.entry(duration).or_insert(0);
        *trimmed_duration_count = trimmed_duration_count.saturating_add(1);
        let containing = frame.provenance.pes_anchors.first();

        match frame.codec {
            StreamCodec::TrueHd => {
                let timeline_frame = crate::audio_split::TrueHdTimelineFrame {

                        offset: local_offset,
                        length: frame.compressed_bytes.len(),
                        major_sync: frame.major_sync.unwrap_or(false),
                        containing_pes_pts_90khz: containing.and_then(|value| value.pts_90khz),
                        containing_pes_unwrapped_pts_90khz: containing.and_then(|value| value.pts_unwrapped_90khz),
                        pts_90khz_subticks: Some(local_pts),
                        duration_90khz_subticks: Some(duration),
                        pts_provenance: pts_provenance.clone(),
                        pts_anchor_pes_index: anchor_pes_index,
                        pts_anchor_elementary_offset: anchor_offset,
                        pts_anchor_unwrapped_90khz: anchor_unwrapped,
                        pts_anchor_frame_delta: anchor_delta,
                    };
                retain_first_last_two(&mut self.item_captures[item_index].truehd_timeline_edges, frame_index, timeline_frame);
                let edge = Self::truehd_edge(frame, local_offset as u64)?;
                let capture = &mut self.item_captures[item_index];
                if frame_index < 2 { capture.truehd_pcm_first.push(edge.clone()); }
                if capture.truehd_pcm_last.len() == 2 { capture.truehd_pcm_last.pop_front(); }
                capture.truehd_pcm_last.push_back(edge);
            }
            StreamCodec::Ac3 => {
                let header = frame.ac3_header.context("AC-3 observer frame has no parsed header")?;
                let timeline_frame = crate::audio_split::Ac3Candidate {

                    offset: local_offset,
                    header,
                    complete: frame.ac3_frame_complete.unwrap_or(false),
                    crc1_valid: frame.ac3_crc1_valid,
                    crc2_valid: frame.ac3_crc2_valid,
                    containing_pes_pts_90khz: containing.and_then(|value| value.pts_90khz),
                    containing_pes_unwrapped_pts_90khz: containing.and_then(|value| value.pts_unwrapped_90khz),
                    pts_90khz_subticks: Some(local_pts),
                    duration_90khz_subticks: Some(duration),
                };
                retain_first_last_two(&mut self.item_captures[item_index].ac3_candidates, frame_index, timeline_frame);
                let edge = Self::ac3_edge(frame, local_offset as u64);
                let capture = &mut self.item_captures[item_index];
                if frame_index < 2 { capture.ac3_pcm_first.push(edge.clone()); }
                if capture.ac3_pcm_last.len() == 2 { capture.ac3_pcm_last.pop_front(); }
                capture.ac3_pcm_last.push_back(edge);
            }
        }
        self.write_timing_row(
            frame, item_index, frame_index, local_offset, local_pts, duration,
            containing, pts_provenance.as_deref(), anchor_pes_index,
            anchor_offset, anchor_unwrapped, anchor_delta,
        )?;
        Ok(())
    }

    fn write_timing_row(
        &mut self,
        frame: &StreamFrame,
        item_index: usize,
        frame_index: usize,
        local_offset: usize,
        local_pts: i64,
        duration: i64,
        containing: Option<&crate::PesFrameAnchor>,
        pts_provenance: Option<&str>,
        anchor_pes_index: Option<usize>,
        anchor_offset: Option<u64>,
        anchor_unwrapped: Option<i64>,
        anchor_delta: Option<i64>,
    ) -> Result<()> {
        let Some(writer) = self.audio_timing_writer.as_mut() else {
            // Per-AU timing rows are only needed for the opt-in full audio CSV.
            return Ok(());
        };
        let codec = match frame.codec { StreamCodec::TrueHd => "TrueHD", StreamCodec::Ac3 => "AC-3" };
        let item = &self.items[item_index];
        let value = serde_json::json!({
            "codec": codec,
            "play_item_index": item.index,
            "clip_id": item.clip_id,
            "mpls_in_time_45khz": item.in_time_45khz,
            "mpls_out_time_45khz": item.out_time_45khz,
            "access_unit_index": frame_index,
            "source_elementary_offset": local_offset,
            "global_source_offset": frame.source_offset,
            "byte_length": frame.compressed_bytes.len(),
            "pts_90khz_subticks": local_pts,
            "duration_90khz_subticks": duration,
            "containing_pes_pts_90khz": containing.and_then(|anchor| anchor.pts_90khz),
            "containing_pes_unwrapped_pts_90khz": containing.and_then(|anchor| anchor.pts_unwrapped_90khz),
            "pts_provenance": pts_provenance,
            "pts_anchor_pes_index": anchor_pes_index,
            "pts_anchor_elementary_offset": anchor_offset,
            "pts_anchor_unwrapped_90khz": anchor_unwrapped,
            "pts_anchor_frame_delta": anchor_delta,
            "physical_source_spans": frame.provenance.physical_sources,
            "major_sync": frame.major_sync,
            "truehd_decoder_duplicate": frame.truehd_decoder_duplicate,
            "truehd_input_timing_16": frame.truehd_input_timing_16,
            "truehd_restart_output_timings": frame.truehd_restart_output_timings,
            "truehd_effective_output_timing_16": frame.truehd_effective_output_timing_16
        });
        serde_json::to_writer(&mut *writer, &value)?;
        writer.write_all(b"\n")?;
        Ok(())
    }

    fn observe_strategy_queues(&mut self, frame: &StreamFrame) -> Result<()> {
        let mut compact = frame.clone();
        compact.compressed_bytes.clear();
        match frame.codec {
            StreamCodec::TrueHd => {
                let pcm_decisions = self.pcm_truehd_queue.push(compact.clone(), |_| Ok(()))?;
                for decision in &pcm_decisions { self.pcm_truehd_exclusions.observe(decision); }
                let decoder_decisions = self.output_timing_truehd_queue.push(compact, |_| Ok(()))?;
                for decision in &decoder_decisions { self.observe_decoder_duplicate_decision(decision); }
            }
            StreamCodec::Ac3 => {
                let decisions = self.pcm_ac3_queue.push(compact, |_| Ok(()))?;
                for decision in &decisions { self.pcm_ac3_exclusions.observe(decision); }
            }
        }
        Ok(())
    }

    fn observe_decoder_duplicate_decision(&mut self, decision: &FrameSelectionDecision) {
        let summary = &mut self.output_timing_truehd_summary;
        summary.aus_examined = summary.aus_examined.saturating_add(1);
        match decision.truehd_decoder_duplicate {
            Some(true) => {
                summary.decoder_flag_true = summary.decoder_flag_true.saturating_add(1);
                if decision.disposition == FrameDisposition::Dropped {
                    summary.excluded_after_safety_checks = summary.excluded_after_safety_checks.saturating_add(1);
                    self.output_timing_truehd_exclusions.observe(decision);
                    self.output_timing_truehd_dropped_aus.push(DecoderDuplicateAuDiagnostic {
                        play_item_index: decision.play_item_index,
                        clip_id: decision.clip_id.clone(),
                        source_offset: decision.source_offset,
                        elementary_start: decision.elementary_start,
                        elementary_end: decision.elementary_end,
                        physical_sources: decision.physical_sources.clone(),
                        duration_90khz_subticks: decision.duration_90khz_subticks,
                        decoder_duplicate: decision.truehd_decoder_duplicate,
                        major_sync: decision.major_sync,
                        input_timing_16: decision.truehd_input_timing_16,
                        restart_output_timings: decision.truehd_restart_output_timings.clone(),
                        effective_output_timing_16: decision.truehd_effective_output_timing_16,
                        disposition: "dropped".to_owned(),
                        reason: decision.reason.to_owned(),
                    });
                } else {
                    summary.retained_for_safety_checks = summary.retained_for_safety_checks.saturating_add(1);
                    self.output_timing_truehd_retained_for_safety_aus.push(DecoderDuplicateAuDiagnostic {
                        play_item_index: decision.play_item_index,
                        clip_id: decision.clip_id.clone(),
                        source_offset: decision.source_offset,
                        elementary_start: decision.elementary_start,
                        elementary_end: decision.elementary_end,
                        physical_sources: decision.physical_sources.clone(),
                        duration_90khz_subticks: decision.duration_90khz_subticks,
                        decoder_duplicate: decision.truehd_decoder_duplicate,
                        major_sync: decision.major_sync,
                        input_timing_16: decision.truehd_input_timing_16,
                        restart_output_timings: decision.truehd_restart_output_timings.clone(),
                        effective_output_timing_16: decision.truehd_effective_output_timing_16,
                        disposition: "kept".to_owned(),
                        reason: decision.reason.to_owned(),
                    });
                }
            }
            Some(false) => summary.retained_flag_false = summary.retained_flag_false.saturating_add(1),
            None => summary.retained_flag_unavailable = summary.retained_flag_unavailable.saturating_add(1),
        }
    }

    fn observe_matcher_boundary(&mut self, frame: &StreamFrame) -> Result<()> {
        let previous = match frame.codec {
            StreamCodec::TrueHd => self.last_truehd_match_frame.take(),
            StreamCodec::Ac3 => self.last_ac3_match_frame.take(),
        };
        let mut compact = frame.clone();
        compact.compressed_bytes.clear();
        if let Some(previous) = previous {
            if frame.play_item_index != previous.play_item_index {
                ensure!(frame.play_item_index > previous.play_item_index,
                    "diagnostic frame-matching observer moved backwards from PlayItem {} to {}",
                    previous.play_item_index, frame.play_item_index);
                let pcm = evaluate_matcher_boundary(&previous, &compact)?;
                let parser_signature = if frame.codec == StreamCodec::TrueHd && self.parser_signatures_enabled {
                    let outgoing = previous.truehd_parser_fingerprint.as_ref()
                        .map(|fingerprint| fingerprint.clone().into_signature());
                    let incoming = compact.truehd_parser_fingerprint.as_ref()
                        .map(|fingerprint| fingerprint.clone().into_signature());
                    Some(ParserSignatureBoundaryComparison {
                        status: "unavailable".to_owned(),
                        outgoing_source_offset: previous.source_offset,
                        incoming_source_offset: compact.source_offset,
                        incoming_decoder_duplicate: compact.truehd_decoder_duplicate,
                        incoming_selected_for_drop: None,
                        incoming_selection_reason: None,
                        outgoing_effective_output_timing_16: previous.truehd_effective_output_timing_16,
                        incoming_effective_output_timing_16: compact.truehd_effective_output_timing_16,
                        timing_pair_matches: None,
                        canonical_residual_matches: outgoing.as_ref().zip(incoming.as_ref()).map(|(a,b)| a.canonical_residual_sha256 == b.canonical_residual_sha256),
                        bypassed_lsb_matches: outgoing.as_ref().zip(incoming.as_ref()).map(|(a,b)| a.bypassed_lsb_sha256 == b.bypassed_lsb_sha256),
                        restart_configuration_matches: outgoing.as_ref().zip(incoming.as_ref()).map(|(a,b)| a.restart_configuration_sha256 == b.restart_configuration_sha256),
                        block_layout_matches: outgoing.as_ref().zip(incoming.as_ref()).map(|(a,b)| a.block_layout_sha256 == b.block_layout_sha256),
                        decoded_pcm_matches: outgoing.as_ref().zip(incoming.as_ref()).map(|(a,b)| a.decoded_pcm_sha256 == b.decoded_pcm_sha256),
                        outgoing, incoming,
                    })
                } else {
                    None
                };
                self.frame_matching_boundaries.push(FrameMatchingBoundaryDiagnostic {
                    codec: if frame.codec == StreamCodec::TrueHd { "truehd" } else { "ac3" }.to_owned(),
                    outgoing_play_item_index: previous.play_item_index,
                    incoming_play_item_index: compact.play_item_index,
                    pcm,
                    parser_signature,
                });
            }
        }
        match frame.codec {
            StreamCodec::TrueHd => self.last_truehd_match_frame = Some(compact),
            StreamCodec::Ac3 => self.last_ac3_match_frame = Some(compact),
        }
        Ok(())
    }

    fn duration_total(&self, codec: StreamCodec, trimmed: bool) -> Option<i64> {
        let (histogram, expected_count) = match (codec, trimmed) {
            (StreamCodec::TrueHd, false) => (&self.truehd_frame_duration_histogram,
                self.item_captures.iter().map(|item| item.truehd_all_frames).sum::<usize>()),
            (StreamCodec::Ac3, false) => (&self.ac3_frame_duration_histogram,
                self.item_captures.iter().map(|item| item.ac3_all_frames).sum::<usize>()),
            (StreamCodec::TrueHd, true) => (&self.truehd_trimmed_duration_histogram,
                self.item_captures.iter().map(|item| item.truehd_trimmed_frames).sum::<usize>()),
            (StreamCodec::Ac3, true) => (&self.ac3_trimmed_duration_histogram,
                self.item_captures.iter().map(|item| item.ac3_trimmed_frames).sum::<usize>()),
        };
        sum_frame_durations(histogram, expected_count)
    }

    fn frame_matching_diagnostics(&self) -> FrameMatchingDiagnostics {
        let mut report = FrameMatchingDiagnostics {
            boundaries: self.frame_matching_boundaries.clone(),
            pcm_truehd_exclusions: self.pcm_truehd_exclusions.report(),
            pcm_ac3_exclusions: self.pcm_ac3_exclusions.report(),
            output_timing_truehd_exclusions: self.output_timing_truehd_exclusions.report(),
            output_timing_truehd: self.output_timing_truehd_summary.clone(),
            output_timing_truehd_dropped_aus: self.output_timing_truehd_dropped_aus.clone(),
            output_timing_truehd_retained_for_safety_aus: self.output_timing_truehd_retained_for_safety_aus.clone(),
            truehd_parser_signatures_enabled: self.parser_signatures_enabled,
            ..FrameMatchingDiagnostics::default()
        };
        for boundary in &mut report.boundaries {
            let Some(signature) = boundary.parser_signature.as_mut() else {
                continue;
            };
            let dropped = report.output_timing_truehd_dropped_aus.iter().find(|au| {
                au.play_item_index == boundary.incoming_play_item_index
                    && au.source_offset == signature.incoming_source_offset
            });
            let retained = report.output_timing_truehd_retained_for_safety_aus.iter().find(|au| {
                au.play_item_index == boundary.incoming_play_item_index
                    && au.source_offset == signature.incoming_source_offset
            });
            signature.incoming_selected_for_drop = if dropped.is_some() {
                Some(true)
            } else if retained.is_some() {
                Some(false)
            } else {
                None
            };
            signature.incoming_selection_reason = dropped.map(|au| au.reason.clone())
                .or_else(|| retained.map(|au| au.reason.clone()));
            signature.timing_pair_matches = signature.outgoing_effective_output_timing_16
                .zip(signature.incoming_effective_output_timing_16)
                .map(|(outgoing, incoming)| outgoing == incoming);
            signature.status = match (
                signature.incoming_decoder_duplicate,
                signature.incoming_selected_for_drop,
                signature.timing_pair_matches,
                &signature.outgoing,
                &signature.incoming,
            ) {
                (Some(false), _, _, _, _) => "incoming_not_decoder_duplicate",
                (Some(true), Some(false), _, _, _) => "incoming_not_selected_for_drop",
                (Some(true), Some(true), Some(false), _, _) => "output_timing_pair_mismatch",
                (Some(true), Some(true), None, _, _) => "output_timing_pair_unavailable",
                (Some(true), Some(true), Some(true), Some(outgoing), Some(incoming))
                    if outgoing.digest == incoming.digest => "match",
                (Some(true), Some(true), Some(true), Some(_), Some(_)) => "mismatch",
                _ => "unavailable",
            }.to_owned();
        }
        for boundary in &report.boundaries {
            let summary = if boundary.codec == "truehd" {
                &mut report.pcm_truehd
            } else {
                &mut report.pcm_ac3
            };
            accumulate_matcher_summary(summary, &boundary.pcm);
        }
        report
    }

    fn observe_mpls_trimmed_out(
        &mut self,
        frame: &StreamFrame,
        reason: crate::stream_playlist::MplsTrimReason,
    ) -> Result<()> {
        let (item_index, local_offset) = self.local_offset(frame)?;
        let local_pts = self.local_pts(item_index, frame)?;
        self.mpls_trim_counts[item_index].record(frame.codec, reason);
        let reason_text = match reason {
            crate::stream_playlist::MplsTrimReason::BeforeIn => "before_in",
            crate::stream_playlist::MplsTrimReason::AfterOut => "after_out",
        };
        if let Some(writer) = self.mpls_trimming_writer.as_mut() {
            let stream = match frame.codec { StreamCodec::TrueHd => "TRUEHD", StreamCodec::Ac3 => "AC3" };
            let duration = frame.duration_90khz_subticks.map(|value| value.to_string()).unwrap_or_default();
            let spans = format!("{:?}", frame.provenance.physical_sources);
            writeln!(writer, "FRAME,{},{},{},{},{},{},{},{},{},{},{},{},,,,",
                stream, frame.play_item_index, csv_field(&frame.clip_id), reason_text,
                local_pts, duration, self.items[item_index].in_time_45khz,
                self.items[item_index].out_time_45khz, csv_field(&self.items[item_index].stream_path),
                frame.provenance.elementary_start, frame.provenance.elementary_end,
                csv_field(&spans))
                .context("writing discarded audio frame to MPLS trimming CSV")?;
        }
        let _ = local_offset;
        Ok(())
    }

    fn observe_decision(&mut self, decision: &FrameSelectionDecision) -> Result<()> {
        match decision.codec {
            StreamCodec::TrueHd => self.truehd_decision_count = self.truehd_decision_count.saturating_add(1),
            StreamCodec::Ac3 => self.ac3_decision_count = self.ac3_decision_count.saturating_add(1),
        }
        if decision.disposition == FrameDisposition::Dropped {
            self.decisions.push(decision.clone());
        }
        // Kept frames are the normal case and do not need provenance rows.
        // Branch timing/PCM reports already retain a bounded window around joins.
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(decision) = self.pcm_truehd_queue.finish(|_| Ok(()))? {
            self.pcm_truehd_exclusions.observe(&decision);
        }
        if let Some(decision) = self.pcm_ac3_queue.finish(|_| Ok(()))? {
            self.pcm_ac3_exclusions.observe(&decision);
        }
        if let Some(decision) = self.output_timing_truehd_queue.finish(|_| Ok(()))? {
            self.observe_decoder_duplicate_decision(&decision);
        }
        let trimmed_truehd_count = self.item_captures.iter()
            .map(|capture| capture.truehd_trimmed_frames)
            .sum::<usize>();
        ensure!(self.output_timing_truehd_summary.aus_examined == trimmed_truehd_count,
            "decoder duplicate selector examined {} TrueHD AUs but the trimmed observer counted {}",
            self.output_timing_truehd_summary.aus_examined, trimmed_truehd_count);
        let writer_truehd_dropped = self.decisions.iter()
            .filter(|decision| decision.codec == StreamCodec::TrueHd).count();
        let writer_ac3_dropped = self.decisions.iter()
            .filter(|decision| decision.codec == StreamCodec::Ac3).count();
        ensure!(writer_truehd_dropped == self.pcm_truehd_exclusions.excluded_frame_count,
            "PCM TrueHD diagnostic selector excluded {} AUs but the shared writer excluded {}",
            self.pcm_truehd_exclusions.excluded_frame_count, writer_truehd_dropped);
        ensure!(writer_ac3_dropped == self.pcm_ac3_exclusions.excluded_frame_count,
            "PCM AC-3 diagnostic selector excluded {} frames but the shared writer excluded {}",
            self.pcm_ac3_exclusions.excluded_frame_count, writer_ac3_dropped);
        ensure!(self.output_timing_truehd_summary.excluded_after_safety_checks
            == self.output_timing_truehd_exclusions.excluded_frame_count,
            "decoder duplicate selector exclusion count does not match its output estimate accumulator");
        ensure!(self.output_timing_truehd_summary.decoder_flag_true
            == self.output_timing_truehd_summary.excluded_after_safety_checks
                + self.output_timing_truehd_summary.retained_for_safety_checks,
            "TrueHD decoder-flag-true AUs are not fully accounted for");
        ensure!(self.output_timing_truehd_summary.aus_examined
            == self.output_timing_truehd_summary.decoder_flag_true
                + self.output_timing_truehd_summary.retained_flag_false
                + self.output_timing_truehd_summary.retained_flag_unavailable,
            "TrueHD decoder duplicate summary does not account for every examined AU");
        ensure!(
            self.truehd_frame_provenance.frame_payload_bytes == self.truehd_frame_provenance.source_span_bytes,
            "TrueHD frame provenance accounted {} payload bytes but {} source-span bytes",
            self.truehd_frame_provenance.frame_payload_bytes,
            self.truehd_frame_provenance.source_span_bytes
        );
        ensure!(
            self.ac3_frame_provenance.frame_payload_bytes == self.ac3_frame_provenance.source_span_bytes,
            "AC-3 frame provenance accounted {} payload bytes but {} source-span bytes",
            self.ac3_frame_provenance.frame_payload_bytes,
            self.ac3_frame_provenance.source_span_bytes
        );
        ensure!(
            self.truehd_frame_provenance.frames_without_physical_source_spans == 0
                && self.ac3_frame_provenance.frames_without_physical_source_spans == 0,
            "playlist frame provenance is missing physical source spans"
        );
        for index in 0..self.items.len() {
            ensure!(
                self.item_captures[index].truehd_trimmed_frames.min(4) == self.item_captures[index].truehd_timeline_edges.len(),
                "TrueHD trimmed-frame observer count does not match its diagnostic timeline"
            );
            ensure!(
                self.item_captures[index].ac3_trimmed_frames.min(4) == self.item_captures[index].ac3_candidates.len(),
                "AC-3 trimmed-frame observer count does not match its diagnostic timeline"
            );
            let base = self.elementary_bases[index].unwrap_or(0);
            let (prefix_start, prefix_end) = self.pusi_global_ranges[index];
            if let Some(start) = prefix_start {
                self.pusi_prefix[index].elementary_start = Some(start.saturating_sub(base));
            }
            if let Some(end) = prefix_end {
                self.pusi_prefix[index].elementary_end = Some(end.saturating_sub(base));
            }
            let mut truehd_edges = std::mem::take(&mut self.item_captures[index].truehd_pcm_first);
            for edge in self.item_captures[index].truehd_pcm_last.drain(..) {
                if !truehd_edges.iter().any(|existing| existing.source_offset == edge.source_offset) {
                    truehd_edges.push(edge);
                }
            }
            truehd_edges.sort_by_key(|edge| edge.source_offset);
            self.item_captures[index].truehd_pcm_first = truehd_edges;

            let mut ac3_edges = std::mem::take(&mut self.item_captures[index].ac3_pcm_first);
            for edge in self.item_captures[index].ac3_pcm_last.drain(..) {
                if !ac3_edges.iter().any(|existing| existing.source_offset == edge.source_offset) {
                    ac3_edges.push(edge);
                }
            }
            ac3_edges.sort_by_key(|edge| edge.source_offset);
            self.item_captures[index].ac3_pcm_first = ac3_edges;
        }
        if let Some(writer) = self.mpls_trimming_writer.as_mut() {
            for (index, item) in self.items.iter().enumerate() {
                for (codec, stream, input, retained) in [
                    (
                        StreamCodec::TrueHd,
                        "TRUEHD",
                        self.item_captures[index].truehd_all_frames,
                        self.item_captures[index].truehd_trimmed_frames,
                    ),
                    (
                        StreamCodec::Ac3,
                        "AC3",
                        self.item_captures[index].ac3_all_frames,
                        self.item_captures[index].ac3_trimmed_frames,
                    ),
                ] {
                    let [before, after] = self.mpls_trim_counts[index].for_codec(codec);
                    ensure!(input == before + after + retained,
                        "{} PlayItem {} MPLS trim accounting mismatch: input={input}, before_in={before}, after_out={after}, retained={retained}", stream, item.index);
                    writeln!(writer, "SUMMARY,{},{},{},all_frames,,,,,,,,,{},{},{},{}",
                        stream, item.index, csv_field(&item.clip_id), before, after, retained, input)
                        .context("writing audio MPLS trimming summary")?;
                }
            }
            writer.flush().context("flushing audio MPLS trimming CSV")?;
        }
        if let Some(writer) = self.audio_timing_writer.as_mut() {
            writer.flush().context("flushing streamed audio timing rows")?;
        }
        if let Some(writer) = self.truehd_internal_timing_writer.as_mut() {
            writer.flush().context("flushing streamed TrueHD internal-timing metadata")?;
        }
        Ok(())
    }

    fn take_truehd_internal_timing_capture(
        &mut self,
    ) -> (Option<tempfile::NamedTempFile>, Vec<(u64, u64)>, Vec<Vec<crate::truehd_internal_timing::TrueHdInternalAuTiming>>) {
        self.truehd_internal_timing_writer.take();
        let ranges = self.truehd_internal_item_ranges.iter()
            .map(|range| (*range).unwrap_or((0, 0)))
            .collect();
        let edge_records = self.truehd_internal_timing_capture.take()
            .map(|capture| capture.into_edge_records()).unwrap_or_default();
        (self.truehd_internal_timing_spool.take(), ranges, edge_records)
    }
}

fn evaluate_matcher_boundary(
    outgoing: &StreamFrame,
    incoming: &StreamFrame,
) -> Result<Vec<MatcherFrameDecision>> {
    let mut queue = BoundaryFrameQueue::new_with_strategy(outgoing.codec, FrameMatchingStrategy::Pcm);
    queue.push(outgoing.clone(), |_| Ok(()))?;
    let mut decisions = queue.push(incoming.clone(), |_| Ok(()))?;
    if decisions.len() == 1 {
        decisions.push(queue.finish(|_| Ok(()))?
            .context("boundary matcher did not retain its incoming frame")?);
    }
    Ok(decisions.into_iter().map(|decision| {
        let source = if decision.source_offset == outgoing.source_offset
            && decision.play_item_index == outgoing.play_item_index { outgoing } else { incoming };
        MatcherFrameDecision {
            play_item_index: decision.play_item_index,
            clip_id: decision.clip_id,
            source_offset: decision.source_offset,
            elementary_start: decision.elementary_start,
            elementary_end: decision.elementary_end,
            physical_sources: decision.physical_sources,
            duration_90khz_subticks: decision.duration_90khz_subticks,
            disposition: match decision.disposition {
                FrameDisposition::Kept => "kept".to_owned(),
                FrameDisposition::Dropped => "dropped".to_owned(),
            },
            reason: decision.reason.to_owned(),
            major_sync: decision.major_sync,
            truehd_decoder_duplicate: decision.truehd_decoder_duplicate,
            truehd_input_timing_16: decision.truehd_input_timing_16,
            truehd_restart_output_timings: decision.truehd_restart_output_timings,
            effective_output_timing_16: decision.truehd_effective_output_timing_16,
            effective_output_timing_source: if source.truehd_effective_output_timing_16.is_none() {
                None
            } else if !source.truehd_restart_output_timings.is_empty() {
                Some("explicit_restart_header".to_owned())
            } else if source.major_sync == Some(false) {
                Some("inferred_from_preceding_major_sync".to_owned())
            } else { None },
            pcm_available: outgoing.pcm.is_some() && incoming.pcm.is_some(),
        }
    }).collect())
}

fn accumulate_matcher_summary(summary: &mut FrameMatcherSummary, decisions: &[MatcherFrameDecision]) {
    if decisions.len() < 2 { return; }
    summary.boundary_comparisons = summary.boundary_comparisons.saturating_add(1);
    let reason = decisions[0].reason.as_str();
    if decisions.iter().any(|d| d.disposition == "dropped")
        || reason.contains("major_sync_or_unknown")
    {
        summary.duplicate_candidates = summary.duplicate_candidates.saturating_add(1);
    }
    if !decisions.iter().any(|decision| decision.disposition == "dropped")
        && !reason.contains("major_sync_or_unknown")
    {
        summary.no_duplicate_identified = summary.no_duplicate_identified.saturating_add(1);
    }
    if reason.contains("sync_safety") || reason.contains("major_sync_or_unknown") {
        summary.retained_for_sync_safety = summary.retained_for_sync_safety.saturating_add(1);
    }
    for (index, decision) in decisions.iter().enumerate() {
        if decision.disposition == "dropped" {
            if index == 0 { summary.removed_outgoing_frames = summary.removed_outgoing_frames.saturating_add(1); }
            else { summary.removed_incoming_frames = summary.removed_incoming_frames.saturating_add(1); }
        } else if index == 0 {
            summary.retained_outgoing_frames = summary.retained_outgoing_frames.saturating_add(1);
        } else {
            summary.retained_incoming_frames = summary.retained_incoming_frames.saturating_add(1);
        }
    }
}

#[derive(Clone)]
struct PlaylistDiagnosticObserver(Rc<RefCell<PlaylistDiagnosticCapture>>);

impl PlaylistFrameObserver for PlaylistDiagnosticObserver {
    fn on_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        self.0.borrow_mut().observe_frame(frame)
    }

    fn on_trimmed_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        self.0.borrow_mut().observe_trimmed_frame(frame)
    }

    fn on_mpls_trimmed_out(&mut self, frame: &StreamFrame, reason: crate::stream_playlist::MplsTrimReason) -> Result<()> {
        self.0.borrow_mut().observe_mpls_trimmed_out(frame, reason)
    }

    fn on_selection_decision(&mut self, decision: &FrameSelectionDecision) -> Result<()> {
        self.0.borrow_mut().observe_decision(decision)
    }
}

#[cfg(test)]
mod playlist_diagnostic_capture_tests {
    use super::*;

    #[test]
    fn truehd_and_ac3_mpls_trim_counts_are_independent() {
        let mut counts = MplsTrimCounts::default();
        for _ in 0..738 {
            counts.record(
                StreamCodec::TrueHd,
                crate::stream_playlist::MplsTrimReason::BeforeIn,
            );
        }
        for _ in 0..18 {
            counts.record(
                StreamCodec::Ac3,
                crate::stream_playlist::MplsTrimReason::BeforeIn,
            );
        }
        counts.record(
            StreamCodec::TrueHd,
            crate::stream_playlist::MplsTrimReason::AfterOut,
        );
        counts.record(
            StreamCodec::Ac3,
            crate::stream_playlist::MplsTrimReason::AfterOut,
        );

        assert_eq!(counts.for_codec(StreamCodec::TrueHd), [738, 1]);
        assert_eq!(counts.for_codec(StreamCodec::Ac3), [18, 1]);
    }

    #[test]
    fn video_report_is_finalized_before_audio_validation_can_fail() {
        let mut video_flushed = false;
        let mut audio_validation_started = false;
        let result = finish_video_before_audio_validation(
            || {
                video_flushed = true;
                Ok(())
            },
            || {
                audio_validation_started = true;
                anyhow::bail!("simulated codec-specific accounting mismatch");
            },
        );

        assert!(result.is_err());
        assert!(video_flushed, "video finalization must happen before audio validation");
        assert!(audio_validation_started);
    }

    fn boundary_test_frame(play_item_index: usize, major_sync: bool, byte: u8) -> StreamFrame {
        StreamFrame {
            codec: StreamCodec::TrueHd,
            play_item_index,
            clip_id: format!("{play_item_index:05}"),
            connection_condition: Some(5),
            source_offset: u64::from(byte),
            pts_90khz_subticks: Some(i64::from(byte) * 100),
            duration_90khz_subticks: Some(100),
            truehd_filtered_offset: Some(usize::from(byte)),
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: Some(u16::from(byte) * 40),
            truehd_restart_output_timings: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            truehd_parser_fingerprint: None,
            ac3_header: None,
            ac3_frame_complete: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
            major_sync: Some(major_sync),
            pcm: None,
            pcm_decode_error: None,
            provenance: crate::FrameProvenance::default(),
            compressed_bytes: vec![byte],
        }
    }

    #[test]
    fn pcm_boundary_diagnostics_retain_decoder_and_raw_clock_evidence() {
        let mut outgoing = boundary_test_frame(1, false, 10);
        let mut incoming = boundary_test_frame(2, false, 20);
        let pcm = crate::PcmFrame {
            sample_rate_hz: 48_000,
            channel_count: 1,
            samples: vec![0.0, 1.0, 2.0, 3.0],
        };
        outgoing.pcm = Some(pcm.clone());
        incoming.pcm = Some(pcm);
        outgoing.truehd_decoder_duplicate = Some(false);
        incoming.truehd_decoder_duplicate = Some(true);
        outgoing.truehd_effective_output_timing_16 = Some(100);
        incoming.truehd_effective_output_timing_16 = Some(102);

        let pcm_result = evaluate_matcher_boundary(&outgoing, &incoming).unwrap();
        assert_eq!(pcm_result[0].disposition, "dropped");
        assert_eq!(pcm_result[0].reason, "dropped_outgoing_pcm_duplicate");
        assert_eq!(pcm_result[0].truehd_decoder_duplicate, Some(false));
        assert_eq!(pcm_result[1].truehd_decoder_duplicate, Some(true));
        assert_eq!(pcm_result[0].effective_output_timing_16, Some(100));
        assert_eq!(pcm_result[0].effective_output_timing_source.as_deref(), Some("inferred_from_preceding_major_sync"));

        let mut ac3_outgoing = outgoing.clone();
        let mut ac3_incoming = incoming.clone();
        ac3_outgoing.codec = StreamCodec::Ac3;
        ac3_incoming.codec = StreamCodec::Ac3;
        let ac3_result = evaluate_matcher_boundary(&ac3_outgoing, &ac3_incoming).unwrap();
        assert_eq!(ac3_result[0].disposition, "dropped");
        assert_eq!(ac3_result[0].reason, "dropped_outgoing_pcm_duplicate");
    }

    #[test]
    fn boundary_capture_keeps_truehd_restart_context_and_all_incoming_pre_in_frames() {
        let mut capture = BoundaryCaptureRawCapture::new(2, 3, 3);
        capture.observe_outgoing_context(&boundary_test_frame(2, false, 1), 0, 0, 100_000, 200, 1_000).unwrap();
        capture.observe_outgoing_context(&boundary_test_frame(2, true, 2), 1, 10, 200_000, 200, 1_000).unwrap();
        capture.observe_outgoing_context(&boundary_test_frame(2, false, 3), 2, 20, 300_000, 200, 1_000).unwrap();
        capture.observe_outgoing_context(&boundary_test_frame(2, true, 4), 3, 30, 400_000, 200, 1_000).unwrap();
        capture.observe_outgoing_context(&boundary_test_frame(2, false, 5), 4, 40, 700_000, 200, 1_000).unwrap();
        for byte in 6..=10 {
            let candidate = boundary_test_frame(3, false, byte);
            capture.observe_incoming_context(&candidate, usize::from(byte), usize::from(byte) * 10,
                i64::from(byte) * 100, 200, 1_000).unwrap();
        }
        assert!(capture.outgoing_started);
        assert_eq!(capture.outgoing.bytes, vec![4, 5]);
        assert_eq!(capture.outgoing.frames.iter().map(|f| f.frame_index).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(capture.incoming.bytes, vec![6, 7, 8, 9, 10]);
        assert_eq!(capture.incoming.frames.len(), 5);
        assert!(capture.incoming.frames.iter().all(|f| f.region == "before_or_at_in"));
    }
    #[test]
    fn boundary_capture_records_ac3_pre_in_post_out_and_tail_frames() {
        let mut capture = BoundaryCaptureRawCapture::new(1, 2, 2);
        for byte in 1..=25 {
            let mut frame = boundary_test_frame(1, false, byte);
            frame.codec = StreamCodec::Ac3;
            capture.observe_outgoing_context(&frame, usize::from(byte), usize::from(byte) * 10,
                500_000, 0, 1_000).unwrap();
        }
        let mut after_out = boundary_test_frame(1, false, 30);
        after_out.codec = StreamCodec::Ac3;
        capture.observe_outgoing_context(&after_out, 30, 300, 3_200_000, 0, 1_000).unwrap();
        capture.flush_outgoing_ac3_tail().unwrap();
        assert_eq!(capture.outgoing.frames.len(), 21);
        assert_eq!(capture.outgoing.frames[0].frame_index, 6);
        assert_eq!(capture.outgoing.frames.last().unwrap().region, "after_out");
        for byte in 1..=3 {
            let mut frame = boundary_test_frame(2, false, byte);
            frame.codec = StreamCodec::Ac3;
            capture.observe_incoming_context(&frame, usize::from(byte), usize::from(byte) * 10,
                100_000, 200, 1_000).unwrap();
        }
        assert_eq!(capture.incoming.frames.len(), 3);
        assert!(capture.incoming.frames.iter().all(|f| f.codec == "ac3"));
    }
    #[test]
    fn boundary_capture_includes_outer_playlist_in_and_out_edges() {
        let mut capture = BoundaryCaptureRawCapture::new(1, 2, 2);
        let mut first_pre_in = boundary_test_frame(1, false, 7);
        first_pre_in.codec = StreamCodec::Ac3;
        capture.observe_playlist_edge_context(&first_pre_in, 7, 70, 100, 200, 1_000).unwrap();
        let mut final_in_window = boundary_test_frame(2, false, 9);
        final_in_window.codec = StreamCodec::TrueHd;
        capture.observe_playlist_edge_context(&final_in_window, 9, 90, 3_135_950, 200, 1_000).unwrap();
        let mut final_in_window_ac3 = boundary_test_frame(2, false, 10);
        final_in_window_ac3.codec = StreamCodec::Ac3;
        capture.observe_playlist_edge_context(&final_in_window_ac3, 10, 100, 3_135_960, 200, 1_000).unwrap();
        let mut final_post_out = boundary_test_frame(2, false, 8);
        final_post_out.codec = StreamCodec::Ac3;
        capture.observe_playlist_edge_context(&final_post_out, 8, 80, 4_000_000, 200, 1_000).unwrap();
        assert_eq!(capture.playlist_start.bytes, vec![7]);
        assert_eq!(capture.playlist_end.bytes, vec![9, 10, 8]);
        assert_eq!(capture.playlist_start.frames[0].region, "playlist_start_before_or_at_in");
        assert_eq!(capture.playlist_end.frames[0].region, "playlist_end_out_tail_context");
        assert_eq!(capture.playlist_end.frames[1].region, "playlist_end_out_tail_context");
        assert_eq!(capture.playlist_end.frames[2].region, "playlist_end_after_out");
        assert_eq!(capture.playlist_end.frames[0].codec, "truehd");
        assert_eq!(capture.playlist_end.frames[1].codec, "ac3");
        let tail = &capture.playlist_end.frames[0];
        let out_pts = i128::from(tail.out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        assert!(i128::from(tail.local_pts_90khz_subticks)
            + i128::from(tail.duration_90khz_subticks.unwrap()) > out_pts,
            "the final in-window capture must include a frame whose interval crosses OUT");
    }

    #[test]
    fn boundary_capture_without_truehd_major_sync_still_reports_no_restart_context() {
        let mut capture = BoundaryCaptureRawCapture::new(1, 2, 2);
        capture.observe_outgoing_context(&boundary_test_frame(1, false, 1), 0, 0, 0, 0, 1_000).unwrap();
        assert!(!capture.outgoing_started);
        assert!(capture.outgoing.frames.is_empty());
        assert!(capture.outgoing.bytes.is_empty());
    }

    #[test]
    fn frame_provenance_counts_playitem_and_physical_file_crossings_separately() {
        let make_span = |elementary_start, elementary_end, segment_index, play_item_index, source_byte_start| {
            crate::PhysicalSourceSpan {
                elementary_start,
                elementary_end,
                segment_index,
                path: format!("clip-{segment_index}.m2ts"),
                play_item_index: Some(play_item_index),
                clip_id: Some(format!("{play_item_index:05}")),
                source_byte_start,
                source_byte_end: source_byte_start + (elementary_end - elementary_start),
            }
        };
        let mut summary = FrameProvenanceSummary::default();
        let across_playitems = crate::FrameProvenance {
            elementary_start: 0,
            elementary_end: 12,
            physical_sources: vec![
                make_span(0, 5, 0, 1, 100),
                make_span(5, 12, 1, 2, 200),
            ],
            ..crate::FrameProvenance::default()
        };
        record_frame_provenance(&mut summary, 12, &across_playitems).unwrap();
        assert_eq!(summary.frames_observed, 1);
        assert_eq!(summary.frames_with_complete_physical_coverage, 1);
        assert_eq!(summary.frames_crossing_play_item_boundaries, 1);
        assert_eq!(summary.frames_crossing_physical_m2ts_boundaries, 1);
        assert_eq!(summary.frame_payload_bytes, 12);
        assert_eq!(summary.source_span_bytes, 12);
        assert_eq!(summary.physical_source_span_count, 2);

        let same_item_across_files = crate::FrameProvenance {
            elementary_start: 12,
            elementary_end: 20,
            physical_sources: vec![
                make_span(12, 16, 3, 2, 300),
                make_span(16, 20, 4, 2, 400),
            ],
            ..crate::FrameProvenance::default()
        };
        record_frame_provenance(&mut summary, 8, &same_item_across_files).unwrap();
        assert_eq!(summary.frames_crossing_play_item_boundaries, 1);
        assert_eq!(summary.frames_crossing_physical_m2ts_boundaries, 2);
        assert_eq!(summary.frame_payload_bytes, 20);
        assert_eq!(summary.source_span_bytes, 20);
    }

    #[test]
    fn frame_provenance_rejects_missing_or_duplicated_source_bytes() {
        let mut summary = FrameProvenanceSummary::default();
        let provenance = crate::FrameProvenance {
            elementary_start: 0,
            elementary_end: 8,
            physical_sources: vec![crate::PhysicalSourceSpan {
                elementary_start: 0,
                elementary_end: 7,
                segment_index: 0,
                path: "clip.m2ts".into(),
                play_item_index: Some(1),
                clip_id: Some("00001".into()),
                source_byte_start: 100,
                source_byte_end: 107,
            }],
            ..crate::FrameProvenance::default()
        };
        assert!(record_frame_provenance(&mut summary, 8, &provenance).is_err());

        // Equal aggregate length is not sufficient: overlapping and missing
        // elementary ranges must not be allowed to cancel each other out.
        let gap_and_overlap = crate::FrameProvenance {
            elementary_start: 0,
            elementary_end: 8,
            physical_sources: vec![
                crate::PhysicalSourceSpan {
                    elementary_start: 0, elementary_end: 4,
                    segment_index: 0, path: "clip.m2ts".into(),
                    play_item_index: Some(1), clip_id: Some("00001".into()),
                    source_byte_start: 100, source_byte_end: 104,
                },
                crate::PhysicalSourceSpan {
                    elementary_start: 3, elementary_end: 6,
                    segment_index: 0, path: "clip.m2ts".into(),
                    play_item_index: Some(1), clip_id: Some("00001".into()),
                    source_byte_start: 104, source_byte_end: 107,
                },
                crate::PhysicalSourceSpan {
                    elementary_start: 7, elementary_end: 8,
                    segment_index: 0, path: "clip.m2ts".into(),
                    play_item_index: Some(1), clip_id: Some("00001".into()),
                    source_byte_start: 107, source_byte_end: 108,
                },
            ],
            ..crate::FrameProvenance::default()
        };
        assert!(record_frame_provenance(&mut summary, 8, &gap_and_overlap).is_err());
    }

    fn diagnostic_item(index: usize, stream_path: &std::path::Path) -> DiscPlayItemReport {
        DiscPlayItemReport {
            index,
            clip_id: format!("{index:05}"),
            in_time_45khz: 0,
            out_time_45khz: 45_000,
            connection_condition: if index == 1 { 0 } else { 5 },
            stream_path: stream_path.display().to_string(),
            stream_exists: true,
            stream_bytes: Some(188),
            clpi_path: String::new(),
            clpi_exists: false,
            clpi_bytes: None,
            clpi_program_count: None,
            playlist_truehd_pids: vec![0x1100],
            clpi_truehd_pids: vec![0x1100],
            matched_truehd_pids: vec![0x1100],
            playlist_primary_video_pids: Vec::new(),
            playlist_primary_video_coding_types: Vec::new(),
            atc_start_spn: None,
            stc_start_spn: None,
            stc_end_spn: None,
            stc_presentation_range_45khz: None,
            ep_map_pids: Vec::new(),
            ep_map_streams: Vec::new(),
            truehd_ep_lookups: Vec::new(),
            ep_map_error: None,
            clpi_error: None,
        }
    }

    #[test]
    fn pes_payload_continuation_is_distinguished_from_unanchored_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("00001.m2ts");
        let second_path = directory.path().join("00002.m2ts");
        std::fs::write(&first_path, vec![0u8; 188]).unwrap();
        std::fs::write(&second_path, vec![0u8; 188]).unwrap();
        let items = vec![
            diagnostic_item(1, &first_path),
            diagnostic_item(2, &second_path),
        ];
        let mut capture = PlaylistDiagnosticCapture::new(&items, None, false, None, &[], false).unwrap();
        let source = |packet_index, packet_byte_offset| crate::PesSourcePosition {
            packet_index,
            packet_byte_offset,
            payload_offset_in_packet: 4,
            packet_size: 188,
        };

        capture.observe_pes_event(crate::PesEvent::Start {
            index: 7,
            pts_90khz: Some(90_000),
            pts_unwrapped_90khz: Some(90_000),
            elementary_offset: 0,
            source: source(0, 0),
        }).unwrap();
        capture.observe_pes_event(crate::PesEvent::Payload {
            index: 7,
            pts_90khz: Some(90_000),
            pts_unwrapped_90khz: Some(90_000),
            pes_payload_start: 0,
            elementary_offset: 0,
            bytes: &[1, 2, 3, 4, 5],
            source: source(1, 188),
        }).unwrap();
        capture.observe_pes_event(crate::PesEvent::End {
            index: 7,
            elementary_end: 5,
        }).unwrap();

        assert_eq!(capture.pusi_prefix[0].leading_unanchored_bytes, 0);
        assert_eq!(capture.pusi_prefix[1].leading_unanchored_bytes, 0);
        assert_eq!(capture.pusi_prefix[1].pes_started_in_previous_play_item_payload_bytes, 5);
        assert_eq!(capture.pusi_prefix[1].pes_started_in_previous_play_item_payload_packets, 1);
    }

    #[test]
    fn first_two_pcm_edge_indices_start_after_any_untrimmed_candidates() {
        let mut capture = PlaylistDiagnosticItemCapture::default();

        // These represent candidates observed before the MPLS IN point. They
        // must not advance either codec's post-trim PCM edge window.
        capture.truehd_all_frames = 9;
        capture.ac3_all_frames = 7;

        let truehd = [
            capture.next_trimmed_frame_index(StreamCodec::TrueHd),
            capture.next_trimmed_frame_index(StreamCodec::TrueHd),
            capture.next_trimmed_frame_index(StreamCodec::TrueHd),
        ];
        let ac3 = [
            capture.next_trimmed_frame_index(StreamCodec::Ac3),
            capture.next_trimmed_frame_index(StreamCodec::Ac3),
            capture.next_trimmed_frame_index(StreamCodec::Ac3),
        ];

        assert_eq!(truehd, [0, 1, 2]);
        assert_eq!(ac3, [0, 1, 2]);
        assert!(truehd[..2].iter().all(|index| *index < 2));
        assert!(ac3[..2].iter().all(|index| *index < 2));
        assert_eq!(capture.truehd_all_frames, 9);
        assert_eq!(capture.ac3_all_frames, 7);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodecDecodeCheck {
    pub status: String,
    pub decoder: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineContinuityCheck {
    pub frame_count: usize,
    pub gap_count: usize,
    pub overlap_count: usize,
    pub pts_order_regression_count: usize,
    pub largest_gap_subticks: i64,
    pub largest_overlap_subticks: i64,
    pub status: String,
}

/// Per-access-unit timing details used to make a single seamless-branch decision auditable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchBoundaryFrameDiagnostic {
    pub frame_index: usize,
    pub source_offset: u64,
    pub byte_len: usize,
    pub pts_90khz_subticks: i64,
    pub duration_90khz_subticks: i64,
    pub selected_for_output: bool,
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    pub pts_provenance: Option<String>,
    pub pts_anchor_pes_index: Option<usize>,
    pub pts_anchor_elementary_offset: Option<u64>,
    pub pts_anchor_unwrapped_90khz: Option<i64>,
    pub pts_anchor_frame_delta: Option<i64>,
}

/// Exact inputs and arithmetic for one TrueHD PlayItem connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdBranchTimingDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub connection_condition: u8,
    pub outgoing_out_time_45khz: u64,
    pub incoming_in_time_45khz: u64,
    pub outgoing_previous: BranchBoundaryFrameDiagnostic,
    pub outgoing_last: BranchBoundaryFrameDiagnostic,
    pub incoming_first: BranchBoundaryFrameDiagnostic,
    pub incoming_next: BranchBoundaryFrameDiagnostic,
    /// Raw outgoing boundary offset: A_m = OUT_TIME - PTS[m].
    /// This is not the outgoing excess duration.
    pub a_m_90khz_subticks: Option<i64>,
    /// Raw incoming boundary offset: B_n = PTS[n] - IN_TIME.
    pub b_n_90khz_subticks: Option<i64>,
    /// Complementary outgoing duration contribution: duration[m] - A_m.
    pub outgoing_excess_90khz_subticks: Option<i64>,
    /// Incoming duration contribution, equal to B_n when the incoming AU is considered.
    pub incoming_excess_90khz_subticks: Option<i64>,
    pub total_excess_before_90khz_subticks: i64,
    pub total_excess_after_90khz_subticks: i64,
    pub decision: String,
}


/// AC-3 boundary timing uses the same raw MPLS offsets as the TrueHD report,
/// but is independently derived from the AC-3 frame timeline and selection plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ac3BranchTimingDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub connection_condition: u8,
    pub outgoing_out_time_45khz: u64,
    pub incoming_in_time_45khz: u64,
    pub outgoing_previous: BranchBoundaryFrameDiagnostic,
    pub outgoing_last: BranchBoundaryFrameDiagnostic,
    pub incoming_first: BranchBoundaryFrameDiagnostic,
    pub incoming_next: BranchBoundaryFrameDiagnostic,
    pub a_m_90khz_subticks: Option<i64>,
    pub b_n_90khz_subticks: Option<i64>,
    pub outgoing_excess_90khz_subticks: Option<i64>,
    pub incoming_excess_90khz_subticks: Option<i64>,
    pub total_excess_before_90khz_subticks: i64,
    pub total_excess_after_90khz_subticks: i64,
    pub decision: String,
}

/// Compact decoded PCM edge retained for the actual selected splice comparison.
#[derive(Debug, Clone)]
struct TrueHdPcmFrameEdge {
    source_offset: u64,
    sample_rate_hz: Option<u32>,
    channel_count: Option<usize>,
    first_sample: Option<[i32; 16]>,
    last_sample: Option<[i32; 16]>,
    head_local_peak_abs_delta: Option<i64>,
    head_local_sum_squares: Option<u64>,
    head_local_delta_count: usize,
    tail_local_peak_abs_delta: Option<i64>,
    tail_local_sum_squares: Option<u64>,
    tail_local_delta_count: usize,
    pcm_samples: Option<Vec<[i32; 16]>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdPcmAuDiagnostic {
    pub frame_index: usize,
    pub source_offset: u64,
    pub byte_len: u64,
    pub pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: i64,
    pub sample_rate_hz: Option<u32>,
    pub channel_count: Option<usize>,
    pub decoded_sample_count: Option<usize>,
    pub selected_for_output: bool,
    /// Sample-major decoded matrix data in decoder channel order; not speaker-remapped.
    pub pcm_samples: Option<Vec<[i32; 16]>>,
}

/// Waveform comparison at the exact pair of AUs selected by the branch plan.
/// Per-AU summaries are compact; only the selected splice's per-channel deltas are emitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdPcmBoundaryDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub outgoing_selected_frame_index: Option<usize>,
    pub incoming_selected_frame_index: Option<usize>,
    pub outgoing_playlist_pts_90khz_subticks: Option<i64>,
    pub incoming_playlist_pts_90khz_subticks: Option<i64>,
    pub sample_rate_hz: Option<u32>,
    pub channel_count: Option<usize>,
    pub sample_window_per_side: usize,
    pub outgoing_last_sample_matrix: Option<[i32; 16]>,
    pub incoming_first_sample_matrix: Option<[i32; 16]>,
    pub per_matrix_channel_seam_delta: Vec<i64>,
    pub seam_peak_abs_delta: Option<i64>,
    pub seam_rms_delta: Option<f64>,
    pub local_peak_abs_delta: Option<i64>,
    pub local_rms_delta: Option<f64>,
    pub seam_to_local_rms_ratio: Option<f64>,
    /// Last two timeline AUs of the outgoing PlayItem, whether selected or dropped.
    pub outgoing_last_two_aus: Vec<TrueHdPcmAuDiagnostic>,
    /// First two timeline AUs of the incoming PlayItem, whether selected or dropped.
    pub incoming_first_two_aus: Vec<TrueHdPcmAuDiagnostic>,
    pub status: String,
}

/// These PTS values are anchored only where a TrueHD AU starts exactly at a PES
/// payload boundary (or the recognized initial timestamp prefix), then propagated
/// by decoded AU duration. A PES PTS that merely contains an AU is not treated as
/// an exact AU PTS. See each PlayItem split report for the PES anchor provenance.

/// Check the selected codec frames on the playlist presentation timeline.
///
/// PES PTS values are clip-local and may legitimately repeat at every PlayItem.
/// Map each frame through its PlayItem IN point and cumulative MPLS duration before
/// comparing intervals; comparing raw clip PTS across PlayItems creates false overlaps.
fn check_timeline_continuity(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<TimelineContinuityCheck> {
    ensure!(timelines.len() == plan.play_items.len(), "timeline/selection counts differ");
    let mut frames: Vec<(i64, i64)> = Vec::new();
    for (item_index, (timeline, selection)) in timelines.iter().zip(&plan.play_items).enumerate() {
        for &index in &selection.selected_frame_indices {
            if let Some(frame) = timeline.frames.get(index) {
                frames.push((
                    crate::mkv_timecodes::playlist_pts(timelines, item_index, index)?,
                    frame.duration_90khz_subticks,
                ));
            }
        }
    }
    frames.sort_by_key(|frame| frame.0);
    let (mut gaps, mut overlaps, mut largest_gap, mut largest_overlap) = (0usize, 0usize, 0i64, 0i64);
    for pair in frames.windows(2) {
        let end = pair[0].0.saturating_add(pair[0].1);
        let delta = pair[1].0.saturating_sub(end);
        if delta > 0 { gaps += 1; largest_gap = largest_gap.max(delta); }
        if delta < 0 { overlaps += 1; largest_overlap = largest_overlap.max(delta.saturating_abs()); }
    }
    Ok(TimelineContinuityCheck {
        frame_count: frames.len(), gap_count: gaps, overlap_count: overlaps,
        pts_order_regression_count: 0,
        largest_gap_subticks: largest_gap, largest_overlap_subticks: largest_overlap,
        status: if gaps == 0 && overlaps == 0 { "passed".into() } else { "warning".into() },
    })
}

/// Decode every complete AC-3 syncframe using the in-process pure-Rust decoder.
///
/// This is deliberately a full sequential decode rather than a header/CRC-only
/// check. One decoder instance is retained across frames so overlap state is
/// carried correctly through the assembled elementary stream.
fn decode_ac3_natively(path: &Path) -> CodecDecodeCheck {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) => return CodecDecodeCheck {
            status: "failed".into(),
            decoder: Some("filmcraft-ac3 (native Rust)".into()),
            detail: Some(format!("Could not open AC-3 output: {err}")),
        },
    };
    let mut reader = BufReader::new(file);
    let mut decoder = filmcraft_ac3::Decoder::new();
    let mut frame_count = 0usize;
    let mut decoded_samples_per_channel = 0usize;
    let mut byte_offset = 0u64;

    loop {
        // Read just enough to parse syncinfo. Continue a short read rather than
        // treating a legal short filesystem read as end-of-stream.
        let mut header_bytes = [0u8; 7];
        let first_read = match reader.read(&mut header_bytes) {
            Ok(count) => count,
            Err(err) => return CodecDecodeCheck {
                status: "failed".into(),
                decoder: Some("filmcraft-ac3 (native Rust)".into()),
                detail: Some(format!("Could not read AC-3 output at byte offset {byte_offset}: {err}")),
            },
        };
        if first_read == 0 {
            break;
        }
        if first_read < header_bytes.len() {
            if let Err(err) = reader.read_exact(&mut header_bytes[first_read..]) {
                return CodecDecodeCheck {
                    status: "failed".into(),
                    decoder: Some("filmcraft-ac3 (native Rust)".into()),
                    detail: Some(format!(
                        "Truncated AC-3 syncframe header at byte offset {byte_offset}: {err}"
                    )),
                };
            }
        }

        let header = match crate::audio_split::parse_ac3_header(&header_bytes) {
            Ok(header) => header,
            Err(err) => return CodecDecodeCheck {
                status: "failed".into(),
                decoder: Some("filmcraft-ac3 (native Rust)".into()),
                detail: Some(format!("Invalid AC-3 syncframe at byte offset {byte_offset}: {err:#}")),
            },
        };
        let mut frame = vec![0u8; header.frame_size_bytes];
        frame[..header_bytes.len()].copy_from_slice(&header_bytes);
        if let Err(err) = reader.read_exact(&mut frame[header_bytes.len()..]) {
            return CodecDecodeCheck {
                status: "failed".into(),
                decoder: Some("filmcraft-ac3 (native Rust)".into()),
                detail: Some(format!(
                    "Truncated AC-3 syncframe at byte offset {byte_offset}: expected {} bytes: {err}",
                    header.frame_size_bytes
                )),
            };
        }

        if let Err(err) = decoder.decode(&frame) {
            return CodecDecodeCheck {
                status: "failed".into(),
                decoder: Some("filmcraft-ac3 (native Rust)".into()),
                detail: Some(format!("AC-3 decode failed at byte offset {byte_offset}: {err}")),
            };
        }
        frame_count += 1;
        decoded_samples_per_channel =
            decoded_samples_per_channel.saturating_add(header.samples_per_frame as usize);
        byte_offset = byte_offset.saturating_add(header.frame_size_bytes as u64);
    }

    if frame_count == 0 {
        return CodecDecodeCheck {
            status: "failed".into(),
            decoder: Some("filmcraft-ac3 (native Rust)".into()),
            detail: Some("AC-3 output is empty; no syncframes were decoded.".into()),
        };
    }

    CodecDecodeCheck {
        status: "passed".into(),
        decoder: Some("filmcraft-ac3 (native Rust)".into()),
        detail: Some(format!(
            "Decoded {frame_count} AC-3 syncframes ({decoded_samples_per_channel} samples per channel) without parser or decoder errors."
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltPlayItemReport {
    pub play_item_index: usize,
    pub clip_id: String,
    pub connection_condition: u8,
    pub pid: u16,
    pub truehd_frames: usize,
    pub ac3_frames: usize,
    pub truehd_timeline_frames: usize,
    pub ac3_timeline_frames: usize,
}


/// Decoded AC-3 PCM for a boundary frame. Each frame is decoded with a fresh
/// decoder so the comparison measures the frame's own coded audio, not overlap
/// history inherited from the preceding syncframe in that clip.
#[derive(Debug, Clone)]
struct Ac3PcmFrameEdge {
    source_offset: u64,
    sample_rate_hz: u32,
    channel_count: usize,
    frame_complete: bool,
    crc1_valid: Option<bool>,
    crc2_valid: Option<bool>,
    pcm_channels: Vec<Vec<f32>>,
    decode_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ac3PcmFrameDiagnostic {
    pub frame_index: usize,
    pub source_offset: u64,
    pub byte_len: usize,
    pub pts_90khz_subticks: i64,
    pub duration_90khz_subticks: i64,
    pub sample_rate_hz: Option<u32>,
    pub channel_count: Option<usize>,
    pub frame_complete: Option<bool>,
    pub crc1_valid: Option<bool>,
    pub crc2_valid: Option<bool>,
    pub decoded_samples_per_channel: Option<usize>,
    pub selected_for_output: bool,
    pub decode_error: Option<String>,
    /// Planar WAV/SMPTE channel order, as returned by filmcraft-ac3.
    pub pcm_channels: Option<Vec<Vec<f32>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ac3PcmBoundaryDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub connection_condition: u8,
    pub outgoing_frame_index: usize,
    pub incoming_frame_index: usize,
    pub outgoing_playlist_pts_90khz_subticks: Option<i64>,
    pub incoming_playlist_pts_90khz_subticks: Option<i64>,
    pub comparison_status: String,
    pub sample_rate_hz: Option<u32>,
    pub channel_count: Option<usize>,
    pub decoded_samples_per_channel: Option<usize>,
    pub relative_rms_error: Option<f64>,
    pub pearson_correlation: Option<f64>,
    pub duplicate_match: bool,
    pub decision: String,
    pub outgoing_last_two_frames: Vec<Ac3PcmFrameDiagnostic>,
    pub incoming_first_two_frames: Vec<Ac3PcmFrameDiagnostic>,
    pub status: String,
}

fn ac3_pcm_edge_for_frame<'a>(
    timelines: &[crate::PlayItemAudioTimeline],
    edges: &'a [Vec<Ac3PcmFrameEdge>],
    item_index: usize,
    frame_index: usize,
) -> Option<&'a Ac3PcmFrameEdge> {
    let offset = timelines.get(item_index)?.frame_at(frame_index)?.source_offset;
    edges.get(item_index)?.iter().find(|edge| edge.source_offset == offset)
}

fn ac3_pcm_comparison(
    a: &Ac3PcmFrameEdge,
    b: &Ac3PcmFrameEdge,
) -> Option<(f64, f64)> {
    if a.decode_error.is_some() || b.decode_error.is_some()
        || !a.frame_complete || !b.frame_complete
        || a.crc1_valid != Some(true) || a.crc2_valid != Some(true)
        || b.crc1_valid != Some(true) || b.crc2_valid != Some(true)
        || a.sample_rate_hz != b.sample_rate_hz
        || a.channel_count == 0 || a.channel_count != b.channel_count
        || a.pcm_channels.len() != b.pcm_channels.len()
        || a.pcm_channels.is_empty()
    {
        return None;
    }
    let samples = a.pcm_channels.first()?.len();
    if samples == 0 || b.pcm_channels.iter().any(|channel| channel.len() != samples)
        || a.pcm_channels.iter().any(|channel| channel.len() != samples)
    {
        return None;
    }
    let mut x = Vec::with_capacity(samples * a.channel_count);
    let mut y = Vec::with_capacity(samples * b.channel_count);
    for (left, right) in a.pcm_channels.iter().zip(&b.pcm_channels) {
        x.extend(left.iter().map(|sample| *sample as f64));
        y.extend(right.iter().map(|sample| *sample as f64));
    }
    let n = x.len() as f64;
    let mean_x = x.iter().sum::<f64>() / n;
    let mean_y = y.iter().sum::<f64>() / n;
    let mut diff_sq = 0.0;
    let mut energy_x = 0.0;
    let mut covariance = 0.0;
    let mut variance_x = 0.0;
    let mut variance_y = 0.0;
    for (&vx, &vy) in x.iter().zip(&y) {
        let dx = vx - vy;
        let cx = vx - mean_x;
        let cy = vy - mean_y;
        diff_sq += dx * dx;
        energy_x += vx * vx;
        covariance += cx * cy;
        variance_x += cx * cx;
        variance_y += cy * cy;
    }
    if energy_x == 0.0 || variance_x == 0.0 || variance_y == 0.0 {
        return None;
    }
    let relative_rms = (diff_sq / n).sqrt() / (energy_x / n).sqrt();
    let correlation = covariance / (variance_x * variance_y).sqrt();
    if !relative_rms.is_finite() || !correlation.is_finite() {
        return None;
    }
    Some((relative_rms, correlation))
}

fn ac3_pcm_frame_diagnostics(
    timeline: &crate::PlayItemAudioTimeline,
    selection: Option<&crate::PlayItemFrameSelection>,
    edges: &[Ac3PcmFrameEdge],
    indices: impl IntoIterator<Item = usize>,
) -> Vec<Ac3PcmFrameDiagnostic> {
    indices.into_iter().filter_map(|frame_index| {
        let frame = timeline.frame_at(frame_index)?;
        let edge = edges.iter().find(|edge| edge.source_offset == frame.source_offset);
        Some(Ac3PcmFrameDiagnostic {
            frame_index,
            source_offset: frame.source_offset,
            byte_len: frame.byte_len,
            pts_90khz_subticks: frame.pts_90khz_subticks,
            duration_90khz_subticks: frame.duration_90khz_subticks,
            sample_rate_hz: edge.map(|value| value.sample_rate_hz),
            channel_count: edge.map(|value| value.channel_count),
            frame_complete: edge.map(|value| value.frame_complete),
            crc1_valid: edge.and_then(|value| value.crc1_valid),
            crc2_valid: edge.and_then(|value| value.crc2_valid),
            decoded_samples_per_channel: edge.and_then(|value| value.pcm_channels.first().map(Vec::len)),
            selected_for_output: selection.map(|value| value.selected_frame_indices.contains(&frame_index)).unwrap_or(false),
            decode_error: edge.and_then(|value| value.decode_error.clone()),
            pcm_channels: edge.filter(|value| value.decode_error.is_none()).map(|value| value.pcm_channels.clone()),
        })
    }).collect()
}

fn build_ac3_pcm_boundary_diagnostics(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
    edges: &[Vec<Ac3PcmFrameEdge>],
) -> Vec<Ac3PcmBoundaryDiagnostic> {
    plan.connections.iter().map(|connection| {
        let out_idx = connection.outgoing_play_item.saturating_sub(1);
        let in_idx = connection.incoming_play_item.saturating_sub(1);
        let out_timeline = timelines.get(out_idx);
        let in_timeline = timelines.get(in_idx);
        let out_frame_index = out_timeline.map(|timeline| timeline.frame_count.saturating_sub(1)).unwrap_or(0);
        let incoming_frame_index = 0usize;
        let presentation_pts = boundary_presentation_pts(timelines, out_idx, out_frame_index, in_idx, incoming_frame_index);
        let distinct_pts = presentation_pts.is_some_and(|(out_pts, in_pts)| out_pts != in_pts);
        let same_presentation_unit = boundary_is_same_presentation_unit(
            timelines, out_idx, out_frame_index, in_idx, incoming_frame_index,
        );
        let out_edge = ac3_pcm_edge_for_frame(timelines, edges, out_idx, out_frame_index);
        let in_edge = ac3_pcm_edge_for_frame(timelines, edges, in_idx, incoming_frame_index);
        let comparison = if distinct_pts || same_presentation_unit {
            out_edge.zip(in_edge).and_then(|(out, input)| ac3_pcm_comparison(out, input))
        } else {
            None
        };
        let duplicate_match = comparison.map(|(rms, corr)| rms < 0.001 && corr > 0.999).unwrap_or(false);
        let decision = if same_presentation_unit && duplicate_match {
            "drop_outgoing_same_presentation_unit".to_string()
        } else if same_presentation_unit && comparison.is_some() {
            "keep_both_same_presentation_pts_pcm_mismatch".to_string()
        } else if same_presentation_unit {
            "keep_both_same_presentation_pts_pcm_unavailable".to_string()
        } else if !distinct_pts {
            "same_presentation_pts_duration_mismatch_not_compared".to_string()
        } else if duplicate_match {
            "drop_outgoing_last".to_string()
        } else if comparison.is_some() {
            "keep_both_no_pcm_duplicate".to_string()
        } else {
            "keep_both_pcm_unavailable".to_string()
        };
        let comparison_status = if same_presentation_unit {
            "same_presentation_pts_compared"
        } else if !distinct_pts {
            "same_presentation_pts_duration_mismatch_not_compared"
        } else if comparison.is_some() {
            "compared"
        } else {
            "pcm_unavailable"
        }.to_string();
        let status = comparison_status.clone();
        Ac3PcmBoundaryDiagnostic {
            outgoing_play_item: connection.outgoing_play_item,
            incoming_play_item: connection.incoming_play_item,
            outgoing_clip_id: out_timeline.map(|value| value.clip_id.clone()).unwrap_or_default(),
            incoming_clip_id: in_timeline.map(|value| value.clip_id.clone()).unwrap_or_default(),
            connection_condition: connection.connection_condition,
            outgoing_frame_index: out_frame_index,
            incoming_frame_index,
            outgoing_playlist_pts_90khz_subticks: presentation_pts.map(|value| value.0),
            incoming_playlist_pts_90khz_subticks: presentation_pts.map(|value| value.1),
            comparison_status,
            sample_rate_hz: out_edge.map(|value| value.sample_rate_hz),
            channel_count: out_edge.map(|value| value.channel_count),
            decoded_samples_per_channel: out_edge.and_then(|value| value.pcm_channels.first().map(Vec::len)),
            relative_rms_error: comparison.map(|value| value.0),
            pearson_correlation: comparison.map(|value| value.1),
            duplicate_match,
            decision,
            outgoing_last_two_frames: out_timeline.map(|timeline| ac3_pcm_frame_diagnostics(
                timeline, plan.play_items.get(out_idx), edges.get(out_idx).map(Vec::as_slice).unwrap_or(&[]),
                timeline.frame_count.saturating_sub(2)..timeline.frame_count,
            )).unwrap_or_default(),
            incoming_first_two_frames: in_timeline.map(|timeline| ac3_pcm_frame_diagnostics(
                timeline, plan.play_items.get(in_idx), edges.get(in_idx).map(Vec::as_slice).unwrap_or(&[]),
                0..timeline.frame_count.min(2),
            )).unwrap_or_default(),
            status: status.to_string(),
        }
    }).collect()
}

/// Per-PlayItem evidence for elementary payload recovered before the first PES start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PusiPrefixPlayItemDiagnostic {
    pub play_item_index: usize,
    pub clip_id: String,
    pub pid: u16,
    /// Payload observed before the first PES start in this PlayItem, with no active PES.
    pub leading_unanchored_bytes: usize,
    pub leading_unanchored_packets: usize,
    /// Payload in this PlayItem belonging to a PES whose PUSI/PES start was in an earlier PlayItem.
    pub pes_started_in_previous_play_item_payload_bytes: usize,
    pub pes_started_in_previous_play_item_payload_packets: usize,
    pub elementary_start: Option<u64>,
    pub elementary_end: Option<u64>,
    /// Extracted TrueHD AUs whose source byte ranges overlap the unanchored prefix.
    pub truehd_access_units_overlapping_prefix: usize,
    /// Prefix bytes before the first extracted complete TrueHD AU, when one exists.
    pub prefix_bytes_before_first_truehd_au: Option<usize>,
    pub first_truehd_au_source_offset: Option<usize>,
    pub last_truehd_au_source_offset: Option<usize>,
}

/// Bounded aggregate of source-byte provenance observed for one codec.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrameProvenanceSummary {
    pub frames_observed: usize,
    pub frames_with_complete_physical_coverage: usize,
    pub frames_crossing_play_item_boundaries: usize,
    pub frames_crossing_physical_m2ts_boundaries: usize,
    pub frames_without_physical_source_spans: usize,
    pub frame_payload_bytes: u64,
    pub source_span_bytes: u64,
    pub physical_source_span_count: usize,
}

fn record_frame_provenance(
    summary: &mut FrameProvenanceSummary,
    payload_length: usize,
    provenance: &crate::FrameProvenance,
) -> Result<()> {
    let payload_bytes = u64::try_from(payload_length)
        .context("frame payload length exceeds u64")?;
    let spans = &provenance.physical_sources;
    summary.frames_observed = summary.frames_observed.saturating_add(1);
    summary.frame_payload_bytes = summary.frame_payload_bytes.checked_add(payload_bytes)
        .context("frame payload provenance byte total overflow")?;
    summary.physical_source_span_count = summary.physical_source_span_count
        .checked_add(spans.len()).context("physical source span count overflow")?;

    if spans.is_empty() {
        summary.frames_without_physical_source_spans =
            summary.frames_without_physical_source_spans.saturating_add(1);
        return Ok(());
    }

    ensure!(
        provenance.elementary_end.checked_sub(provenance.elementary_start) == Some(payload_bytes),
        "frame elementary range does not match its compressed payload length"
    );
    let mut span_bytes = 0u64;
    let mut covered_until = provenance.elementary_start;
    for span in spans {
        let length = span.elementary_end.checked_sub(span.elementary_start)
            .context("physical source span has a reversed elementary range")?;
        ensure!(
            span.elementary_start == covered_until && length > 0
                && span.source_byte_end.checked_sub(span.source_byte_start) == Some(length),
            "physical source spans contain a gap, overlap, or inconsistent byte length at elementary byte {covered_until}"
        );
        covered_until = span.elementary_end;
        span_bytes = span_bytes.checked_add(length)
            .context("physical source span byte total overflow")?;
    }
    ensure!(
        covered_until == provenance.elementary_end && span_bytes == payload_bytes,
        "frame source spans account for {span_bytes} bytes through elementary byte {covered_until}, but frame range is {}..{} ({payload_bytes} bytes)",
        provenance.elementary_start,
        provenance.elementary_end
    );
    summary.source_span_bytes = summary.source_span_bytes.checked_add(span_bytes)
        .context("source-span provenance byte total overflow")?;
    summary.frames_with_complete_physical_coverage =
        summary.frames_with_complete_physical_coverage.saturating_add(1);

    let first = &spans[0];
    if spans.iter().skip(1).any(|span| span.play_item_index != first.play_item_index) {
        summary.frames_crossing_play_item_boundaries =
            summary.frames_crossing_play_item_boundaries.saturating_add(1);
    }
    if spans.iter().skip(1).any(|span| span.segment_index != first.segment_index) {
        summary.frames_crossing_physical_m2ts_boundaries =
            summary.frames_crossing_physical_m2ts_boundaries.saturating_add(1);
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistBuildReport {
    pub disc_scan: DiscScanReport,
    pub audio_layout: String,
    pub frame_matching_strategy: FrameMatchingStrategy,
    pub truehd_output: Option<String>,
    pub ac3_output: Option<String>,
    pub interleaved_output: Option<String>,
    pub duplicate_truehd_aus_removed: usize,
    pub duplicate_ac3_frames_removed: usize,
    pub truehd_assembly: AssembledTrackReport,
    pub ac3_assembly: Option<AssembledTrackReport>,
    pub truehd_inspection_performed: bool,
    pub output_file_validation_skipped: bool,
    pub truehd_parse_errors: Option<usize>,
    pub truehd_decode_errors: Option<usize>,
    pub truehd_lossless_check_count: Option<usize>,
    pub truehd_lossless_check_mismatch_count: Option<usize>,
    pub truehd_lossless_check_mismatches_before_repair: Option<usize>,
    pub truehd_restart_headers_repaired: Option<usize>,
    pub truehd_substreams_reintegrity_updated: Option<usize>,
    pub ac3_crc_valid: Option<bool>,
    pub ac3_decode_check: Option<CodecDecodeCheck>,
    pub truehd_timeline_continuity: TimelineContinuityCheck,
    pub ac3_timeline_continuity: Option<TimelineContinuityCheck>,
    pub final_video_frame_count: Option<usize>,
    pub final_video_duration_90khz_subticks: Option<i64>,
    pub final_truehd_frame_count: usize,
    pub final_truehd_duration_90khz_subticks: Option<i64>,
    pub final_ac3_frame_count: Option<usize>,
    pub final_ac3_duration_90khz_subticks: Option<i64>,
    pub warning: String,
}


fn csv_field(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn remove_optional_report_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing stale optional report {}", path.display())),
    }
}

fn write_audio_timing_csv_from_stream(
    path: &Path,
    streamed_rows_path: &Path,
    decisions: &[FrameSelectionDecision],
) -> Result<()> {
    let codec_key = |codec: StreamCodec| match codec {
        StreamCodec::TrueHd => 0u8,
        StreamCodec::Ac3 => 1u8,
    };
    let mut selected = HashMap::<(u8, usize, u64), bool>::new();
    for decision in decisions {
        selected.insert(
            (codec_key(decision.codec), decision.play_item_index, decision.source_offset),
            decision.disposition == FrameDisposition::Kept,
        );
    }

    let file = fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "codec,play_item_index,clip_id,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,source_elementary_offset,byte_length,pts_90khz_subticks,duration_90khz_subticks,physical_source_spans_json,major_sync,decoder_duplicate,input_timing_16,restart_output_timings_json,effective_output_timing_16,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,pts_provenance,pts_anchor_pes_index,pts_anchor_elementary_offset,pts_anchor_unwrapped_90khz,pts_anchor_frame_delta,selected_for_output")?;

    // The observer writes rows immediately in source order. Read that compact
    // metadata stream twice to preserve the long-standing codec-grouped CSV
    // order without retaining all row strings in memory.
    for (codec_name, codec_id) in [("TrueHD", 0u8), ("AC-3", 1u8)] {
        let input = fs::File::open(streamed_rows_path)
            .with_context(|| format!("opening streamed timing rows {}", streamed_rows_path.display()))?;
        for line in BufReader::new(input).lines() {
            let line = line?;
            let value: serde_json::Value = serde_json::from_str(&line)
                .context("parsing streamed audio timing row")?;
            if value["codec"].as_str() != Some(codec_name) {
                continue;
            }
            let item_index = value["play_item_index"].as_u64()
                .context("streamed timing row has no PlayItem index")? as usize;
            let global_source_offset = value["global_source_offset"].as_u64()
                .context("streamed timing row has no global source offset")?;
            let selected_for_output = selected.remove(&(codec_id, item_index, global_source_offset))
                .unwrap_or(true);
            let optional_number = |name: &str| value[name].as_i64().map(|number| number.to_string()).unwrap_or_default();
            let optional_unsigned = |name: &str| value[name].as_u64().map(|number| number.to_string()).unwrap_or_default();
            let fields = [
                csv_field(codec_name),
                item_index.to_string(),
                csv_field(value["clip_id"].as_str().unwrap_or_default()),
                optional_unsigned("mpls_in_time_45khz"),
                optional_unsigned("mpls_out_time_45khz"),
                optional_unsigned("access_unit_index"),
                optional_unsigned("source_elementary_offset"),
                optional_unsigned("byte_length"),
                optional_number("pts_90khz_subticks"),
                optional_number("duration_90khz_subticks"),
                serde_json::to_string(&value["physical_source_spans"]).unwrap_or_default(),
                value["major_sync"].as_bool().map(|v| v.to_string()).unwrap_or_default(),
                value["truehd_decoder_duplicate"].as_bool().map(|v| v.to_string()).unwrap_or_default(),
                optional_unsigned("truehd_input_timing_16"),
                serde_json::to_string(&value["truehd_restart_output_timings"]).unwrap_or_default(),
                optional_unsigned("truehd_effective_output_timing_16"),
                optional_unsigned("containing_pes_pts_90khz"),
                optional_number("containing_pes_unwrapped_pts_90khz"),
                csv_field(value["pts_provenance"].as_str().unwrap_or_default()),
                optional_unsigned("pts_anchor_pes_index"),
                optional_unsigned("pts_anchor_elementary_offset"),
                optional_number("pts_anchor_unwrapped_90khz"),
                optional_number("pts_anchor_frame_delta"),
                selected_for_output.to_string(),
            ];
            writeln!(writer, "{}", fields.join(","))?;
        }
    }
    ensure!(selected.is_empty(),
        "{} selector decisions had no streamed timing row", selected.len());
    writer.flush().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

/// The outgoing final frame and incoming first frame are consecutive boundary
/// candidates. Compare their PCM only when their playlist-mapped PTS values
/// differ; equal PTS means the two PlayItem views refer to one presentation unit.
fn boundary_presentation_pts(
    timelines: &[crate::PlayItemAudioTimeline],
    outgoing_item: usize,
    outgoing_frame: usize,
    incoming_item: usize,
    incoming_frame: usize,
) -> Option<(i64, i64)> {
    Some((
        crate::mkv_timecodes::playlist_pts(timelines, outgoing_item, outgoing_frame).ok()?,
        crate::mkv_timecodes::playlist_pts(timelines, incoming_item, incoming_frame).ok()?,
    ))
}

/// Two adjacent PlayItem edge records can be separate source views of one
/// presentation unit. Treat them as the same unit only when both mapped PTS
/// and duration agree; PCM matching is still required before dropping either.
fn boundary_is_same_presentation_unit(
    timelines: &[crate::PlayItemAudioTimeline],
    outgoing_item: usize,
    outgoing_frame: usize,
    incoming_item: usize,
    incoming_frame: usize,
) -> bool {
    let Some((outgoing_pts, incoming_pts)) = boundary_presentation_pts(
        timelines, outgoing_item, outgoing_frame, incoming_item, incoming_frame,
    ) else { return false };
    if outgoing_pts != incoming_pts { return false; }
    let Some(outgoing) = timelines.get(outgoing_item).and_then(|item| item.frame_at(outgoing_frame)) else {
        return false;
    };
    let Some(incoming) = timelines.get(incoming_item).and_then(|item| item.frame_at(incoming_frame)) else {
        return false;
    };
    outgoing.duration_90khz_subticks == incoming.duration_90khz_subticks
}

fn pcm_edge_for_frame<'a>(
    timelines: &'a [crate::PlayItemAudioTimeline],
    edges: &'a [Vec<TrueHdPcmFrameEdge>],
    item_index: usize,
    frame_index: usize,
) -> Option<&'a TrueHdPcmFrameEdge> {
    let source_offset = timelines.get(item_index)?.frame_at(frame_index)?.source_offset;
    edges.get(item_index)?.iter().find(|edge| edge.source_offset == source_offset)
}


/// Compare complete decoded AUs. The thresholds intentionally match the dataset
/// analysis: <0.1% relative RMS error and Pearson correlation >0.999.
fn pcm_duplicate_match(a: &TrueHdPcmFrameEdge, b: &TrueHdPcmFrameEdge) -> bool {
    let (Some(rate_a), Some(rate_b), Some(ch_a), Some(ch_b), Some(samples_a), Some(samples_b)) =
        (a.sample_rate_hz, b.sample_rate_hz, a.channel_count, b.channel_count,
         a.pcm_samples.as_ref(), b.pcm_samples.as_ref()) else { return false };
    if rate_a != rate_b || ch_a == 0 || ch_a != ch_b || ch_a > 16
        || samples_a.len() != samples_b.len() || samples_a.is_empty() {
        return false;
    }
    let mut x = Vec::with_capacity(samples_a.len() * ch_a);
    let mut y = Vec::with_capacity(samples_b.len() * ch_b);
    for (left, right) in samples_a.iter().zip(samples_b) {
        x.extend(left[..ch_a].iter().map(|v| *v as f64));
        y.extend(right[..ch_b].iter().map(|v| *v as f64));
    }
    let n = x.len() as f64;
    if n == 0.0 { return false; }
    let mean_x = x.iter().sum::<f64>() / n;
    let mean_y = y.iter().sum::<f64>() / n;
    let mut diff_sq = 0.0;
    let mut energy_x = 0.0;
    let mut covariance = 0.0;
    let mut variance_x = 0.0;
    let mut variance_y = 0.0;
    for (&vx, &vy) in x.iter().zip(&y) {
        let dx = vx - vy;
        let cx = vx - mean_x;
        let cy = vy - mean_y;
        diff_sq += dx * dx;
        energy_x += vx * vx;
        covariance += cx * cy;
        variance_x += cx * cx;
        variance_y += cy * cy;
    }
    if energy_x == 0.0 || variance_x == 0.0 || variance_y == 0.0 { return false; }
    let relative_rms = (diff_sq / n).sqrt() / (energy_x / n).sqrt();
    let correlation = covariance / (variance_x * variance_y).sqrt();
    relative_rms < 0.001 && correlation > 0.999
}

/// Replace the patent duration-accumulator decisions for TrueHD with direct
/// decoded-PCM duplicate detection. Prefer dropping the outgoing copy, as MLP
/// does, but never remove a major-sync AU. If the outgoing copy is a major sync,
/// the incoming copy may be removed only when it is not a major sync either.
fn initial_pcm_selection_plan(
    timelines: &[crate::PlayItemAudioTimeline],
) -> Result<PlaylistFrameSelectionPlan> {
    ensure!(!timelines.is_empty(), "no TrueHD PlayItem timelines supplied");
    Ok(PlaylistFrameSelectionPlan {
        play_items: timelines.iter().map(|timeline| PlayItemFrameSelection {
            clip_id: timeline.clip_id.clone(),
            play_item_index: timeline.play_item_index,
            selected_frame_indices: pcm_edge_frame_indices(timeline.frame_count),
            dropped_frame_indices: Vec::new(),
        }).collect(),
        connections: timelines.windows(2).enumerate().map(|(index, pair)| {
            Ok(ConnectionPlanEntry {
                outgoing_play_item: index + 1,
                incoming_play_item: index + 2,
                connection_condition: pair[1].connection_condition
                    .context("incoming PlayItem has no MPLS connection-condition metadata")?,
                selection: None,
            })
        }).collect::<Result<Vec<_>>>()?,
        total_excess_before_90khz_subticks: 0,
        total_excess_after_90khz_subticks: 0,
    })
}

fn pcm_edge_frame_indices(frame_count: usize) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..frame_count.min(2)).collect();
    for index in frame_count.saturating_sub(2)..frame_count {
        if !indices.contains(&index) {
            indices.push(index);
        }
    }
    indices
}

fn pcm_au_diagnostics_for_indices(
    timeline: &crate::PlayItemAudioTimeline,
    selection: Option<&crate::PlayItemFrameSelection>,
    edges: &[TrueHdPcmFrameEdge],
    indices: impl IntoIterator<Item = usize>,
) -> Vec<TrueHdPcmAuDiagnostic> {
    indices.into_iter().filter_map(|frame_index| {
        let frame = timeline.frame_at(frame_index)?;
        let edge = edges.iter().find(|edge| edge.source_offset == frame.source_offset);
        Some(TrueHdPcmAuDiagnostic {
            frame_index,
            source_offset: frame.source_offset,
            byte_len: frame.byte_len as u64,
            pts_90khz_subticks: Some(frame.pts_90khz_subticks),
            duration_90khz_subticks: frame.duration_90khz_subticks,
            sample_rate_hz: edge.and_then(|value| value.sample_rate_hz),
            channel_count: edge.and_then(|value| value.channel_count),
            decoded_sample_count: edge.and_then(|value| value.pcm_samples.as_ref().map(Vec::len)),
            selected_for_output: selection.is_some_and(|value|
                value.selected_frame_indices.contains(&frame_index)),
            pcm_samples: edge.and_then(|value| value.pcm_samples.clone()),
        })
    }).collect()
}

fn build_truehd_pcm_boundary_diagnostics(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
    edges: &[Vec<TrueHdPcmFrameEdge>],
) -> Vec<TrueHdPcmBoundaryDiagnostic> {
    plan.connections.iter().map(|connection| {
        let out_idx = connection.outgoing_play_item.saturating_sub(1);
        let in_idx = connection.incoming_play_item.saturating_sub(1);
        let out_selection = plan.play_items.get(out_idx);
        let in_selection = plan.play_items.get(in_idx);
        let out_frame_idx = out_selection.and_then(|selection| selection.selected_frame_indices.last()).copied();
        let in_frame_idx = in_selection.and_then(|selection| selection.selected_frame_indices.first()).copied();
        let outgoing = out_frame_idx.and_then(|index| pcm_edge_for_frame(timelines, edges, out_idx, index));
        let incoming = in_frame_idx.and_then(|index| pcm_edge_for_frame(timelines, edges, in_idx, index));
        let presentation_pts = match (out_frame_idx, in_frame_idx) {
            (Some(out_index), Some(in_index)) =>
                boundary_presentation_pts(timelines, out_idx, out_index, in_idx, in_index),
            _ => None,
        };
        let distinct_pts = presentation_pts.is_some_and(|(out_pts, in_pts)| out_pts != in_pts);
        let outgoing_last_two_aus = timelines.get(out_idx).map(|timeline| {
            pcm_au_diagnostics_for_indices(
                timeline,
                out_selection,
                edges.get(out_idx).map(Vec::as_slice).unwrap_or(&[]),
                timeline.frame_count.saturating_sub(2)..timeline.frame_count,
            )
        }).unwrap_or_default();
        let incoming_first_two_aus = timelines.get(in_idx).map(|timeline| {
            pcm_au_diagnostics_for_indices(
                timeline,
                in_selection,
                edges.get(in_idx).map(Vec::as_slice).unwrap_or(&[]),
                0..timeline.frame_count.min(2),
            )
        }).unwrap_or_default();

        let mut sample_rate_hz = None;
        let mut channel_count = None;
        let mut per_matrix_channel_seam_delta = Vec::new();
        let mut seam_peak: Option<i64> = None;
        let mut seam_squares = 0.0f64;
        let mut seam_count = 0usize;
        let mut local_peak: Option<i64> = None;
        let mut local_squares = 0.0f64;
        let mut local_count = 0usize;
        let mut status = "pcm_unavailable".to_string();

        if let (Some(out), Some(input)) = (
            outgoing.filter(|_| distinct_pts),
            incoming.filter(|_| distinct_pts),
        ) {
            if out.sample_rate_hz.is_some() && out.sample_rate_hz == input.sample_rate_hz
                && out.channel_count.is_some() && out.channel_count == input.channel_count
                && out.last_sample.is_some() && input.first_sample.is_some()
            {
                sample_rate_hz = out.sample_rate_hz;
                channel_count = out.channel_count;
                let channels = 16;
                let last = out.last_sample.as_ref().expect("checked above");
                let first = input.first_sample.as_ref().expect("checked above");
                for channel in 0..channels {
                    let delta = i64::from(first[channel]) - i64::from(last[channel]);
                    let magnitude = delta.saturating_abs();
                    per_matrix_channel_seam_delta.push(delta);
                    seam_peak = Some(seam_peak.unwrap_or(0).max(magnitude));
                    seam_squares += (delta as f64) * (delta as f64);
                    seam_count += 1;
                }
                for (peak, squares, count) in [
                    (out.tail_local_peak_abs_delta, out.tail_local_sum_squares, out.tail_local_delta_count),
                    (input.head_local_peak_abs_delta, input.head_local_sum_squares, input.head_local_delta_count),
                ] {
                    if let Some(value) = peak { local_peak = Some(local_peak.unwrap_or(0).max(value)); }
                    if let Some(value) = squares { local_squares += value as f64; }
                    local_count += count;
                }
                status = "measured".to_string();
            } else {
                status = "pcm_format_mismatch_or_empty_summary".to_string();
            }
        } else if !distinct_pts {
            let same_unit = boundary_is_same_presentation_unit(
                timelines,
                out_idx,
                timelines.get(out_idx).map(|item| item.frame_count.saturating_sub(1)).unwrap_or(0),
                in_idx,
                0,
            );
            if same_unit {
                let original_out = timelines.get(out_idx)
                    .and_then(|item| item.frame_count.checked_sub(1))
                    .and_then(|frame_index| pcm_edge_for_frame(timelines, edges, out_idx, frame_index));
                let original_in = pcm_edge_for_frame(timelines, edges, in_idx, 0);
                status = if original_out.zip(original_in)
                    .is_some_and(|(out, input)| pcm_duplicate_match(out, input))
                {
                    "same_presentation_unit_pcm_identical_retained"
                } else {
                    "same_presentation_pts_pcm_mismatch_or_unavailable"
                }.to_string();
            } else {
                status = "same_presentation_pts_duration_mismatch_not_compared".to_string();
            }
        }
        let seam_rms = (seam_count > 0).then(|| (seam_squares / seam_count as f64).sqrt());
        let local_rms = (local_count > 0).then(|| (local_squares / local_count as f64).sqrt());
        let ratio = match (seam_rms, local_rms) {
            (Some(seam), Some(local)) if local > 0.0 => Some(seam / local),
            _ => None,
        };
        TrueHdPcmBoundaryDiagnostic {
            outgoing_play_item: connection.outgoing_play_item,
            incoming_play_item: connection.incoming_play_item,
            outgoing_clip_id: timelines.get(out_idx).map(|t| t.clip_id.clone()).unwrap_or_default(),
            incoming_clip_id: timelines.get(in_idx).map(|t| t.clip_id.clone()).unwrap_or_default(),
            outgoing_selected_frame_index: out_frame_idx,
            incoming_selected_frame_index: in_frame_idx,
            outgoing_playlist_pts_90khz_subticks: presentation_pts.map(|value| value.0),
            incoming_playlist_pts_90khz_subticks: presentation_pts.map(|value| value.1),
            sample_rate_hz,
            channel_count,
            sample_window_per_side: 16,
            outgoing_last_sample_matrix: outgoing.and_then(|edge| edge.last_sample),
            incoming_first_sample_matrix: incoming.and_then(|edge| edge.first_sample),
            per_matrix_channel_seam_delta,
            seam_peak_abs_delta: seam_peak,
            seam_rms_delta: seam_rms,
            local_peak_abs_delta: local_peak,
            local_rms_delta: local_rms,
            seam_to_local_rms_ratio: ratio,
            outgoing_last_two_aus,
            incoming_first_two_aus,
            status,
        }
    }).collect()
}

fn build_truehd_branch_timing_diagnostics(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<Vec<TrueHdBranchTimingDiagnostic>> {
    ensure!(timelines.len() == plan.play_items.len(), "TrueHD timeline/plan counts differ");
    let frame = |item_index: usize, frame_index: usize| -> Result<BranchBoundaryFrameDiagnostic> {
        let timeline = timelines.get(item_index).context("branch diagnostic PlayItem out of range")?;
        let selection = plan.play_items.get(item_index).context("branch diagnostic selection out of range")?;
        let source = timeline.frame_at(frame_index).context("branch diagnostic frame out of range")?;
        Ok(BranchBoundaryFrameDiagnostic {
            frame_index,
            source_offset: source.source_offset,
            byte_len: source.byte_len,
            pts_90khz_subticks: source.pts_90khz_subticks,
            duration_90khz_subticks: source.duration_90khz_subticks,
            selected_for_output: selection.selected_frame_indices.contains(&frame_index),
            containing_pes_pts_90khz: source.containing_pes_pts_90khz,
            containing_pes_unwrapped_pts_90khz: source.containing_pes_unwrapped_pts_90khz,
            pts_provenance: source.pts_provenance.clone(),
            pts_anchor_pes_index: source.pts_anchor_pes_index,
            pts_anchor_elementary_offset: source.pts_anchor_elementary_offset,
            pts_anchor_unwrapped_90khz: source.pts_anchor_unwrapped_90khz,
            pts_anchor_frame_delta: source.pts_anchor_frame_delta,
        })
    };
    let mut diagnostics = Vec::with_capacity(plan.connections.len());
    for connection in &plan.connections {
        let outgoing_index = connection.outgoing_play_item.checked_sub(1)
            .context("invalid outgoing PlayItem index in branch plan")?;
        let incoming_index = connection.incoming_play_item.checked_sub(1)
            .context("invalid incoming PlayItem index in branch plan")?;
        let outgoing = timelines.get(outgoing_index).context("outgoing PlayItem missing")?;
        let incoming = timelines.get(incoming_index).context("incoming PlayItem missing")?;
        ensure!(outgoing.frame_count >= 2 && incoming.frame_count >= 2,
            "branch diagnostic needs two boundary AUs on each side");
        let previous_index = outgoing.frame_count - 2;
        let last_index = outgoing.frame_count - 1;
        let outgoing_selected = plan.play_items[outgoing_index]
            .selected_frame_indices.contains(&last_index);
        let incoming_selected = plan.play_items[incoming_index]
            .selected_frame_indices.contains(&0);
        let decision = match (outgoing_selected, incoming_selected, connection.connection_condition) {
            (false, true, 5 | 6) => "dropped_outgoing_pcm_duplicate",
            (true, false, 5 | 6) => "dropped_incoming_pcm_duplicate",
            (true, true, 5 | 6) => "retained_both_no_safe_pcm_duplicate_removal",
            (_, _, _) => "not_a_seamless_connection; retained_boundary_access_units",
        }.to_string();

        // Raw source offsets are diagnostic only; they do not drive selection
        // or alter any AU timestamp.
        let out_boundary = i128::from(outgoing.out_time_45khz) * 2
            * i128::from(PTS_SUBTICKS_PER_TICK);
        let in_boundary = i128::from(incoming.in_time_45khz) * 2
            * i128::from(PTS_SUBTICKS_PER_TICK);
        // Keep the raw patent boundary offset A_m distinct from the
        // complementary duration contribution (duration[m] - A_m).
        let a_m = i64::try_from(out_boundary - i128::from(outgoing.frame_at(last_index).context("missing outgoing final boundary frame")?.pts_90khz_subticks))
            .context("outgoing boundary offset exceeds signed 64-bit range")?;
        let b_n = i64::try_from(i128::from(incoming.frame_at(0).context("missing incoming first boundary frame")?.pts_90khz_subticks) - in_boundary)
            .context("incoming boundary offset exceeds signed 64-bit range")?;
        let outgoing_excess = outgoing.frame_at(last_index).context("missing outgoing final boundary frame")?.duration_90khz_subticks
            .checked_sub(a_m).context("outgoing excess duration overflow")?;
        diagnostics.push(TrueHdBranchTimingDiagnostic {
            outgoing_play_item: connection.outgoing_play_item,
            incoming_play_item: connection.incoming_play_item,
            outgoing_clip_id: outgoing.clip_id.clone(),
            incoming_clip_id: incoming.clip_id.clone(),
            connection_condition: connection.connection_condition,
            outgoing_out_time_45khz: outgoing.out_time_45khz,
            incoming_in_time_45khz: incoming.in_time_45khz,
            outgoing_previous: frame(outgoing_index, previous_index)?,
            outgoing_last: frame(outgoing_index, last_index)?,
            incoming_first: frame(incoming_index, 0)?,
            incoming_next: frame(incoming_index, 1)?,
            a_m_90khz_subticks: Some(a_m),
            b_n_90khz_subticks: Some(b_n),
            outgoing_excess_90khz_subticks: Some(outgoing_excess),
            incoming_excess_90khz_subticks: Some(b_n),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
            decision,
        });
    }
    Ok(diagnostics)
}

fn write_truehd_branch_timing_csv(
    diagnostics: &[TrueHdBranchTimingDiagnostic],
    path: &Path,
) -> Result<()> {
    let mut csv = String::from(
        "outgoing_play_item,incoming_play_item,outgoing_clip_id,incoming_clip_id,connection_condition,out_time_45khz,in_time_45khz,frame_role,frame_index,source_offset,byte_len,pts_90khz_subticks,duration_90khz_subticks,selected_for_output,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,pts_provenance,pts_anchor_pes_index,pts_anchor_elementary_offset,pts_anchor_unwrapped_90khz,pts_anchor_frame_delta,a_m_90khz_subticks,b_n_90khz_subticks,outgoing_excess_90khz_subticks,incoming_excess_90khz_subticks,total_excess_before_90khz_subticks,total_excess_after_90khz_subticks,decision\n"
    );
    for d in diagnostics {
        for (role, f) in [
            ("outgoing_previous", &d.outgoing_previous),
            ("outgoing_last", &d.outgoing_last),
            ("incoming_first", &d.incoming_first),
            ("incoming_next", &d.incoming_next),
        ] {
            let fields: [String; 28] = [
                d.outgoing_play_item.to_string(),
                d.incoming_play_item.to_string(),
                csv_field(&d.outgoing_clip_id),
                csv_field(&d.incoming_clip_id),
                d.connection_condition.to_string(),
                d.outgoing_out_time_45khz.to_string(),
                d.incoming_in_time_45khz.to_string(),
                role.to_string(),
                f.frame_index.to_string(),
                f.source_offset.to_string(),
                f.byte_len.to_string(),
                f.pts_90khz_subticks.to_string(),
                f.duration_90khz_subticks.to_string(),
                f.selected_for_output.to_string(),
                f.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                csv_field(f.pts_provenance.as_deref().unwrap_or("")),
                f.pts_anchor_pes_index.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_elementary_offset.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_unwrapped_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_frame_delta.map(|v| v.to_string()).unwrap_or_default(),
                d.a_m_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.b_n_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.outgoing_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.incoming_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.total_excess_before_90khz_subticks.to_string(),
                d.total_excess_after_90khz_subticks.to_string(),
                csv_field(&d.decision),
            ];
            csv.push_str(&fields.join(","));
            csv.push('\n');
        }
    }
    fs::write(path, csv).with_context(|| format!("writing {}", path.display()))
}

fn build_ac3_branch_timing_diagnostics(
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<Vec<Ac3BranchTimingDiagnostic>> {
    ensure!(timelines.len() == plan.play_items.len(), "AC-3 timeline/plan counts differ");
    let frame = |item_index: usize, frame_index: usize| -> Result<BranchBoundaryFrameDiagnostic> {
        let timeline = timelines.get(item_index).context("AC-3 branch diagnostic PlayItem out of range")?;
        let selection = plan.play_items.get(item_index).context("AC-3 branch diagnostic selection out of range")?;
        let source = timeline.frame_at(frame_index).context("AC-3 branch diagnostic frame out of range")?;
        Ok(BranchBoundaryFrameDiagnostic {
            frame_index,
            source_offset: source.source_offset,
            byte_len: source.byte_len,
            pts_90khz_subticks: source.pts_90khz_subticks,
            duration_90khz_subticks: source.duration_90khz_subticks,
            selected_for_output: selection.selected_frame_indices.contains(&frame_index),
            containing_pes_pts_90khz: source.containing_pes_pts_90khz,
            containing_pes_unwrapped_pts_90khz: source.containing_pes_unwrapped_pts_90khz,
            pts_provenance: source.pts_provenance.clone(),
            pts_anchor_pes_index: source.pts_anchor_pes_index,
            pts_anchor_elementary_offset: source.pts_anchor_elementary_offset,
            pts_anchor_unwrapped_90khz: source.pts_anchor_unwrapped_90khz,
            pts_anchor_frame_delta: source.pts_anchor_frame_delta,
        })
    };
    let mut diagnostics = Vec::with_capacity(plan.connections.len());
    for connection in &plan.connections {
        let outgoing_index = connection.outgoing_play_item.checked_sub(1)
            .context("invalid outgoing PlayItem index in AC-3 branch plan")?;
        let incoming_index = connection.incoming_play_item.checked_sub(1)
            .context("invalid incoming PlayItem index in AC-3 branch plan")?;
        let outgoing = timelines.get(outgoing_index).context("AC-3 outgoing PlayItem missing")?;
        let incoming = timelines.get(incoming_index).context("AC-3 incoming PlayItem missing")?;
        ensure!(outgoing.frame_count >= 2 && incoming.frame_count >= 2,
            "AC-3 branch diagnostic needs two boundary frames on each side");
        let previous_index = outgoing.frame_count - 2;
        let last_index = outgoing.frame_count - 1;
        let outgoing_selected = plan.play_items[outgoing_index].selected_frame_indices.contains(&last_index);
        let incoming_selected = plan.play_items[incoming_index].selected_frame_indices.contains(&0);
        let decision = match (outgoing_selected, incoming_selected, connection.connection_condition) {
            (false, true, 5) => "dropped_outgoing_pcm_duplicate",
            (true, false, 5) => "dropped_incoming_pcm_duplicate",
            (true, true, 5) => "retained_both_no_safe_pcm_duplicate_removal",
            (_, _, 6) => "not_a_seamless_connection; retained_boundary_frames",
            (_, _, _) => "unsupported_connection_condition; retained_boundary_frames",
        }.to_string();
        let out_boundary = i128::from(outgoing.out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let in_boundary = i128::from(incoming.in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
        let a_m = i64::try_from(out_boundary - i128::from(outgoing.frame_at(last_index).context("missing outgoing final boundary frame")?.pts_90khz_subticks))
            .context("AC-3 outgoing boundary offset exceeds signed 64-bit range")?;
        let b_n = i64::try_from(i128::from(incoming.frame_at(0).context("missing incoming first boundary frame")?.pts_90khz_subticks) - in_boundary)
            .context("AC-3 incoming boundary offset exceeds signed 64-bit range")?;
        let outgoing_excess = outgoing.frame_at(last_index).context("missing outgoing final boundary frame")?.duration_90khz_subticks
            .checked_sub(a_m).context("AC-3 outgoing excess duration overflow")?;
        diagnostics.push(Ac3BranchTimingDiagnostic {
            outgoing_play_item: connection.outgoing_play_item,
            incoming_play_item: connection.incoming_play_item,
            outgoing_clip_id: outgoing.clip_id.clone(),
            incoming_clip_id: incoming.clip_id.clone(),
            connection_condition: connection.connection_condition,
            outgoing_out_time_45khz: outgoing.out_time_45khz,
            incoming_in_time_45khz: incoming.in_time_45khz,
            outgoing_previous: frame(outgoing_index, previous_index)?,
            outgoing_last: frame(outgoing_index, last_index)?,
            incoming_first: frame(incoming_index, 0)?,
            incoming_next: frame(incoming_index, 1)?,
            a_m_90khz_subticks: Some(a_m),
            b_n_90khz_subticks: Some(b_n),
            outgoing_excess_90khz_subticks: Some(outgoing_excess),
            incoming_excess_90khz_subticks: Some(b_n),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
            decision,
        });
    }
    Ok(diagnostics)
}

fn write_ac3_branch_timing_csv(
    diagnostics: &[Ac3BranchTimingDiagnostic],
    path: &Path,
) -> Result<()> {
    let mut csv = String::from(
        "outgoing_play_item,incoming_play_item,outgoing_clip_id,incoming_clip_id,connection_condition,out_time_45khz,in_time_45khz,frame_role,frame_index,source_offset,byte_len,pts_90khz_subticks,duration_90khz_subticks,selected_for_output,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,pts_provenance,pts_anchor_pes_index,pts_anchor_elementary_offset,pts_anchor_unwrapped_90khz,pts_anchor_frame_delta,a_m_90khz_subticks,b_n_90khz_subticks,outgoing_excess_90khz_subticks,incoming_excess_90khz_subticks,total_excess_before_90khz_subticks,total_excess_after_90khz_subticks,decision\n"
    );
    for d in diagnostics {
        for (role, f) in [
            ("outgoing_previous", &d.outgoing_previous),
            ("outgoing_last", &d.outgoing_last),
            ("incoming_first", &d.incoming_first),
            ("incoming_next", &d.incoming_next),
        ] {
            let fields: [String; 28] = [
                d.outgoing_play_item.to_string(),
                d.incoming_play_item.to_string(),
                csv_field(&d.outgoing_clip_id),
                csv_field(&d.incoming_clip_id),
                d.connection_condition.to_string(),
                d.outgoing_out_time_45khz.to_string(),
                d.incoming_in_time_45khz.to_string(),
                role.to_string(),
                f.frame_index.to_string(),
                f.source_offset.to_string(),
                f.byte_len.to_string(),
                f.pts_90khz_subticks.to_string(),
                f.duration_90khz_subticks.to_string(),
                f.selected_for_output.to_string(),
                f.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                csv_field(f.pts_provenance.as_deref().unwrap_or("")),
                f.pts_anchor_pes_index.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_elementary_offset.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_unwrapped_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_frame_delta.map(|v| v.to_string()).unwrap_or_default(),
                d.a_m_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.b_n_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.outgoing_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.incoming_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.total_excess_before_90khz_subticks.to_string(),
                d.total_excess_after_90khz_subticks.to_string(),
                csv_field(&d.decision),
            ];
            csv.push_str(&fields.join(","));
            csv.push('\n');
        }
    }
    fs::write(path, csv).with_context(|| format!("writing {}", path.display()))
}

/// Remove abandoned temporary work directories from earlier interrupted runs.
/// Only direct child directories with our private prefix are eligible for removal.
fn cleanup_stale_work_directories(output_dir: &Path) -> Result<usize> {
    let mut removed = 0usize;
    for entry in fs::read_dir(output_dir)
        .with_context(|| format!("listing output directory {}", output_dir.display()))?
    {
        let entry = entry.with_context(|| format!("reading entry in {}", output_dir.display()))?;
        let file_type = entry.file_type()
            .with_context(|| format!("checking {}", entry.path().display()))?;
        if file_type.is_dir()
            && entry.file_name().to_string_lossy().starts_with(".bd-thd-branch-work-")
        {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("removing stale working directory {}", entry.path().display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}


/// Build playlist-level candidate elementary streams for an explicitly selected MPLS.
/// Final assembled-stream validation runs by default; `skip_output_file_validation` opts out.
fn assembled_report_from_stream(
    report: &crate::PlaylistStreamWriterReport,
    play_item_count: usize,
    codec: &str,
) -> Result<AssembledTrackReport> {
    ensure!(report.selected_frame_count > 0, "{codec} streaming output contains no selected frames");
    ensure!(report.per_play_item_frame_counts.len() == play_item_count,
        "{codec} streaming report has {} PlayItem counts; expected {play_item_count}",
        report.per_play_item_frame_counts.len());
    ensure!(report.per_play_item_frame_counts.iter().all(|count| *count > 0),
        "{codec} streaming output has a PlayItem with no selected frames");
    ensure!(report.timeline_frame_count == report.selected_frame_count,
        "{codec} continuity report covers {} frames but output selected {}",
        report.timeline_frame_count, report.selected_frame_count);
    Ok(AssembledTrackReport {
        play_item_count,
        selected_frame_count: report.selected_frame_count,
        output_bytes: usize::try_from(report.output_bytes)
            .context("streamed output exceeds addressable report size")?,
        initial_offset_90khz_subticks: report.initial_offset_90khz_subticks
            .context("{codec} streaming output has no initial PTS")?,
        per_play_item_frame_counts: report.per_play_item_frame_counts.clone(),
        note: format!(
            "bounded playlist-wide streaming; selected compressed {codec} frames were written unchanged in playlist order after exact PES-anchor PTS mapping, IN/OUT trimming and PCM boundary selection"
        ),
    })
}

fn timeline_continuity_from_stream(
    report: &crate::PlaylistStreamWriterReport,
) -> TimelineContinuityCheck {
    TimelineContinuityCheck {
        frame_count: report.timeline_frame_count,
        gap_count: report.timeline_gap_count,
        overlap_count: report.timeline_overlap_count,
        pts_order_regression_count: report.timeline_pts_regression_count,
        largest_gap_subticks: report.largest_gap_90khz_subticks,
        largest_overlap_subticks: report.largest_overlap_90khz_subticks,
        status: if report.timeline_gap_count == 0 && report.timeline_overlap_count == 0
            && report.timeline_pts_regression_count == 0 {
            "passed".into()
        } else {
            "warning".into()
        },
    }
}

pub fn build_playlist_candidates(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    audio_layout: &str,
    skip_output_file_validation: bool,
) -> Result<PlaylistBuildReport> {
    build_playlist_candidates_with_strategy(
        disc_root, playlist, output_dir, audio_layout, skip_output_file_validation,
        FrameMatchingStrategy::Pcm,
    )
}

pub fn build_playlist_candidates_with_strategy(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    audio_layout: &str,
    skip_output_file_validation: bool,
    frame_matching_strategy: FrameMatchingStrategy,
) -> Result<PlaylistBuildReport> {
    ensure!(matches!(audio_layout, "separate" | "interleaved" | "both"),
        "invalid audio layout {audio_layout:?}; expected separate, interleaved, or both");
    let scan = scan_disc_folder(disc_root, playlist)?;
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating output directory {}", output_dir.display()))?;
    cleanup_stale_work_directories(output_dir)?;

    let output_timing_only = frame_matching_strategy == FrameMatchingStrategy::OutputTiming;
    let write_separate = output_timing_only || matches!(audio_layout, "separate" | "both");
    let write_interleaved = !output_timing_only && matches!(audio_layout, "interleaved" | "both");
    let play_item_count = scan.items.len();
    let stream_items = scan.items.iter().map(|item| {
        ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}",
            item.index, item.stream_path);
        ensure!(item.matched_truehd_pids.len() == 1,
            "PlayItem {} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
            item.index, item.clip_id, item.matched_truehd_pids.len());
        Ok(PlaylistStreamSourceItem {
            stream_path: item.stream_path.clone().into(),
            timing: PlayItemTiming {
                play_item_index: item.index,
                in_time_45khz: item.in_time_45khz,
                out_time_45khz: item.out_time_45khz,
            },
            clip_id: item.clip_id.clone(),
            connection_condition: Some(item.connection_condition),
            audio_pid: item.matched_truehd_pids[0],
            video_pid: None,
            video_coding_type: None,
        })
    }).collect::<Result<Vec<_>>>()?;
    let stream_plan = PlaylistStreamPlan::new_with_strategy(stream_items, frame_matching_strategy)
        .context("constructing playlist-wide streaming plan")?;

    // Observe the selected primary-video PID in the same transport traversal as
    // audio. The bounded worker performs native codec/PES analysis without a
    // second read of the physical M2TS sources.
    let video_timing_stream = crate::video_timing::VideoTimingPacketStream::new(
        &scan.items, None, None, None, false,
    )?;
    let mut video_item_start_offsets = Vec::with_capacity(scan.items.len());
    let mut video_logical_offset = 0u64;
    for item in &scan.items {
        video_item_start_offsets.push(video_logical_offset);
        video_logical_offset = video_logical_offset.checked_add(
            fs::metadata(&item.stream_path)
                .with_context(|| format!("reading video source length for {}", item.stream_path))?
                .len()
        ).context("playlist video source offset overflow")?;
    }
    let active_video_item = std::cell::Cell::new(0usize);
    let capture_video_transport_packet = |packet_offset: u64, packet: &[u8]| -> Result<()> {
        while video_item_start_offsets.get(active_video_item.get() + 1)
            .is_some_and(|start| *start <= packet_offset)
        {
            video_timing_stream.finish_item()?;
            active_video_item.set(active_video_item.get() + 1);
        }
        let item = &scan.items[active_video_item.get()];
        let Some(video_pid) = item.playlist_primary_video_pids.first().copied()
            .filter(|_| item.playlist_primary_video_pids.len() == 1
                && item.playlist_primary_video_coding_types.len() == 1)
        else { return Ok(()); };
        let sync_offset = match packet.len() {
            188 => 0, 192 => 4,
            other => anyhow::bail!("unexpected transport packet size {other}"),
        };
        let ts = &packet[sync_offset..];
        ensure!(ts.first() == Some(&0x47), "TS sync byte missing during process video routing");
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == video_pid { video_timing_stream.push_packet(packet)?; }
        Ok(())
    };

    // All requested layouts are produced from one demux/codec pass. The
    // interleaved mode also tees per-codec streams to temporary files so
    // TrueHD validation/repair and legacy report fields remain available.
    let truehd_output_path = output_dir.join("playlist.thd");
    let ac3_output_path = output_dir.join("playlist.ac3");
    let interleaved_output_path = output_dir.join("playlist.interleaved.thd");
    let mut truehd_temp = tempfile::NamedTempFile::new_in(output_dir)
        .context("creating temporary TrueHD output file")?;
    let mut ac3_temp = tempfile::NamedTempFile::new_in(output_dir)
        .context("creating temporary AC-3 output file")?;
    let mut interleaved_temp = if write_interleaved {
        Some(tempfile::NamedTempFile::new_in(output_dir)
            .context("creating temporary interleaved output file")?)
    } else {
        None
    };

    let (stream_report, interleaved_merge_report) = if write_interleaved {
        let interleaved_temp_ref = interleaved_temp.as_ref()
            .context("interleaved output temporary file was not created")?;
        let run = stream_plan.run_interleaved_with_separate_outputs_and_transport_packets(
            BufWriter::new(truehd_temp.reopen().context("reopening temporary TrueHD output")?),
            BufWriter::new(ac3_temp.reopen().context("reopening temporary AC-3 output")?),
            BufWriter::new(interleaved_temp_ref.reopen()
                .context("reopening temporary interleaved output")?),
            |_| Ok(()),
            capture_video_transport_packet,
        ).context("streaming playlist into separate/interleaved outputs and video analysis")?;
        let mut truehd_writer = run.truehd_output;
        let mut ac3_writer = run.ac3_output;
        let mut interleaved_writer = run.interleaved_output;
        truehd_writer.flush().context("flushing streamed TrueHD output")?;
        ac3_writer.flush().context("flushing streamed AC-3 output")?;
        interleaved_writer.flush().context("flushing streamed interleaved output")?;
        drop((truehd_writer, ac3_writer, interleaved_writer));
        truehd_temp.as_file().sync_all().context("syncing temporary TrueHD output")?;
        ac3_temp.as_file().sync_all().context("syncing temporary AC-3 output")?;
        interleaved_temp_ref.as_file().sync_all()
            .context("syncing temporary interleaved output")?;
        (run.report, Some(run.interleaved_merge))
    } else {
        let run = stream_plan.run_with_transport_packets(
            BufWriter::new(truehd_temp.reopen().context("reopening temporary TrueHD output")?),
            BufWriter::new(ac3_temp.reopen().context("reopening temporary AC-3 output")?),
            |_| Ok(()),
            capture_video_transport_packet,
        ).context("streaming playlist into separate codec outputs and video analysis")?;
        let mut truehd_writer = run.truehd_output;
        let mut ac3_writer = run.ac3_output;
        truehd_writer.flush().context("flushing streamed TrueHD output")?;
        ac3_writer.flush().context("flushing streamed AC-3 output")?;
        drop((truehd_writer, ac3_writer));
        truehd_temp.as_file().sync_all().context("syncing temporary TrueHD output")?;
        ac3_temp.as_file().sync_all().context("syncing temporary AC-3 output")?;
        (run.report, None)
    };
    // Finish any trailing logical PlayItems, then obtain the bounded native
    // video summary generated from the same source pass.
    for _ in active_video_item.get()..scan.items.len() {
        video_timing_stream.finish_item()?;
    }
    let video_timing_report = video_timing_stream.finish()
        .context("finishing same-pass native video frame analysis")?;
    let final_video_frame_count = video_timing_report.selected_video_frame_count;
    let final_video_duration_90khz_subticks = video_timing_report.play_items.iter().try_fold(0i64, |total, item| {
        if item.picture_units_are_frames != Some(true) { return None; }
        let count = item.selected_video_frame_count?;
        let duration = duration_for_frame_count(count, item.codec_frame_duration_90khz_subticks)?;
        total.checked_add(duration)
    });

    ensure!(stream_report.demux.pes_packets > 0,
        "playlist contains no PES packets for its selected TrueHD PID schedule");
    ensure!(stream_report.demux.continuity_errors == 0,
        "playlist audio PID schedule has {} transport continuity errors",
        stream_report.demux.continuity_errors);
    ensure!(stream_report.demux.transport_errors == 0,
        "playlist audio PID schedule has {} transport error indicators",
        stream_report.demux.transport_errors);

    let truehd_assembly_report = assembled_report_from_stream(
        &stream_report.truehd_writer, play_item_count, "TrueHD",
    )?;
    let ac3_counts = &stream_report.ac3_writer.per_play_item_frame_counts;
    ensure!(ac3_counts.len() == play_item_count,
        "streamed AC-3 writer did not report every PlayItem");
    let ac3_presence = if output_timing_only {
        false
    } else {
        let present = ac3_counts.first().is_some_and(|count| *count > 0);
        ensure!(ac3_counts.iter().all(|count| (*count > 0) == present),
            "AC-3 core presence differs between PlayItems; refusing to assemble an incomplete playlist AC-3 track");
        present
    };
    let (ac3_assembly_report, ac3_crc_valid) = if ac3_presence {
        (Some(assembled_report_from_stream(
            &stream_report.ac3_writer, play_item_count, "AC-3",
        )?), Some(true))
    } else {
        (None, None)
    };
    if write_interleaved {
        ensure!(ac3_presence,
            "interleaved output was requested, but the playlist has no AC-3 core");
        ensure!(interleaved_merge_report.is_some(),
            "interleaved output was requested but the streaming merge did not complete");
    }

    // Validate the selected TrueHD stream before publishing any requested file.
    let mut truehd_validation = if skip_output_file_validation {
        None
    } else {
        let mut validator = TrueHdStreamValidator::new_all_presentations()?;
        let mut file = fs::File::open(truehd_temp.path())
            .context("opening streamed TrueHD candidate for validation")?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer)
                .context("reading streamed TrueHD candidate for validation")?;
            if count == 0 { break; }
            validator.push_bytes(&buffer[..count])?;
        }
        Some(validator.finish())
    };
    let truehd_lossless_check_mismatches_before_repair =
        truehd_validation.as_ref().map(|report| report.lossless_check_mismatch_count);
    let mut truehd_repair_summary = None;
    if let Some(report) = &truehd_validation {
        ensure!(report.parse_errors == 0 && report.decode_errors == 0,
            "streamed TrueHD candidate did not pass parser/decoder audit ({} parse errors, {} decode/audit errors)",
            report.parse_errors, report.decode_errors);
    }
    if truehd_validation.as_ref().is_some_and(|report| report.lossless_check_mismatch_count > 0) {
        truehd_repair_summary = Some(
            repair_truehd_file(truehd_temp.path())
                .context("repairing TrueHD restart-header lossless checks")?
        );
        let mut final_validator = TrueHdStreamValidator::new_all_presentations()?;
        let mut repaired_file = fs::File::open(truehd_temp.path())
            .context("opening repaired TrueHD candidate for final validation")?;
        let mut validation_buffer = [0u8; 64 * 1024];
        loop {
            let count = repaired_file.read(&mut validation_buffer)
                .context("reading repaired TrueHD candidate for final validation")?;
            if count == 0 { break; }
            final_validator.push_bytes(&validation_buffer[..count])?;
        }
        let final_report = final_validator.finish();
        ensure!(final_report.parse_errors == 0 && final_report.decode_errors == 0,
            "repaired TrueHD output did not pass parser/decoder validation ({} parse errors, {} decode/audit errors)",
            final_report.parse_errors, final_report.decode_errors);
        ensure!(final_report.lossless_check_mismatch_count == 0,
            "repaired TrueHD output still has {} lossless-check mismatches",
            final_report.lossless_check_mismatch_count);
        truehd_validation = Some(final_report);
    }

    // Publish only after streaming, all codec checks, and TrueHD repair complete.
    if write_separate {
        truehd_temp.persist(&truehd_output_path)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing {}", truehd_output_path.display()))?;
        if ac3_presence {
            ac3_temp.persist(&ac3_output_path)
                .map_err(|error| error.error)
                .with_context(|| format!("publishing {}", ac3_output_path.display()))?;
        } else {
            drop(ac3_temp);
        }
    } else {
        drop(truehd_temp);
        drop(ac3_temp);
    }
    if let Some(temporary) = interleaved_temp.take() {
        temporary.persist(&interleaved_output_path)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing {}", interleaved_output_path.display()))?;
    }

    let truehd_timeline_continuity = timeline_continuity_from_stream(&stream_report.truehd_writer);
    let ac3_timeline_continuity = ac3_presence.then(||
        timeline_continuity_from_stream(&stream_report.ac3_writer)
    );
    let ac3_decode_check = if write_separate && ac3_presence {
        Some(decode_ac3_natively(&ac3_output_path))
    } else {
        None
    };

    let truehd_output = write_separate.then(|| truehd_output_path.display().to_string());
    let ac3_output = if write_separate && ac3_presence {
        Some(ac3_output_path.display().to_string())
    } else {
        None
    };
    let interleaved_output = interleaved_merge_report.as_ref()
        .map(|_| interleaved_output_path.display().to_string());

    Ok(PlaylistBuildReport {
        disc_scan: scan,
        audio_layout: if output_timing_only { "truehd-only".to_string() } else { audio_layout.to_string() },
        frame_matching_strategy,
        truehd_output,
        ac3_output,
        interleaved_output,
        duplicate_truehd_aus_removed: stream_report.truehd_writer.dropped_frame_count,
        duplicate_ac3_frames_removed: if ac3_presence {
            stream_report.ac3_writer.dropped_frame_count
        } else {
            0
        },
        truehd_assembly: truehd_assembly_report,
        ac3_assembly: ac3_assembly_report,
        truehd_inspection_performed: truehd_validation.is_some(),
        output_file_validation_skipped: skip_output_file_validation,
        truehd_parse_errors: truehd_validation.as_ref().map(|report| report.parse_errors),
        truehd_decode_errors: truehd_validation.as_ref().map(|report| report.decode_errors),
        truehd_lossless_check_count: truehd_validation.as_ref().map(|report| report.lossless_check_count),
        truehd_lossless_check_mismatch_count: truehd_validation.as_ref().map(|report| report.lossless_check_mismatch_count),
        truehd_lossless_check_mismatches_before_repair,
        truehd_restart_headers_repaired: truehd_repair_summary.as_ref().map(|report| report.restart_headers_patched),
        truehd_substreams_reintegrity_updated: truehd_repair_summary.as_ref().map(|report| report.substreams_reintegrity_updated),
        ac3_crc_valid,
        ac3_decode_check,
        truehd_timeline_continuity,
        ac3_timeline_continuity,
        final_video_frame_count,
        final_video_duration_90khz_subticks,
        final_truehd_frame_count: stream_report.truehd_writer.selected_frame_count,
        final_truehd_duration_90khz_subticks: stream_report.truehd_writer.selected_duration_90khz_subticks,
        final_ac3_frame_count: ac3_presence.then_some(stream_report.ac3_writer.selected_frame_count),
        final_ac3_duration_90khz_subticks: ac3_presence.then_some(stream_report.ac3_writer.selected_duration_90khz_subticks).flatten(),
        warning: if output_timing_only {
            "WARNING: --frame-matching output-timing produces a TrueHD-only elementary stream. The requested --audio-layout is ignored and no AC-3 output is generated. AUs marked as duplicate-time by the native TrueHD decoder are excluded, except the first trimmed AU which has no preceding trimmed AU; false or unavailable decoder flags are retained.".to_string()
        } else {
            "PCM matching is applied independently to TrueHD and AC-3 boundary pairs. Retained compressed frame/AU bytes and embedded timing fields are not retimed. AC-3 boundary PCM is decoded with a fresh decoder per frame; reference-disc and player interoperability have not yet been validated.".to_string()
        },
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayItemTrueHdExtractorErrorDiagnostic {
    pub play_item_index: usize,
    pub clip_id: String,
    pub event: crate::mixed_split::TrueHdExtractorErrorEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatcherFrameDecision {
    pub play_item_index: usize,
    pub clip_id: String,
    pub source_offset: u64,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub physical_sources: Vec<crate::stream_processor::PhysicalSourceSpan>,
    pub duration_90khz_subticks: Option<i64>,
    pub disposition: String,
    pub reason: String,
    pub major_sync: Option<bool>,
    pub truehd_decoder_duplicate: Option<bool>,
    pub truehd_input_timing_16: Option<u16>,
    pub truehd_restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub effective_output_timing_16: Option<u16>,
    pub effective_output_timing_source: Option<String>,
    pub pcm_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct FrameMatcherOutputEstimate {
    /// Number of distinct trimmed frames this strategy would exclude.
    pub excluded_frame_count: usize,
    /// Number of frames that would remain after this strategy's decisions.
    pub output_frame_count: usize,
    /// Sum of retained frame durations; unavailable if any required duration is unknown.
    pub output_duration_90khz_subticks: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FrameMatcherSummary {
    pub boundary_comparisons: usize,
    pub duplicate_candidates: usize,
    pub no_duplicate_identified: usize,
    pub removed_outgoing_frames: usize,
    pub removed_incoming_frames: usize,
    pub retained_outgoing_frames: usize,
    pub retained_incoming_frames: usize,
    pub retained_for_sync_safety: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MatcherExclusionSummary {
    pub excluded_frame_count: usize,
    pub excluded_duration_90khz_subticks: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DecoderDuplicateSummary {
    pub aus_examined: usize,
    pub decoder_flag_true: usize,
    pub excluded_after_safety_checks: usize,
    pub retained_for_safety_checks: usize,
    pub retained_flag_false: usize,
    pub retained_flag_unavailable: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecoderDuplicateAuDiagnostic {
    pub play_item_index: usize,
    pub clip_id: String,
    pub source_offset: u64,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub physical_sources: Vec<crate::stream_processor::PhysicalSourceSpan>,
    pub duration_90khz_subticks: Option<i64>,
    pub decoder_duplicate: Option<bool>,
    pub major_sync: Option<bool>,
    pub input_timing_16: Option<u16>,
    pub restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub effective_output_timing_16: Option<u16>,
    pub disposition: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameMatchingBoundaryDiagnostic {
    pub codec: String,
    pub outgoing_play_item_index: usize,
    pub incoming_play_item_index: usize,
    pub pcm: Vec<MatcherFrameDecision>,
    /// Parser residual fingerprint comparison; None for AC-3 or when disabled.
    #[serde(default)]
    pub parser_signature: Option<ParserSignatureBoundaryComparison>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParserSignatureBoundaryComparison {
    /// match, mismatch, incoming_not_decoder_duplicate, incoming_not_selected_for_drop,
    /// output_timing_pair_mismatch, output_timing_pair_unavailable, or unavailable.
    pub status: String,
    pub outgoing_source_offset: u64,
    pub incoming_source_offset: u64,
    pub incoming_decoder_duplicate: Option<bool>,
    #[serde(default)]
    pub incoming_selected_for_drop: Option<bool>,
    #[serde(default)]
    pub incoming_selection_reason: Option<String>,
    pub outgoing_effective_output_timing_16: Option<u16>,
    pub incoming_effective_output_timing_16: Option<u16>,
    #[serde(default)]
    pub timing_pair_matches: Option<bool>,
    pub outgoing: Option<crate::TrueHdParserSignature>,
    pub incoming: Option<crate::TrueHdParserSignature>,
    #[serde(default)]
    pub canonical_residual_matches: Option<bool>,
    #[serde(default)]
    pub bypassed_lsb_matches: Option<bool>,
    #[serde(default)]
    pub restart_configuration_matches: Option<bool>,
    #[serde(default)]
    pub block_layout_matches: Option<bool>,
    #[serde(default)]
    pub decoded_pcm_matches: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FrameMatchingDiagnostics {
    pub pcm_truehd: FrameMatcherSummary,
    pub pcm_ac3: FrameMatcherSummary,
    pub pcm_truehd_exclusions: MatcherExclusionSummary,
    pub pcm_ac3_exclusions: MatcherExclusionSummary,
    pub output_timing_truehd: DecoderDuplicateSummary,
    pub output_timing_truehd_exclusions: MatcherExclusionSummary,
    pub output_timing_truehd_dropped_aus: Vec<DecoderDuplicateAuDiagnostic>,
    pub output_timing_truehd_retained_for_safety_aus: Vec<DecoderDuplicateAuDiagnostic>,
    #[serde(default)]
    pub truehd_parser_signatures_enabled: bool,
    pub boundaries: Vec<FrameMatchingBoundaryDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistTimingReport {
    pub play_item_count: usize,
    /// all: diagnostics evaluate every implemented strategy in one source pass.
    pub frame_matching_strategy: String,
    pub frame_matching_diagnostics: FrameMatchingDiagnostics,
    pub frame_matching_json: String,
    pub pcm_truehd_output: FrameMatcherOutputEstimate,
    pub output_timing_truehd_output: FrameMatcherOutputEstimate,
    pub pcm_ac3_output: FrameMatcherOutputEstimate,
    pub truehd_access_unit_count: usize,
    pub ac3_frame_count: usize,
    pub truehd_trimmed_access_unit_count: usize,
    pub ac3_trimmed_frame_count: usize,
    pub truehd_extracted_duration_90khz_subticks: Option<i64>,
    pub ac3_extracted_duration_90khz_subticks: Option<i64>,
    pub truehd_trimmed_duration_90khz_subticks: Option<i64>,
    pub ac3_trimmed_duration_90khz_subticks: Option<i64>,
    pub truehd_representative_frame_duration_90khz_subticks: Option<i64>,
    pub ac3_representative_frame_duration_90khz_subticks: Option<i64>,
    pub truehd_output_duration_90khz_subticks: Option<i64>,
    pub ac3_output_duration_90khz_subticks: Option<i64>,
    pub video_extracted_frame_count: Option<usize>,
    /// Codec-defined fixed picture duration multiplied by extracted/eligible picture counts.
    pub video_extracted_duration_90khz_subticks: Option<i64>,
    /// Codec-defined fixed picture duration multiplied by playlist-eligible picture counts.
    pub video_selected_duration_90khz_subticks: Option<i64>,
    /// Explains the codec-derived basis, or why codec-duration totals are unavailable.
    pub video_duration_basis: String,
    pub truehd_frame_provenance: FrameProvenanceSummary,
    pub ac3_frame_provenance: FrameProvenanceSummary,
    pub duplicate_truehd_aus_removed: usize,
    pub duplicate_ac3_frames_removed: usize,
    pub ac3_pcm_boundary_json: String,
    pub ac3_branch_timing_json: String,
    pub ac3_branch_timing_csv: String,
    pub truehd_extractor_errors: usize,
    pub truehd_extractor_error_json: String,
    pub truehd_extractor_error_events: Vec<PlayItemTrueHdExtractorErrorDiagnostic>,
    pub truehd_extractor_error_events_omitted: usize,
    pub truehd_parse_errors: usize,
    pub truehd_decode_errors: usize,
    pub pusi_prefix_play_items: Vec<PusiPrefixPlayItemDiagnostic>,
    pub pusi_prefix_json: String,
    pub pusi_prefix_csv: String,
    pub frame_provenance_json: String,
    /// Complete MPLS-trimmed native-parser frame count; absent if picture timing is incomplete.
    pub video_frame_count: Option<usize>,
    /// Optional independent FFmpeg decoder count across the selected MPLS intervals.
    pub video_decoder_frame_count: Option<usize>,
    /// not_requested, match, mismatch, ffmpeg_not_installed, or decoder_validation_incomplete.
    pub video_decoder_validation_status: String,
    /// Coded-picture access units with exact PES PTS anchors inside MPLS IN/OUT ranges.
    pub video_timestamp_anchored_picture_count: usize,
    pub video_timing_json: String,
    pub video_timing_boundaries_csv: String,
    pub video_timing_pes_csv: String,
    pub video_timing_access_units_csv: String,
    pub audio_timing_json: String,
    pub audio_timing_csv: String,
    pub audio_selection_json: String,
    pub truehd_branch_timing_json: String,
    pub truehd_branch_timing_csv: String,
    pub truehd_pcm_boundary_json: String,
    pub truehd_internal_timing_json: String,
    pub truehd_internal_timing_csv: String,
    pub truehd_internal_boundaries_csv: String,
    pub av_boundaries_json: String,
}

/// Collect timing reports directly from the source M2TS clips.
/// Unlike `process`, this does not materialize user-facing .thd/.ac3 files,
/// split JSON sidecars, or assemble/validate playlist output tracks. Temporary
/// elementary payload spools are removed automatically when diagnostics finish.
pub fn build_playlist_timing_diagnostics(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_options(disc_root, playlist, output_dir, false)
}

/// Collect playlist timing diagnostics, optionally including every TrueHD AU's
/// internal clock metadata in the JSON and CSV reports.
pub fn build_playlist_timing_diagnostics_with_options(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    full_truehd_internal_timing: bool,
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_report_options(
        disc_root, playlist, output_dir,
        full_truehd_internal_timing, full_truehd_internal_timing, false,
    )
}

/// Collect diagnostics with explicit controls for expensive, high-volume reports.
/// Internal TrueHD reports are absent by default; boundary-only output can be
/// requested separately from the full per-AU dump. The all-frame audio CSV is
/// independently opt-in.
pub fn build_playlist_timing_diagnostics_with_report_options(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_decoder_validation(
        disc_root, playlist, output_dir, include_truehd_internal_timing,
        full_truehd_internal_timing, full_audio_timing, false,
    )
}

/// Collect diagnostics with optional independent FFmpeg decoding of each
/// selected primary-video PID over its exact MPLS IN/OUT interval.
pub fn build_playlist_timing_diagnostics_with_decoder_validation(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
    decoder_video_validation: bool,
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_boundary_capture(
        disc_root, playlist, output_dir, include_truehd_internal_timing,
        full_truehd_internal_timing, full_audio_timing, decoder_video_validation, None,
    )
}

/// Backwards-compatible single-boundary capture wrapper.
pub fn build_playlist_timing_diagnostics_with_boundary_capture(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
    decoder_video_validation: bool,
    boundary_capture_outgoing: Option<usize>,
) -> Result<PlaylistTimingReport> {
    let boundaries = boundary_capture_outgoing.into_iter().collect::<Vec<_>>();
    build_playlist_timing_diagnostics_with_boundary_captures(
        disc_root, playlist, output_dir, include_truehd_internal_timing,
        full_truehd_internal_timing, full_audio_timing, decoder_video_validation, &boundaries,
    )
}

/// Return the connection condition belonging to the incoming PlayItem at a
/// requested one-based outgoing boundary. MPLS stores the connection condition
/// on the incoming PlayItem, so the zero-based slice index is `outgoing`.
fn boundary_capture_connection_condition(
    connection_conditions: &[u8],
    outgoing_play_item: usize,
) -> Option<u8> {
    if outgoing_play_item == 0 {
        return None;
    }
    connection_conditions.get(outgoing_play_item).copied()
}

/// Collect diagnostics and optionally export AU-aligned captures for multiple adjacent joins.
/// All requested joins are captured during the same playlist source pass.
pub fn build_playlist_timing_diagnostics_with_boundary_captures(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
    decoder_video_validation: bool,
    boundary_capture_outgoing: &[usize],
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_strategy_and_boundary_captures(
        disc_root, playlist, output_dir, include_truehd_internal_timing,
        full_truehd_internal_timing, full_audio_timing, decoder_video_validation,
        FrameMatchingStrategy::Pcm, boundary_capture_outgoing,
    )
}

/// Diagnose using the same selected matching strategy as process. The shared
/// playlist selector remains the sole source of keep/drop decisions.
/// Collect the standard diagnostic reports without the optional parser residual fingerprint pass.
pub fn build_playlist_timing_diagnostics_with_strategy_and_boundary_captures(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
    decoder_video_validation: bool,
    frame_matching_strategy: FrameMatchingStrategy,
    boundary_capture_outgoing: &[usize],
) -> Result<PlaylistTimingReport> {
    build_playlist_timing_diagnostics_with_strategy_and_boundary_captures_and_parser_signatures(
        disc_root, playlist, output_dir, include_truehd_internal_timing,
        full_truehd_internal_timing, full_audio_timing, decoder_video_validation,
        frame_matching_strategy, boundary_capture_outgoing, false,
    )
}

pub fn build_playlist_timing_diagnostics_with_strategy_and_boundary_captures_and_parser_signatures(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    include_truehd_internal_timing: bool,
    full_truehd_internal_timing: bool,
    full_audio_timing: bool,
    decoder_video_validation: bool,
    _frame_matching_strategy: FrameMatchingStrategy,
    boundary_capture_outgoing: &[usize],
    truehd_parser_signatures: bool,
) -> Result<PlaylistTimingReport> {
    let scan = scan_disc_folder(disc_root, playlist)?;
    let connection_conditions = scan.items.iter()
        .map(|item| item.connection_condition)
        .collect::<Vec<_>>();
    let mut boundary_capture_outgoing = boundary_capture_outgoing.to_vec();
    boundary_capture_outgoing.sort_unstable();
    boundary_capture_outgoing.dedup();
    for &outgoing in &boundary_capture_outgoing {
        anyhow::ensure!(outgoing > 0 && outgoing < scan.items.len(),
            "boundary capture outgoing PlayItem must be between 1 and {} (a following PlayItem is required); got {outgoing}",
            scan.items.len().saturating_sub(1));
        anyhow::ensure!(matches!(
            boundary_capture_connection_condition(&connection_conditions, outgoing),
            Some(5 | 6)
        ),
            "boundary capture requires a supported seamless connection after PlayItem {outgoing}");
    }
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating timing output directory {}", output_dir.display()))?;

    let video_timing_json_path = output_dir.join("video-timing.json");
    let video_timing_csv_path = output_dir.join("video-timing-boundaries.csv");
    let video_timing_pes_csv_path = output_dir.join("video-timing-pes.csv");
    let video_timing_access_units_csv_path = output_dir.join("video-timing-access-units.csv");
    let video_mpls_trimming_csv_path = output_dir.join("video-mpls-trimming.csv");
    let audio_mpls_trimming_csv_path = output_dir.join("audio-mpls-trimming.csv");
    let audio_timing_csv_path = output_dir.join("audio-timing.csv");
    let audio_timing_stream_file = if full_audio_timing {
        Some(tempfile::NamedTempFile::new_in(output_dir)
            .context("creating streamed audio timing metadata scratch file")?)
    } else {
        None
    };
    let frame_matching_json_path = output_dir.join("frame-matching.json");
    let truehd_internal_timing_json_path = output_dir.join("truehd-internal-timing.json");
    let truehd_internal_timing_csv_path = output_dir.join("truehd-internal-timing.csv");
    let truehd_internal_boundaries_csv_path = output_dir.join("truehd-internal-boundaries.csv");

    if !include_truehd_internal_timing {
        remove_optional_report_if_present(&truehd_internal_timing_json_path)?;
        remove_optional_report_if_present(&truehd_internal_timing_csv_path)?;
        remove_optional_report_if_present(&truehd_internal_boundaries_csv_path)?;
    }
    if !full_audio_timing {
        remove_optional_report_if_present(&audio_timing_csv_path)?;
    }
    // Remove stale output from versions that emitted one record per PES/frame.
    remove_optional_report_if_present(&output_dir.join("audio-source-provenance.jsonl"))?;

    let mut truehd_internal_timing_writer = if include_truehd_internal_timing {
        Some(crate::truehd_internal_timing::TrueHdInternalTimingWriter::new(
            &truehd_internal_timing_json_path,
            &truehd_internal_timing_csv_path,
            &truehd_internal_boundaries_csv_path,
            full_truehd_internal_timing,
        )?)
    } else {
        None
    };

    // Both diagnostic observers and the PES event callback feed one compact
    // collector. Frame payloads/PCM are copied only into bounded boundary
    // windows; per-AU timing metadata is streamed to temporary files.
    let audio_timing_writer = audio_timing_stream_file.as_ref()
        .map(|file| file.reopen()
            .context("opening audio timing metadata scratch file")
            .map(BufWriter::new))
        .transpose()?;
    // Compact timing diagnostics retain only bounded boundary AU records in
    // memory. The scratch spool is reserved for the explicitly requested full
    // per-AU report, where retaining every record would be unbounded.
    let truehd_internal_timing_spool = if full_truehd_internal_timing {
        Some(tempfile::NamedTempFile::new_in(output_dir)
            .context("creating full TrueHD internal-timing metadata scratch file")?)
    } else {
        None
    };
    let capture = Rc::new(RefCell::new(
        PlaylistDiagnosticCapture::new(
            &scan.items, audio_timing_writer,
            include_truehd_internal_timing, truehd_internal_timing_spool,
            &boundary_capture_outgoing, truehd_parser_signatures,
        )?
    ));
    {
        let file = fs::File::create(&audio_mpls_trimming_csv_path)
            .with_context(|| format!("creating {}", audio_mpls_trimming_csv_path.display()))?;
        let mut writer = BufWriter::new(file);
        writeln!(writer, "record_type,stream,play_item_index,clip_id,reason,pts_local_90khz_subticks,duration_90khz_subticks,mpls_in_time_45khz,mpls_out_time_45khz,source_file,elementary_start,elementary_end,physical_source_spans,before_in,after_out,retained,input_frames")?;
        capture.borrow_mut().mpls_trimming_writer = Some(writer);
    }
    let stream_items = scan.items.iter().map(|item| {
        ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}",
            item.index, item.stream_path);
        ensure!(item.matched_truehd_pids.len() == 1,
            "PlayItem {} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
            item.index, item.clip_id, item.matched_truehd_pids.len());
        Ok(PlaylistStreamSourceItem {
            stream_path: item.stream_path.clone().into(),
            timing: PlayItemTiming {
                play_item_index: item.index,
                in_time_45khz: item.in_time_45khz,
                out_time_45khz: item.out_time_45khz,
            },
            clip_id: item.clip_id.clone(),
            connection_condition: Some(item.connection_condition),
            audio_pid: item.matched_truehd_pids[0],
            video_pid: (item.playlist_primary_video_pids.len() == 1)
                .then_some(item.playlist_primary_video_pids[0]),
            video_coding_type: (item.playlist_primary_video_coding_types.len() == 1)
                .then_some(item.playlist_primary_video_coding_types[0]),
        })
    }).collect::<Result<Vec<_>>>()?;
    let stream_plan = PlaylistStreamPlan::new_with_strategy(stream_items, FrameMatchingStrategy::Pcm)
        .context("constructing authoritative diagnostic streaming plan")?;

    // Route selected primary-video packets from the same shared source pass
    // into a bounded incremental TS/PES and codec-scanning pipeline. Each
    // logical PlayItem gets a separate scanner, including repeated clip paths.
    let video_timing_stream = crate::video_timing::VideoTimingPacketStream::new(
        &scan.items,
        Some(&video_timing_pes_csv_path),
        Some(&video_timing_access_units_csv_path),
        Some(&video_mpls_trimming_csv_path),
        decoder_video_validation,
    )?;
    let mut video_item_start_offsets = Vec::with_capacity(scan.items.len());
    let mut video_logical_offset = 0u64;
    for item in &scan.items {
        video_item_start_offsets.push(video_logical_offset);
        video_logical_offset = video_logical_offset.checked_add(
            fs::metadata(&item.stream_path)
                .with_context(|| format!("reading video source length for {}", item.stream_path))?
                .len()
        ).context("playlist video source offset overflow")?;
    }
    let mut active_video_item = 0usize;
    let mut capture_video_transport_packet = |packet_offset: u64, packet: &[u8]| -> Result<()> {
        while video_item_start_offsets.get(active_video_item + 1)
            .is_some_and(|start| *start <= packet_offset)
        {
            video_timing_stream.finish_item()?;
            active_video_item += 1;
        }
        let item = &scan.items[active_video_item];
        let Some(video_pid) = item.playlist_primary_video_pids
            .first().copied().filter(|_| item.playlist_primary_video_pids.len() == 1
                && item.playlist_primary_video_coding_types.len() == 1)
        else {
            return Ok(());
        };
        let sync_offset = match packet.len() {
            188 => 0,
            192 => 4,
            other => anyhow::bail!("unexpected transport packet size {other}"),
        };
        let ts = &packet[sync_offset..];
        ensure!(ts.first() == Some(&0x47), "TS sync byte missing during shared video routing");
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == video_pid {
            video_timing_stream.push_packet(packet)?;
        }
        Ok(())
    };
    let event_capture = Rc::clone(&capture);
    let stream_report = stream_plan.run_observed_with_transport_packets_and_parser_signatures(
        PlaylistDiagnosticObserver(Rc::clone(&capture)),
        PlaylistDiagnosticObserver(Rc::clone(&capture)),
        move |event| event_capture.borrow_mut().observe_pes_event(event),
        &mut capture_video_transport_packet,
        truehd_parser_signatures,
    ).context("running authoritative playlist audio/video transport diagnostics")?;
    drop(capture_video_transport_packet);
    // Close the final item and any trailing empty logical items. This also
    // ensures the worker finalises each codec scanner at the correct boundary.
    for _ in active_video_item..scan.items.len() {
        video_timing_stream.finish_item()?;
    }
    let video_timing = finish_video_before_audio_validation(
        || video_timing_stream.finish(),
        || capture.borrow_mut().finish(),
    )?;
    ensure!(stream_report.demux.continuity_errors == 0,
        "playlist audio PID schedule has {} transport continuity errors",
        stream_report.demux.continuity_errors);
    ensure!(stream_report.demux.transport_errors == 0,
        "playlist audio PID schedule has {} transport error indicators",
        stream_report.demux.transport_errors);
    let (truehd_extracted_duration, ac3_extracted_duration,
        truehd_trimmed_duration, ac3_trimmed_duration, frame_matching_diagnostics) = {
        let captured = capture.borrow();
        let truehd_extracted = captured.duration_total(StreamCodec::TrueHd, false).map(i128::from);
        let ac3_extracted = captured.duration_total(StreamCodec::Ac3, false).map(i128::from);
        let truehd_trimmed = captured.duration_total(StreamCodec::TrueHd, true).map(i128::from);
        let ac3_trimmed = captured.duration_total(StreamCodec::Ac3, true).map(i128::from);
        let diagnostics = captured.frame_matching_diagnostics();
        (truehd_extracted, ac3_extracted, truehd_trimmed, ac3_trimmed, diagnostics)
    };
    crate::write_json(&frame_matching_diagnostics, &frame_matching_json_path)?;
    let boundary_captures = std::mem::take(&mut capture.borrow_mut().boundary_captures);
    for boundary_capture in boundary_captures {
        boundary_capture.write_archive(&scan.items, output_dir, playlist)?;
    }
    let (truehd_internal_timing_spool, truehd_internal_item_ranges, truehd_internal_edge_records) =
        capture.borrow_mut().take_truehd_internal_timing_capture();

    let mut truehd_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_timelines = Vec::with_capacity(scan.items.len());
    let mut truehd_pcm_edges = Vec::with_capacity(scan.items.len());
    let mut ac3_pcm_edges = Vec::with_capacity(scan.items.len());
    let mut play_item_reports = Vec::with_capacity(scan.items.len());
    let mut ac3_presence: Option<bool> = None;
    let mut truehd_access_unit_count = 0usize;
    let mut ac3_frame_count = 0usize;
    let mut truehd_trimmed_access_unit_count = 0usize;
    let mut ac3_trimmed_frame_count = 0usize;
    let mut truehd_frame_provenance = FrameProvenanceSummary::default();
    let mut ac3_frame_provenance = FrameProvenanceSummary::default();
    let mut pusi_prefix_play_items;
    let mut selection_decisions;
    let mut truehd_recent_filtered_items = Vec::new();
    let mut elementary_bases = Vec::new();
    let mut truehd_decision_count = 0usize;
    let mut ac3_decision_count = 0usize;

    {
        let mut captured = capture.borrow_mut();
        pusi_prefix_play_items = captured.pusi_prefix.clone();
        truehd_frame_provenance = captured.truehd_frame_provenance.clone();
        ac3_frame_provenance = captured.ac3_frame_provenance.clone();
        selection_decisions = captured.decisions.clone();
        truehd_recent_filtered_items = captured.truehd_recent_filtered_items.clone();
        elementary_bases = captured.elementary_bases.clone();
        truehd_decision_count = captured.truehd_decision_count;
        ac3_decision_count = captured.ac3_decision_count;
        for (index, item) in scan.items.iter().enumerate() {
            let item_capture = &mut captured.item_captures[index];
            truehd_access_unit_count = truehd_access_unit_count
                .saturating_add(item_capture.truehd_all_frames);
            ac3_frame_count = ac3_frame_count.saturating_add(item_capture.ac3_all_frames);
            truehd_trimmed_access_unit_count = truehd_trimmed_access_unit_count
                .saturating_add(item_capture.truehd_trimmed_frames);
            ac3_trimmed_frame_count = ac3_trimmed_frame_count
                .saturating_add(item_capture.ac3_trimmed_frames);

            let has_ac3 = item_capture.ac3_all_frames > 0;
            if let Some(previous) = ac3_presence {
                ensure!(previous == has_ac3,
                    "AC-3 core presence differs between PlayItems; timing report cannot describe a complete playlist AC-3 track");
            } else {
                ac3_presence = Some(has_ac3);
            }

            let mut truehd_timeline = truehd_timeline_from_compact_frames(
                &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                &item_capture.truehd_timeline_edges,
            ).context("building streamed TrueHD timing timeline")?;
            truehd_timeline.play_item_index = Some(item.index);
            truehd_timeline.connection_condition = Some(item.connection_condition);
            truehd_timeline.source_path = Some(item.stream_path.clone().into());

            let mut ac3_timeline = if has_ac3 {
                let mut timeline = ac3_timeline_from_frames(
                    &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                    &item_capture.ac3_candidates,
                ).context("building streamed AC-3 timing timeline")?;
                timeline.play_item_index = Some(item.index);
                timeline.frame_count = item_capture.ac3_trimmed_frames;
                timeline.connection_condition = Some(item.connection_condition);
                timeline.source_path = Some(item.stream_path.clone().into());
                Some(timeline)
            } else {
                None
            };

            truehd_timeline.frame_count = item_capture.truehd_trimmed_frames;
            let truehd_timeline_frames = truehd_timeline.frame_count;
            let ac3_timeline_frames = ac3_timeline.as_ref().map_or(0, |timeline| timeline.frame_count);
            truehd_pcm_edges.push(std::mem::take(&mut item_capture.truehd_pcm_first));
            ac3_pcm_edges.push(std::mem::take(&mut item_capture.ac3_pcm_first));
            truehd_timelines.push(truehd_timeline);
            if let Some(timeline) = ac3_timeline.take() {
                ac3_timelines.push(timeline);
            } else {
                // Keep one empty timeline per PlayItem so the codec arrays stay aligned.
                ac3_timelines.push(crate::PlayItemAudioTimeline {
                    clip_id: item.clip_id.clone(),
                    play_item_index: Some(item.index),
                    connection_condition: Some(item.connection_condition),
                    source_path: Some(item.stream_path.clone().into()),
                    in_time_45khz: item.in_time_45khz,
                    out_time_45khz: item.out_time_45khz,
                    frame_count: 0,
                    frames: Vec::new(),
                });
            }

            play_item_reports.push(BuiltPlayItemReport {
                play_item_index: item.index,
                clip_id: item.clip_id.clone(),
                connection_condition: item.connection_condition,
                pid: item.matched_truehd_pids[0],
                truehd_frames: item_capture.truehd_all_frames,
                ac3_frames: item_capture.ac3_all_frames,
                truehd_timeline_frames,
                ac3_timeline_frames,
            });
        }
    }

    let video_frame_count = video_timing.selected_video_frame_count;
    let video_extracted_frame_count = if video_timing.play_items.iter().all(|item|
        item.picture_units_are_frames == Some(true) && item.whole_clip_video_access_unit_count.is_some()
    ) {
        Some(video_timing.play_items.iter().map(|item|
            item.whole_clip_video_access_unit_count.unwrap_or(0) as usize
        ).sum())
    } else { None };
    let video_extracted_duration = video_timing.play_items.iter().try_fold(0i128, |total, item| {
        if item.picture_units_are_frames != Some(true) { return None; }
        let count = usize::try_from(item.whole_clip_video_access_unit_count?).ok()?;
        let duration = duration_for_frame_count(count, item.codec_frame_duration_90khz_subticks)?;
        total.checked_add(i128::from(duration))
    });
    let video_selected_duration = video_timing.play_items.iter().try_fold(0i128, |total, item| {
        if item.picture_units_are_frames != Some(true) { return None; }
        let count = item.selected_video_frame_count?;
        let duration = duration_for_frame_count(count, item.codec_frame_duration_90khz_subticks)?;
        total.checked_add(i128::from(duration))
    });
    let video_timestamp_anchored_picture_count = video_timing.timestamp_anchored_picture_count;
    let video_decoder_frame_count = video_timing.decoder_selected_frame_count
        .and_then(|count| usize::try_from(count).ok());
    let video_decoder_validation_status = video_timing.decoder_validation_status.clone();
    crate::write_json(&video_timing, &video_timing_json_path)?;
    crate::video_timing::write_boundaries_csv(&video_timing, &video_timing_csv_path)?;

    let truehd_extractor_errors = stream_report.truehd.extractor_errors;
    let truehd_parse_errors = stream_report.truehd.parse_errors;
    let truehd_decode_errors = stream_report.truehd.decode_errors;
    let mut truehd_extractor_error_events = Vec::<PlayItemTrueHdExtractorErrorDiagnostic>::new();
    let mut truehd_extractor_error_events_omitted = stream_report.truehd.extractor_error_events_omitted;
    for event in &stream_report.truehd.extractor_error_events {
        let source_au = truehd_recent_filtered_items.iter().enumerate().find_map(|(item_index, recent)| {
            recent.iter().find(|(filtered_offset, _, byte_len)|
                filtered_offset.saturating_add(*byte_len) == event.last_complete_au_end_offset
            ).map(|(_, source_offset, byte_len)| (item_index, *source_offset, *byte_len))
        });
        if let Some((item_index, source_offset, byte_len)) = source_au {
            let mut mapped_event = event.clone();
            mapped_event.last_complete_source_end_offset = Some(
                usize::try_from(source_offset.saturating_add(byte_len as u64))
                    .context("mapped TrueHD extractor source offset exceeds usize")?
            );
            truehd_extractor_error_events.push(PlayItemTrueHdExtractorErrorDiagnostic {
                play_item_index: scan.items[item_index].index,
                clip_id: scan.items[item_index].clip_id.clone(),
                event: mapped_event,
            });
        } else {
            truehd_extractor_error_events_omitted =
                truehd_extractor_error_events_omitted.saturating_add(1);
        }
    }

    // Selection decisions come only from the shared selector. There is no
    // second PCM comparison or legacy per-PlayItem selection pass here.
    let mut truehd_plan = initial_pcm_selection_plan(&truehd_timelines)?;
    let duplicate_truehd_aus_removed = apply_stream_selection_decisions(
        &truehd_timelines, &mut truehd_plan, &selection_decisions, StreamCodec::TrueHd,
        &elementary_bases, truehd_decision_count,
    )?;

    let (ac3_plan, duplicate_ac3_frames_removed) = if ac3_presence.unwrap_or(false) {
        let mut plan = initial_pcm_selection_plan(&ac3_timelines)?;
        let removed = apply_stream_selection_decisions(
            &ac3_timelines, &mut plan, &selection_decisions, StreamCodec::Ac3,
            &elementary_bases, ac3_decision_count,
        )?;
        (Some(plan), removed)
    } else {
        (None, 0)
    };

    if let Some(mut writer) = truehd_internal_timing_writer.take() {
        if let Some(spool) = truehd_internal_timing_spool.as_ref() {
            let mut reader = BufReader::new(spool.reopen()
                .context("reopening full TrueHD internal-timing metadata scratch file")?);
            for (index, (item, timeline)) in scan.items.iter()
                .zip(&truehd_timelines).enumerate()
            {
                let (start, end) = truehd_internal_item_ranges[index];
                reader.seek(SeekFrom::Start(start))
                    .context("seeking to PlayItem TrueHD internal-timing metadata")?;
                let item_reader = reader.by_ref().take(end.saturating_sub(start));
                writer.write_item_from_reader(item, item_reader, timeline)?;
            }
        } else {
            ensure!(truehd_internal_edge_records.len() == scan.items.len(),
                "compact TrueHD internal-timing edge-record count does not match PlayItems");
            for (index, (item, timeline)) in scan.items.iter()
                .zip(&truehd_timelines).enumerate()
            {
                writer.write_item_from_records(item, truehd_internal_edge_records[index].clone(), timeline)?;
            }
        }
        writer.finish(&truehd_plan, &truehd_timelines)?;
    }
    // The full-report spool can be hundreds of megabytes. Remove it as soon as
    // report generation has consumed it, rather than retaining it until the
    // end of this long diagnostics function.
    close_truehd_internal_timing_spool(truehd_internal_timing_spool)?;

    let ac3_pcm_boundary = ac3_plan.as_ref().map(|plan|
        build_ac3_pcm_boundary_diagnostics(&ac3_timelines, plan, &ac3_pcm_edges)
    );
    let truehd_branch_timing = build_truehd_branch_timing_diagnostics(&truehd_timelines, &truehd_plan)?;
    let ac3_branch_timing = ac3_plan.as_ref().map(|plan|
        build_ac3_branch_timing_diagnostics(&ac3_timelines, plan)
    ).transpose()?;
    let truehd_pcm_boundary = build_truehd_pcm_boundary_diagnostics(
        &truehd_timelines, &truehd_plan, &truehd_pcm_edges,
    );
    let pusi_prefix_json_path = output_dir.join("pusi-prefix.json");
    let pusi_prefix_csv_path = output_dir.join("pusi-prefix.csv");
    let frame_provenance_json_path = output_dir.join("frame-provenance.json");
    crate::write_json(&serde_json::json!({
        "note": "leading_unanchored_* counts only PUSI=0 payload observed while no PES is active in the current PlayItem. Payload that continues a PES started in an earlier PlayItem is not unanchored: it is counted separately in pes_started_in_previous_play_item_payload_*. A zero leading-unanchored count therefore does not imply that no PES or codec frame crosses a PlayItem boundary.",
        "play_items": &pusi_prefix_play_items
    }), &pusi_prefix_json_path)?;
    crate::write_json(&serde_json::json!({
        "note": "TrueHD and AC-3 frame byte provenance is derived from the live frame-to-source span map. Each completed compressed frame must be covered exactly once by contiguous physical source spans; frame_payload_bytes must equal source_span_bytes. Cross-PlayItem and cross-M2TS counts are based on distinct logical PlayItem identities and physical source segment indices respectively. Video frame provenance is not yet measured: the current video timing scanner does not attach complete physical source spans to access units, so no cross-boundary video-frame count is asserted.",
        "truehd": &truehd_frame_provenance,
        "ac3": &ac3_frame_provenance,
        "video": {
            "status": "not_measured",
            "reason": "Video access-unit records do not currently carry complete physical source spans; a boundary count would be speculative."
        }
    }), &frame_provenance_json_path)?;
    let mut pusi_prefix_csv = String::from(
        "play_item_index,clip_id,pid,leading_unanchored_bytes,leading_unanchored_packets,pes_started_in_previous_play_item_payload_bytes,pes_started_in_previous_play_item_payload_packets,elementary_start,elementary_end,truehd_access_units_overlapping_prefix,prefix_bytes_before_first_truehd_au,first_truehd_au_source_offset,last_truehd_au_source_offset\n"
    );
    for row in &pusi_prefix_play_items {
        pusi_prefix_csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
            row.play_item_index, csv_field(&row.clip_id), row.pid,
            row.leading_unanchored_bytes, row.leading_unanchored_packets,
            row.pes_started_in_previous_play_item_payload_bytes,
            row.pes_started_in_previous_play_item_payload_packets,
            row.elementary_start.map(|v| v.to_string()).unwrap_or_default(),
            row.elementary_end.map(|v| v.to_string()).unwrap_or_default(),
            row.truehd_access_units_overlapping_prefix,
            row.prefix_bytes_before_first_truehd_au.map(|v| v.to_string()).unwrap_or_default(),
            row.first_truehd_au_source_offset.map(|v| v.to_string()).unwrap_or_default(),
            row.last_truehd_au_source_offset.map(|v| v.to_string()).unwrap_or_default(),
        ));
    }
    fs::write(&pusi_prefix_csv_path, pusi_prefix_csv)
        .with_context(|| format!("writing {}", pusi_prefix_csv_path.display()))?;

    let truehd_branch_timing_json_path = output_dir.join("truehd-branch-timing.json");
    let truehd_branch_timing_csv_path = output_dir.join("truehd-branch-timing.csv");
    crate::write_json(&serde_json::json!({
        "note": "PTS values are anchored at exact PES payload-start AU boundaries (or the recognized initial timestamp prefix) and propagated by decoded AU duration; containing-PES PTS alone is not treated as exact AU PTS. All *_90khz_subticks values are integer 1/1568th-of-90kHz subticks.",
        "timing_definitions": {
            "a_m_90khz_subticks": "Raw outgoing boundary offset A_m = OUT_TIME - PTS[m]. This is the distance from the outgoing final AU PTS to the MPLS OUT boundary; it is not the outgoing excess duration.",
            "outgoing_excess_90khz_subticks": "Complementary outgoing duration contribution = duration[m] - A_m. Do not label or interpret this value as A_m.",
            "b_n_90khz_subticks": "Raw incoming boundary offset B_n = PTS[n] - IN_TIME.",
            "incoming_excess_90khz_subticks": "Incoming contribution B_n when the incoming first AU is included by the patent-style calculation."
        },
        "connections": &truehd_branch_timing
    }), &truehd_branch_timing_json_path)?;
    write_truehd_branch_timing_csv(&truehd_branch_timing, &truehd_branch_timing_csv_path)?;

    let truehd_pcm_boundary_json_path = output_dir.join("truehd-pcm-boundary.json");
    crate::write_json(&serde_json::json!({
        "note": "PCM was decoded in source-clip AU order with TrueHD decoder state carried through each clip. For every playlist join, this report includes the complete decoded PCM sample matrices for the final two timeline AUs of the outgoing PlayItem and initial two timeline AUs of the incoming PlayItem, regardless of whether branch selection retained or dropped them. Each AU includes source/timing identity and selected_for_output. The 16-slot matrices are sample-major in decoder channel order and are not speaker-remapped. AUs are intentionally repeated when they participate in adjacent joins. This is a waveform diagnostic, not a perceptual or player-level pass/fail oracle.",
        "connections": &truehd_pcm_boundary
    }), &truehd_pcm_boundary_json_path)?;

    let ac3_pcm_boundary_json_path = output_dir.join("ac3-pcm-boundary.json");
    if let Some(boundaries) = &ac3_pcm_boundary {
        crate::write_json(&serde_json::json!({
            "note": "AC-3 boundary frames are decoded independently with a fresh native decoder for each frame, so comparisons measure frame-coded PCM without preceding-frame overlap history. The duplicate test uses the same relative RMS < 0.001 and Pearson correlation > 0.999 thresholds as TrueHD. On a match the outgoing frame is dropped and the incoming frame retained. The report includes the final two outgoing and first two incoming frames with source offsets, timestamps, selection state, decode errors, and decoded PCM in planar WAV/SMPTE channel order.",
            "duplicate_ac3_frames_removed": duplicate_ac3_frames_removed,
            "connections": boundaries
        }), &ac3_pcm_boundary_json_path)?;
    }

    let ac3_branch_timing_json_path = output_dir.join("ac3-branch-timing.json");
    let ac3_branch_timing_csv_path = output_dir.join("ac3-branch-timing.csv");
    if let Some(diagnostics) = &ac3_branch_timing {
        crate::write_json(&serde_json::json!({
            "note": "AC-3 frame timing at each adjacent PlayItem connection. A_m and B_n are raw offsets from the MPLS OUT/IN boundaries; outgoing_excess is duration minus A_m. These are diagnostic values only and do not drive PCM duplicate selection.",
            "timing_definitions": {
                "a_m_90khz_subticks": "Raw outgoing boundary offset A_m = OUT_TIME - outgoing final AC-3 frame PTS.",
                "outgoing_excess_90khz_subticks": "Complementary outgoing duration contribution = outgoing frame duration - A_m; not A_m.",
                "b_n_90khz_subticks": "Raw incoming boundary offset B_n = incoming first AC-3 frame PTS - IN_TIME.",
                "incoming_excess_90khz_subticks": "Incoming contribution B_n."
            },
            "connections": diagnostics
        }), &ac3_branch_timing_json_path)?;
        write_ac3_branch_timing_csv(diagnostics, &ac3_branch_timing_csv_path)?;
    }

    let av_timing = crate::av_timing::build(
        &video_timing, &play_item_reports, &truehd_timelines, &truehd_plan,
        ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref(),
    );
    let audio_timing_json_path = output_dir.join("audio-timing.json");
    crate::write_json(&serde_json::json!({
        "note": if full_audio_timing { "Per-PlayItem audio timing summaries. playlist_eligible_access_unit_count is measured after playlist-global MPLS interval trimming and before duplicate selection; post_duplicate_access_unit_count and duplicate_removed_access_unit_count report the selected strategy outcome. The optional companion CSV contains one row per trimmed TrueHD/AC-3 AU." } else { "Per-PlayItem audio timing summaries. playlist_eligible_access_unit_count is measured after playlist-global MPLS interval trimming and before duplicate selection; post_duplicate_access_unit_count and duplicate_removed_access_unit_count report the selected strategy outcome. The all-frame audio-timing.csv is omitted unless --full-audio-timing is requested." },
        "timebase": av_timing.timebase,
        "truehd": av_timing.audio_play_items.iter().filter(|row| row.codec == "TrueHD").collect::<Vec<_>>(),
        "ac3": av_timing.audio_play_items.iter().filter(|row| row.codec == "AC-3").collect::<Vec<_>>()
    }), &audio_timing_json_path)?;
    if full_audio_timing {
        let streamed_rows = audio_timing_stream_file.as_ref()
            .context("full audio timing was requested but its scratch file was not created")?;
        write_audio_timing_csv_from_stream(
            &audio_timing_csv_path, streamed_rows.path(), &selection_decisions,
        )?;
    }
    drop(audio_timing_stream_file);
    let audio_selection_json_path = output_dir.join("audio-selection.json");
    crate::write_json(&serde_json::json!({
        "note": "This legacy all-frame selection summary reflects the PCM reference pass used to decode PCM evidence for every strategy. PCM join decisions and per-AU TrueHD decoder duplicate-time results are reported independently in frame-matching.json using the same BoundaryFrameQueue implementation.",
        "decision_counts": {
            "truehd": {
                "total": truehd_decision_count,
                "kept": truehd_decision_count.saturating_sub(duplicate_truehd_aus_removed),
                "dropped": duplicate_truehd_aus_removed
            },
            "ac3": {
                "total": ac3_decision_count,
                "kept": ac3_decision_count.saturating_sub(duplicate_ac3_frames_removed),
                "dropped": duplicate_ac3_frames_removed
            }
        },
        "dropped_frames": &selection_decisions
    }), &audio_selection_json_path)?;
    let truehd_extractor_error_json_path = output_dir.join("truehd-extractor-errors.json");
    crate::write_json(&serde_json::json!({
        "note": "Unexpected extractor errors and incomplete EOF tails are attached to their PlayItem and clip. A terminal InsufficientData result is treated as normal termination and omitted when the last complete AU ends exactly at the filtered input frontier. filtered_input_end_offset is the end of bytes supplied to the extractor; last_complete_au_end_offset is the end of the last complete AU accepted by the caller. unconsumed_filtered_bytes is the remaining filtered input between those offsets. Source offsets are supplied only where the filtered-to-source run map covers the relevant byte; these values identify the input frontier/tail, not an asserted exact failing byte.",
        "extractor_error_count": truehd_extractor_errors,
        "events_omitted_after_per_play_item_cap": truehd_extractor_error_events_omitted,
        "events": &truehd_extractor_error_events
    }), &truehd_extractor_error_json_path)?;

    let av_timing_json_path = output_dir.join("av-boundaries.json");
    crate::write_json(&av_timing, &av_timing_json_path)?;

    let pcm_truehd_output = estimate_matcher_output(
        truehd_trimmed_access_unit_count,
        truehd_trimmed_duration.and_then(|value| i64::try_from(value).ok()),
        &frame_matching_diagnostics.pcm_truehd_exclusions,
    )?;
    let output_timing_truehd_output = estimate_matcher_output(
        truehd_trimmed_access_unit_count,
        truehd_trimmed_duration.and_then(|value| i64::try_from(value).ok()),
        &frame_matching_diagnostics.output_timing_truehd_exclusions,
    )?;
    let pcm_ac3_output = estimate_matcher_output(
        ac3_trimmed_frame_count,
        ac3_trimmed_duration.and_then(|value| i64::try_from(value).ok()),
        &frame_matching_diagnostics.pcm_ac3_exclusions,
    )?;
    let truehd_output_duration_90khz_subticks = pcm_truehd_output.output_duration_90khz_subticks;
    let ac3_output_duration_90khz_subticks = pcm_ac3_output.output_duration_90khz_subticks;

    Ok(PlaylistTimingReport {
        play_item_count: scan.items.len(),
        frame_matching_strategy: "all".to_owned(),
        frame_matching_diagnostics: frame_matching_diagnostics.clone(),
        frame_matching_json: frame_matching_json_path.display().to_string(),
        pcm_truehd_output,
        output_timing_truehd_output,
        pcm_ac3_output,
        truehd_access_unit_count,
        ac3_frame_count,
        duplicate_truehd_aus_removed: frame_matching_diagnostics.pcm_truehd_exclusions.excluded_frame_count,
        duplicate_ac3_frames_removed: frame_matching_diagnostics.pcm_ac3_exclusions.excluded_frame_count,
        ac3_pcm_boundary_json: ac3_plan.as_ref().map(|_| ac3_pcm_boundary_json_path.display().to_string()).unwrap_or_default(),
        ac3_branch_timing_json: ac3_plan.as_ref().map(|_| ac3_branch_timing_json_path.display().to_string()).unwrap_or_default(),
        ac3_branch_timing_csv: ac3_plan.as_ref().map(|_| ac3_branch_timing_csv_path.display().to_string()).unwrap_or_default(),
        truehd_extractor_errors,
        truehd_extractor_error_json: truehd_extractor_error_json_path.display().to_string(),
        truehd_extractor_error_events,
        truehd_extractor_error_events_omitted,
        truehd_parse_errors,
        truehd_decode_errors,
        pusi_prefix_play_items,
        truehd_trimmed_access_unit_count,
        ac3_trimmed_frame_count,
        truehd_extracted_duration_90khz_subticks: truehd_extracted_duration.and_then(|v| i64::try_from(v).ok()),
        ac3_extracted_duration_90khz_subticks: ac3_extracted_duration.and_then(|v| i64::try_from(v).ok()),
        truehd_trimmed_duration_90khz_subticks: truehd_trimmed_duration.and_then(|v| i64::try_from(v).ok()),
        ac3_trimmed_duration_90khz_subticks: ac3_trimmed_duration.and_then(|v| i64::try_from(v).ok()),
        truehd_representative_frame_duration_90khz_subticks: None,
        ac3_representative_frame_duration_90khz_subticks: None,
        truehd_output_duration_90khz_subticks,
        ac3_output_duration_90khz_subticks,
        video_extracted_frame_count,
        video_extracted_duration_90khz_subticks: video_extracted_duration.and_then(|v| i64::try_from(v).ok()),
        video_selected_duration_90khz_subticks: video_selected_duration.and_then(|v| i64::try_from(v).ok()),
        video_duration_basis: if video_timing.play_items.iter().all(|item| item.picture_units_are_frames == Some(true) && item.codec_frame_duration_90khz_subticks.is_some()) {
            "codec_signalled_fixed_picture_duration_times_picture_count; PTS_interval_estimates_are_diagnostic_only".to_owned()
        } else {
            "unavailable: at least one PlayItem lacks an unambiguous codec_signalled_fixed_picture_duration".to_owned()
        },
        truehd_frame_provenance,
        ac3_frame_provenance,
        pusi_prefix_json: pusi_prefix_json_path.display().to_string(),
        pusi_prefix_csv: pusi_prefix_csv_path.display().to_string(),
        frame_provenance_json: frame_provenance_json_path.display().to_string(),
        video_frame_count,
        video_decoder_frame_count,
        video_decoder_validation_status,
        video_timestamp_anchored_picture_count,
        video_timing_json: video_timing_json_path.display().to_string(),
        video_timing_boundaries_csv: video_timing_csv_path.display().to_string(),
        video_timing_pes_csv: video_timing_pes_csv_path.display().to_string(),
        video_timing_access_units_csv: video_timing_access_units_csv_path.display().to_string(),
        audio_timing_json: audio_timing_json_path.display().to_string(),
        audio_timing_csv: if full_audio_timing { audio_timing_csv_path.display().to_string() } else { String::new() },
        audio_selection_json: audio_selection_json_path.display().to_string(),
        truehd_branch_timing_json: truehd_branch_timing_json_path.display().to_string(),
        truehd_branch_timing_csv: truehd_branch_timing_csv_path.display().to_string(),
        truehd_pcm_boundary_json: truehd_pcm_boundary_json_path.display().to_string(),
        truehd_internal_timing_json: if include_truehd_internal_timing { truehd_internal_timing_json_path.display().to_string() } else { String::new() },
        truehd_internal_timing_csv: if include_truehd_internal_timing { truehd_internal_timing_csv_path.display().to_string() } else { String::new() },
        truehd_internal_boundaries_csv: if include_truehd_internal_timing { truehd_internal_boundaries_csv_path.display().to_string() } else { String::new() },
        av_boundaries_json: av_timing_json_path.display().to_string(),
    })
}


#[cfg(test)]
mod output_validation_tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemFrameSelection};

    fn timeline() -> crate::PlayItemAudioTimeline {
        crate::PlayItemAudioTimeline {
            clip_id: "clip".into(), play_item_index: Some(1), connection_condition: Some(5),
            source_path: None, in_time_45khz: 0, out_time_45khz: 100,
            frame_count: 2,
            frames: vec![
                PlaylistAudioFrame { source_offset: 0, byte_len: 2, pts_90khz_subticks: 100, duration_90khz_subticks: 10 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
                PlaylistAudioFrame { source_offset: 2, byte_len: 2, pts_90khz_subticks: 110, duration_90khz_subticks: 10 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
            ],
        }
    }

    fn plan(indices: Vec<usize>) -> PlaylistFrameSelectionPlan {
        PlaylistFrameSelectionPlan {
            play_items: vec![PlayItemFrameSelection { clip_id: "clip".into(), play_item_index: Some(1),
                selected_frame_indices: indices, dropped_frame_indices: vec![] }],
            connections: vec![], total_excess_before_90khz_subticks: 0, total_excess_after_90khz_subticks: 0,
        }
    }

    #[test]
    fn pcm_selection_reports_raw_offsets_without_accumulator_arithmetic() {
        let scale = PTS_SUBTICKS_PER_TICK;
        let make_item = |clip: &str, in_time: u64, out_time: u64, pts: [i64; 3], index: usize| {
            crate::PlayItemAudioTimeline {
                clip_id: clip.into(), play_item_index: Some(index), connection_condition: Some(5),
                source_path: None, in_time_45khz: in_time, out_time_45khz: out_time,
                frame_count: pts.len(),
                frames: pts.into_iter().enumerate().map(|(i, p)| PlaylistAudioFrame {
                    source_offset: (i * 100) as u64, byte_len: 100,
                    pts_90khz_subticks: p * scale, duration_90khz_subticks: 75 * scale,
                    containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None, pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,
                }).collect(),
            }
        };
        let timelines = vec![
            make_item("out", 900, 1_000, [1_830, 1_905, 1_980], 1),
            make_item("in", 1_000, 1_100, [2_000, 2_075, 2_150], 2),
        ];
        let plan = PlaylistFrameSelectionPlan {
            play_items: vec![
                PlayItemFrameSelection { clip_id: "out".into(), play_item_index: Some(1),
                    selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![2] },
                PlayItemFrameSelection { clip_id: "in".into(), play_item_index: Some(2),
                    selected_frame_indices: vec![0, 1, 2], dropped_frame_indices: vec![] },
            ],
            connections: vec![crate::ConnectionPlanEntry {
                outgoing_play_item: 1, incoming_play_item: 2, connection_condition: 5, selection: None,
            }],
            total_excess_before_90khz_subticks: 0, total_excess_after_90khz_subticks: 0,
        };
        let diagnostics = build_truehd_branch_timing_diagnostics(&timelines, &plan).unwrap();
        let boundary = &diagnostics[0];
        assert_eq!(boundary.a_m_90khz_subticks, Some(20 * scale));
        assert_eq!(boundary.b_n_90khz_subticks, Some(0));
        assert_eq!(boundary.outgoing_excess_90khz_subticks, Some(55 * scale));
        assert_eq!(boundary.incoming_excess_90khz_subticks, Some(0));
        assert_eq!(boundary.total_excess_before_90khz_subticks, 0);
        assert_eq!(boundary.total_excess_after_90khz_subticks, 0);
        assert_eq!(boundary.decision, "dropped_outgoing_pcm_duplicate");
    }

    #[test]
    fn reports_contiguous_frame_timeline_as_passed() {
        let report = check_timeline_continuity(&[timeline()], &plan(vec![0, 1])).unwrap();
        assert_eq!(report.status, "passed");
        assert_eq!(report.gap_count, 0);
        assert_eq!(report.overlap_count, 0);
        assert_eq!(report.pts_order_regression_count, 0);
    }

    #[test]
    fn detects_gap_in_selected_timeline() {
        let mut t = timeline();
        t.frames[1].pts_90khz_subticks = 115;
        let report = check_timeline_continuity(&[t], &plan(vec![0, 1])).unwrap();
        assert_eq!(report.status, "warning");
        assert_eq!(report.gap_count, 1);
        assert_eq!(report.largest_gap_subticks, 5);
    }

    #[test]
    fn maps_clip_local_pts_before_checking_playlist_continuity() {
        let mut outgoing = timeline();
        outgoing.clip_id = "outgoing".into();
        outgoing.in_time_45khz = 90;
        outgoing.out_time_45khz = 100;
        outgoing.frames[0].pts_90khz_subticks = 180 * PTS_SUBTICKS_PER_TICK;
        outgoing.frames[1].pts_90khz_subticks = 190 * PTS_SUBTICKS_PER_TICK;
        for frame in &mut outgoing.frames {
            frame.duration_90khz_subticks = 10 * PTS_SUBTICKS_PER_TICK;
        }

        let mut incoming = timeline();
        incoming.clip_id = "incoming".into();
        incoming.play_item_index = Some(2);
        incoming.in_time_45khz = 0;
        incoming.out_time_45khz = 10;
        incoming.frames[0].pts_90khz_subticks = 0;
        incoming.frames[1].pts_90khz_subticks = 10 * PTS_SUBTICKS_PER_TICK;
        for frame in &mut incoming.frames {
            frame.duration_90khz_subticks = 10 * PTS_SUBTICKS_PER_TICK;
        }

        let plan = PlaylistFrameSelectionPlan {
            play_items: vec![
                PlayItemFrameSelection { clip_id: "outgoing".into(), play_item_index: Some(1),
                    selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![] },
                PlayItemFrameSelection { clip_id: "incoming".into(), play_item_index: Some(2),
                    selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![] },
            ],
            connections: vec![],
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        };
        let report = check_timeline_continuity(&[outgoing, incoming], &plan).unwrap();
        assert_eq!(report.frame_count, 4);
        assert_eq!(report.gap_count, 0);
        assert_eq!(report.overlap_count, 0);
        assert_eq!(report.status, "passed");
    }
}


#[cfg(test)]
mod pcm_edge_diagnostic_tests {
    use super::pcm_edge_frame_indices;

    #[test]
    fn retains_first_and_last_two_unique_frame_indices() {
        assert_eq!(pcm_edge_frame_indices(0), Vec::<usize>::new());
        assert_eq!(pcm_edge_frame_indices(1), vec![0]);
        assert_eq!(pcm_edge_frame_indices(2), vec![0, 1]);
        assert_eq!(pcm_edge_frame_indices(3), vec![0, 1, 2]);
        assert_eq!(pcm_edge_frame_indices(8), vec![0, 1, 6, 7]);
    }
}


#[cfg(test)]
mod streamed_audio_timing_tests {
    use super::*;

    #[test]
    fn streamed_audio_timing_csv_uses_authoritative_drop_decisions() {
        let directory = tempfile::tempdir().unwrap();
        let streamed = directory.path().join("timing-rows.jsonl");
        let output = directory.path().join("audio-timing.csv");
        let rows = [
            serde_json::json!({
                "codec": "TrueHD", "play_item_index": 1, "clip_id": "00001",
                "mpls_in_time_45khz": 0, "mpls_out_time_45khz": 45000,
                "access_unit_index": 0, "source_elementary_offset": 16,
                "global_source_offset": 116, "byte_length": 100,
                "pts_90khz_subticks": 0, "duration_90khz_subticks": 100,
                "containing_pes_pts_90khz": 0, "containing_pes_unwrapped_pts_90khz": 0,
                "pts_provenance": "initial_timestamp_prefix",
                "pts_anchor_pes_index": 0, "pts_anchor_elementary_offset": 0,
                "pts_anchor_unwrapped_90khz": 0, "pts_anchor_frame_delta": 0
            }),
            serde_json::json!({
                "codec": "AC-3", "play_item_index": 1, "clip_id": "00001",
                "mpls_in_time_45khz": 0, "mpls_out_time_45khz": 45000,
                "access_unit_index": 0, "source_elementary_offset": 200,
                "global_source_offset": 200, "byte_length": 128,
                "pts_90khz_subticks": 100, "duration_90khz_subticks": 100,
                "containing_pes_pts_90khz": 0, "containing_pes_unwrapped_pts_90khz": 0,
                "pts_provenance": "pes_payload_start",
                "pts_anchor_pes_index": 1, "pts_anchor_elementary_offset": 200,
                "pts_anchor_unwrapped_90khz": 0, "pts_anchor_frame_delta": 0
            })
        ];
        let mut content = String::new();
        for row in rows {
            content.push_str(&serde_json::to_string(&row).unwrap());
            content.push('\n');
        }
        fs::write(&streamed, content).unwrap();

        let decisions = [FrameSelectionDecision {
            codec: StreamCodec::TrueHd,
            play_item_index: 1,
            source_offset: 116,
            clip_id: "00001".to_owned(),
            elementary_start: 116,
            elementary_end: 216,
            physical_sources: Vec::new(),
            disposition: FrameDisposition::Dropped,
            major_sync: Some(false),
            truehd_decoder_duplicate: None,
            truehd_input_timing_16: None,
            truehd_restart_output_timings: Vec::new(),
            truehd_effective_output_timing_16: None,
            duration_90khz_subticks: Some(100),
            boundary_outgoing: false,
            reason: "dropped_outgoing_pcm_duplicate",
        }];
        write_audio_timing_csv_from_stream(&output, &streamed, &decisions).unwrap();
        let csv = fs::read_to_string(output).unwrap();
        let lines = csv.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with("\"TrueHD\",1,\"00001\","));
        assert!(lines[1].ends_with(",false"));
        assert!(lines[2].starts_with("\"AC-3\",1,\"00001\","));
        assert!(lines[2].ends_with(",true"));
    }

}


#[cfg(test)]
mod truehd_internal_timing_spool_tests {
    use super::*;

    #[test]
    fn full_report_spool_is_removed_when_closed() {
        let directory = tempfile::tempdir().unwrap();
        let spool = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        let path = spool.path().to_path_buf();
        assert!(path.exists());

        close_truehd_internal_timing_spool(Some(spool)).unwrap();

        assert!(!path.exists(), "scratch spool should be removed immediately");
    }

    #[test]
    fn spool_records_are_separate_newline_terminated_json_lines() {
        let mut spool = Vec::new();
        for offset in [12usize, 345usize] {
            let range = crate::audio_split::TrueHdRange {
                offset,
                length: 100,
                major_sync: offset == 12,
                ..crate::audio_split::TrueHdRange::default()
            };
            write_truehd_internal_timing_spool_record(&mut spool, &range).unwrap();
        }

        assert_eq!(spool.iter().filter(|byte| **byte == b'\n').count(), 2);
        assert!(!spool.windows(2).any(|bytes| bytes == b"\\n"));

        let decoded = BufReader::new(spool.as_slice())
            .lines()
            .map(|line| serde_json::from_str::<crate::audio_split::TrueHdRange>(&line.unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].offset, 12);
        assert_eq!(decoded[1].offset, 345);
    }
}

#[cfg(test)]
mod bounded_diagnostic_retention_tests {
    use super::*;

    #[test]
    fn boundary_context_stays_at_four_frames_for_a_million_aus() {
        let mut retained = Vec::new();
        for index in 0..1_000_000usize {
            retain_first_last_two(&mut retained, index, index);
        }
        assert_eq!(retained, vec![0, 1, 999_998, 999_999]);
    }
}


#[cfg(test)]
mod boundary_capture_connection_validation_tests {
    use super::boundary_capture_connection_condition;

    #[test]
    fn boundary_after_first_playitem_uses_second_playitems_connection_condition() {
        // PlayItem 1's initial connection condition is not the join metadata.
        // The condition for the join after PI1 belongs to incoming PI2.
        let conditions = [0, 6, 5];
        assert_eq!(boundary_capture_connection_condition(&conditions, 1), Some(6));
        assert_eq!(boundary_capture_connection_condition(&conditions, 2), Some(5));
    }

    #[test]
    fn boundary_capture_accepts_both_supported_seamless_conditions() {
        for condition in [5, 6] {
            let conditions = [0, condition];
            assert!(matches!(
                boundary_capture_connection_condition(&conditions, 1),
                Some(5 | 6)
            ));
        }
    }

    #[test]
    fn boundary_capture_rejects_unsupported_or_missing_incoming_condition() {
        for condition in [0, 1, 2, 3, 4, 7] {
            let conditions = [0, condition];
            assert!(!matches!(
                boundary_capture_connection_condition(&conditions, 1),
                Some(5 | 6)
            ));
        }
        assert_eq!(boundary_capture_connection_condition(&[0], 1), None);
        assert_eq!(boundary_capture_connection_condition(&[0, 6], 0), None);
    }
}


#[cfg(test)]
mod frame_matcher_output_estimate_tests {
    use super::*;

    #[test]
    fn audio_duration_totals_sum_each_codec_derived_frame_duration() {
        let mixed = BTreeMap::from([(10, 1), (20, 3), (30, 1)]);
        assert_eq!(sum_frame_durations(&mixed, 5), Some(100));
        assert_eq!(sum_frame_durations(&mixed, 4), None);
        assert_eq!(sum_frame_durations(&BTreeMap::new(), 0), Some(0));
    }

    #[test]
    fn video_frame_count_duration_uses_exact_codec_cadence_not_pts_estimates() {
        let duration = duration_for_frame_count(149_316, Some(5_885_880)).unwrap();
        let seconds = duration as f64 / (90_000.0 * 1_568.0);
        assert!((seconds - 6_227.7215).abs() < 1e-9);
    }

    #[test]
    fn video_frame_count_duration_uses_codec_fixed_duration() {
        assert_eq!(duration_for_frame_count(12, Some(3_000)), Some(36_000));
        assert_eq!(duration_for_frame_count(0, None), Some(0));
        assert_eq!(duration_for_frame_count(1, None), None);
    }

    #[test]
    fn matcher_output_estimate_subtracts_exact_dropped_frame_durations() {
        let exclusions = MatcherExclusionSummary {
            excluded_frame_count: 2,
            excluded_duration_90khz_subticks: Some(150),
        };
        let estimate = estimate_matcher_output(10, Some(750), &exclusions).unwrap();
        assert_eq!(estimate.excluded_frame_count, 2);
        assert_eq!(estimate.output_frame_count, 8);
        assert_eq!(estimate.output_duration_90khz_subticks, Some(600));
    }

    #[test]
    fn matcher_output_duration_is_unavailable_when_any_dropped_duration_is_unknown() {
        let exclusions = MatcherExclusionSummary {
            excluded_frame_count: 1,
            excluded_duration_90khz_subticks: None,
        };
        let estimate = estimate_matcher_output(10, Some(750), &exclusions).unwrap();
        assert_eq!(estimate.output_frame_count, 9);
        assert_eq!(estimate.output_duration_90khz_subticks, None);
    }

    #[test]
    fn exclusion_accumulator_sums_actual_dropped_frame_durations_once() {
        let mut totals = MatcherExclusionAccumulator::new();
        let mut dropped = FrameSelectionDecision {
            codec: StreamCodec::TrueHd,
            play_item_index: 2,
            source_offset: 200,
            clip_id: "00002".to_owned(),
            elementary_start: 200,
            elementary_end: 275,
            physical_sources: Vec::new(),
            disposition: FrameDisposition::Dropped,
            major_sync: Some(true),
            truehd_decoder_duplicate: Some(true),
            truehd_input_timing_16: Some(42),
            truehd_restart_output_timings: Vec::new(),
            truehd_effective_output_timing_16: Some(84),
            duration_90khz_subticks: Some(75),
            boundary_outgoing: false,
            reason: "decoder_identified_duplicate_time_au",
        };
        totals.observe(&dropped);
        dropped.disposition = FrameDisposition::Kept;
        totals.observe(&dropped);
        assert_eq!(totals.report().excluded_frame_count, 1);
        assert_eq!(totals.report().excluded_duration_90khz_subticks, Some(75));
    }
}
