//! Playlist-level TrueHD and AC-3 stream construction.
//!
//! TrueHD branch selection is based on decoded PCM duplicate detection. Retained
//! compressed access units are copied unchanged; lossless-check repair and output
//! validation run before the candidate elementary stream is published.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::{HashMap, VecDeque}, fs, io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write}, path::Path, rc::Rc};

use crate::{
    ac3_timeline_from_frames, assemble_interleaved_track_to_writer, assemble_selected_track_to_writer, find_ac3_candidates,
    repair_truehd_file, scan_disc_folder, split_mixed_clip_for_playitem_bounded_stream, split_mixed_clip_for_playitem_diagnostics_stream, TrueHdStreamValidator,
    trim_playitem_timeline, truehd_timeline_from_compact_frames, AssembledTrackReport,
    DiscScanReport, DiscPlayItemReport, PlaylistFrameSelectionPlan, PlayItemFrameSelection,
    ConnectionPlanEntry, PTS_SUBTICKS_PER_TICK, PlaylistStreamPlan,
    PlaylistStreamSourceItem, PlayItemTiming, PlaylistFrameObserver,
    FrameSelectionDecision, FrameDisposition, StreamCodec, StreamFrame,
};


/// Collects the exact decisions emitted by the shared streaming selector.
/// The shared Rc lets the completed runner return its events without retaining
/// any frame payload or PCM outside the callback.
#[derive(Clone)]
struct PlaylistDecisionObserver(Rc<RefCell<Vec<FrameSelectionDecision>>>);

impl PlaylistFrameObserver for PlaylistDecisionObserver {
    fn on_selection_decision(&mut self, decision: &FrameSelectionDecision) -> Result<()> {
        self.0.borrow_mut().push(decision.clone());
        Ok(())
    }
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
    let expected_frames = timelines.iter().map(|timeline| timeline.frames.len()).sum::<usize>();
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
        let frame_index = timeline.frames.iter().position(|frame|
            u64::try_from(frame.source_offset).ok() == Some(local_offset)
        ).context("shared selector dropped a frame absent from the trimmed diagnostic timeline")?;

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




const MAX_DIAGNOSTIC_FRAME_METADATA: usize = 500_000;

#[derive(Default)]
struct PlaylistDiagnosticItemCapture {
    truehd_all_frames: usize,
    ac3_all_frames: usize,
    truehd_timeline_frames: Vec<crate::audio_split::TrueHdTimelineFrame>,
    truehd_ranges: Vec<crate::audio_split::TrueHdRange>,
    truehd_pcm_first: Vec<TrueHdPcmFrameEdge>,
    truehd_pcm_last: VecDeque<TrueHdPcmFrameEdge>,
    ac3_candidates: Vec<crate::audio_split::Ac3Candidate>,
    ac3_pcm_first: Vec<Ac3PcmFrameEdge>,
    ac3_pcm_last: VecDeque<Ac3PcmFrameEdge>,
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
    item_captures: Vec<PlaylistDiagnosticItemCapture>,
    decisions: Vec<FrameSelectionDecision>,
    truehd_decision_count: usize,
    ac3_decision_count: usize,
    truehd_filtered_items: Vec<(usize, usize, u64, usize)>,
    truehd_total_frames: usize,
    ac3_total_frames: usize,
    include_truehd_internal_timing: bool,
    provenance_writer: BufWriter<fs::File>,
    audio_timing_writer: Option<BufWriter<fs::File>>,
}

impl PlaylistDiagnosticCapture {
    fn new(items: &[DiscPlayItemReport], provenance_path: &Path, timing_path: Option<&Path>, include_truehd_internal_timing: bool) -> Result<Self> {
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

        let provenance_file = fs::File::create(provenance_path)
            .with_context(|| format!("creating {}", provenance_path.display()))?;
        let provenance_writer = BufWriter::new(provenance_file);
        let audio_timing_writer = timing_path.map(|path| {
            fs::File::create(path).with_context(|| format!("creating {}", path.display()))
                .map(BufWriter::new)
        }).transpose()?;
        let pusi_prefix = items.iter().map(|item| PusiPrefixPlayItemDiagnostic {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            pid: item.matched_truehd_pids.first().copied().unwrap_or_default(),
            leading_unanchored_bytes: 0,
            leading_unanchored_packets: 0,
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
            item_captures: (0..count).map(|_| PlaylistDiagnosticItemCapture::default()).collect(),
            decisions: Vec::new(),
            truehd_decision_count: 0,
            ac3_decision_count: 0,
            truehd_filtered_items: Vec::new(),
            truehd_total_frames: 0,
            ac3_total_frames: 0,
            include_truehd_internal_timing,
            provenance_writer,
            audio_timing_writer,
        })
    }

    fn item_for_packet(&self, packet_offset: u64) -> Option<usize> {
        self.source_ranges.iter().position(|(start, end)|
            packet_offset >= *start && packet_offset < *end
        )
    }

    fn observe_payload(&mut self, packet_offset: u64, elementary_offset: u64) {
        if let Some(index) = self.item_for_packet(packet_offset) {
            self.elementary_bases[index].get_or_insert(elementary_offset);
        }
    }

    fn observe_pes_event(&mut self, event: crate::PesEvent<'_>) -> Result<()> {
        match event {
            crate::PesEvent::Start { index, pts_90khz, pts_unwrapped_90khz, elementary_offset, source } => {
                self.provenance_writer.write_all(
                    serde_json::to_string(&serde_json::json!({
                        "event": "pes_start", "pes_index": index, "pts_90khz": pts_90khz,
                        "pts_unwrapped_90khz": pts_unwrapped_90khz,
                        "elementary_offset": elementary_offset,
                        "source": {
                            "packet_index": source.packet_index,
                            "packet_byte_offset": source.packet_byte_offset,
                            "payload_offset_in_packet": source.payload_offset_in_packet,
                            "packet_size": source.packet_size
                        }
                    }))?.as_bytes()
                )?;
                self.provenance_writer.write_all(b"\n")?;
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
                }
                self.provenance_writer.write_all(
                    serde_json::to_string(&serde_json::json!({
                        "event": "pes_payload", "pes_index": index,
                        "pts_90khz": pts_90khz, "pts_unwrapped_90khz": pts_unwrapped_90khz,
                        "pes_payload_start": pes_payload_start, "elementary_offset": elementary_offset,
                        "payload_length": bytes.len(),
                        "source": {
                            "packet_index": source.packet_index,
                            "packet_byte_offset": source.packet_byte_offset,
                            "payload_offset_in_packet": source.payload_offset_in_packet,
                            "packet_size": source.packet_size
                        }
                    }))?.as_bytes()
                )?;
                self.provenance_writer.write_all(b"\n")?;
            }
            crate::PesEvent::End { index, elementary_end } => {
                self.provenance_writer.write_all(
                    serde_json::to_string(&serde_json::json!({
                        "event": "pes_end", "pes_index": index, "elementary_end": elementary_end
                    }))?.as_bytes()
                )?;
                self.provenance_writer.write_all(b"\n")?;
            }
            crate::PesEvent::UnanchoredPayload { elementary_offset, bytes, source, leading } => {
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
                self.provenance_writer.write_all(
                    serde_json::to_string(&serde_json::json!({
                        "event": "unanchored_payload", "elementary_offset": elementary_offset,
                        "payload_length": bytes.len(), "leading_for_play_item": leading,
                        "source": {
                            "packet_index": source.packet_index,
                            "packet_byte_offset": source.packet_byte_offset,
                            "payload_offset_in_packet": source.payload_offset_in_packet,
                            "packet_size": source.packet_size
                        }
                    }))?.as_bytes()
                )?;
                self.provenance_writer.write_all(b"\n")?;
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

    fn write_frame_event(&mut self, stage: &str, frame: &StreamFrame, local_offset: usize) -> Result<()> {
        let codec = match frame.codec { StreamCodec::TrueHd => "TrueHD", StreamCodec::Ac3 => "AC-3" };
        let value = serde_json::json!({
            "event": stage,
            "codec": codec,
            "play_item_index": frame.play_item_index,
            "clip_id": frame.clip_id,
            "source_offset": local_offset,
            "byte_length": frame.compressed_bytes.len(),
            "playlist_pts_90khz_subticks": frame.pts_90khz_subticks,
            "duration_90khz_subticks": frame.duration_90khz_subticks,
            "truehd_major_sync": frame.major_sync,
            "truehd_initial_timestamp_prefix": frame.truehd_initial_timestamp_prefix,
            "truehd_filtered_offset": frame.truehd_filtered_offset,
            "truehd_input_timing_16": frame.truehd_input_timing_16,
            "truehd_restart_output_timings": frame.truehd_restart_output_timings,
            "parser_branch_advance_samples": frame.parser_branch_advance_samples,
            "parser_branch_valid": frame.parser_branch_valid,
            "parser_branch_failed_conditions": frame.parser_branch_failed_conditions,
            "ac3_frame_complete": frame.ac3_frame_complete,
            "ac3_crc1_valid": frame.ac3_crc1_valid,
            "ac3_crc2_valid": frame.ac3_crc2_valid,
            "pcm_decode_error": frame.pcm_decode_error,
            "provenance": frame.provenance
        });
        serde_json::to_writer(&mut self.provenance_writer, &value)?;
        self.provenance_writer.write_all(b"\n")?;
        Ok(())
    }

    fn observe_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        let (item_index, local_offset) = self.local_offset(frame)?;
        let frame_index = match frame.codec {
            StreamCodec::TrueHd => self.item_captures[item_index].truehd_all_frames,
            StreamCodec::Ac3 => self.item_captures[item_index].ac3_all_frames,
        };
        let (pts_provenance, anchor_pes_index, anchor_offset, anchor_unwrapped, anchor_delta) =
            self.anchor_fields(item_index, frame_index, frame);

        let prefix_range = self.pusi_global_ranges[item_index];
        if frame.codec == StreamCodec::TrueHd {
            ensure!(self.truehd_total_frames < MAX_DIAGNOSTIC_FRAME_METADATA,
                "diagnostic TrueHD frame metadata exceeded the bounded limit of {MAX_DIAGNOSTIC_FRAME_METADATA}");
            let pcm = frame.pcm.as_ref();
            let containing = frame.provenance.pes_anchors.first();
            let local_pts = self.local_pts(item_index, frame)?;
            if let Some(filtered_offset) = frame.truehd_filtered_offset {
                self.truehd_filtered_items.push((
                    filtered_offset, item_index, local_offset as u64, frame.compressed_bytes.len(),
                ));
            }
            if self.include_truehd_internal_timing {
                let (first_sample, last_sample, head_peak, head_sum, head_count,
                    tail_peak, tail_sum, tail_count, channel_count) =
                    Self::truehd_pcm_summary(frame)?;
                self.item_captures[item_index].truehd_ranges.push(crate::audio_split::TrueHdRange {
                    offset: local_offset,
                    length: frame.compressed_bytes.len(),
                    major_sync: frame.major_sync.unwrap_or(false),
                    input_timing_16: frame.truehd_input_timing_16,
                    restart_output_timings: frame.truehd_restart_output_timings.clone(),
                    parser_branch_advance_samples: frame.parser_branch_advance_samples,
                    parser_branch_valid: frame.parser_branch_valid,
                    parser_branch_failed_conditions: frame.parser_branch_failed_conditions.clone(),
                    containing_pes_pts_90khz: containing.and_then(|value| value.pts_90khz),
                    containing_pes_unwrapped_pts_90khz: containing.and_then(|value| value.pts_unwrapped_90khz),
                    decoded_samples: pcm.map(|value| value.samples.len() / value.channel_count),
                    sample_rate_hz: pcm.map(|value| value.sample_rate_hz),
                    presentation_sample_start: None,
                    pts_90khz_subticks: Some(local_pts),
                    duration_90khz_subticks: frame.duration_90khz_subticks,
                    pts_provenance,
                    pts_anchor_pes_index: anchor_pes_index,
                    pts_anchor_elementary_offset: anchor_offset,
                    pts_anchor_unwrapped_90khz: anchor_unwrapped,
                    pts_anchor_frame_delta: anchor_delta,
                    pcm_first_sample: first_sample,
                    pcm_last_sample: last_sample,
                    pcm_head_local_peak_abs_delta: head_peak,
                    pcm_head_local_sum_squares: head_sum,
                    pcm_head_local_delta_count: head_count,
                    pcm_tail_local_peak_abs_delta: tail_peak,
                    pcm_tail_local_sum_squares: tail_sum,
                    pcm_tail_local_delta_count: tail_count,
                    pcm_channel_count: channel_count,
                });
            }
            self.item_captures[item_index].truehd_all_frames += 1;
            self.truehd_total_frames += 1;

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
            ensure!(self.ac3_total_frames < MAX_DIAGNOSTIC_FRAME_METADATA,
                "diagnostic AC-3 frame metadata exceeded the bounded limit of {MAX_DIAGNOSTIC_FRAME_METADATA}");
            self.item_captures[item_index].ac3_all_frames += 1;
            self.ac3_total_frames += 1;
        }
        self.write_frame_event("candidate_frame", frame, local_offset)
    }

    fn observe_trimmed_frame(&mut self, frame: &StreamFrame) -> Result<()> {
        let (item_index, local_offset) = self.local_offset(frame)?;
        let frame_index = match frame.codec {
            StreamCodec::TrueHd => self.item_captures[item_index].truehd_timeline_frames.len(),
            StreamCodec::Ac3 => self.item_captures[item_index].ac3_candidates.len(),
        };
        let all_frame_index = match frame.codec {
            StreamCodec::TrueHd => self.item_captures[item_index].truehd_all_frames,
            StreamCodec::Ac3 => self.item_captures[item_index].ac3_all_frames,
        };
        let (pts_provenance, anchor_pes_index, anchor_offset, anchor_unwrapped, anchor_delta) =
            self.anchor_fields(item_index, all_frame_index, frame);
        let local_pts = self.local_pts(item_index, frame)?;
        let duration = frame.duration_90khz_subticks
            .context("trimmed diagnostic frame has no decoded/header-derived duration")?;
        let containing = frame.provenance.pes_anchors.first();

        match frame.codec {
            StreamCodec::TrueHd => {
                self.item_captures[item_index].truehd_timeline_frames.push(
                    crate::audio_split::TrueHdTimelineFrame {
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
                    }
                );
                let edge = Self::truehd_edge(frame, local_offset as u64)?;
                let capture = &mut self.item_captures[item_index];
                if frame_index < 2 { capture.truehd_pcm_first.push(edge.clone()); }
                if capture.truehd_pcm_last.len() == 2 { capture.truehd_pcm_last.pop_front(); }
                capture.truehd_pcm_last.push_back(edge);
            }
            StreamCodec::Ac3 => {
                let header = frame.ac3_header.context("AC-3 observer frame has no parsed header")?;
                self.item_captures[item_index].ac3_candidates.push(crate::audio_split::Ac3Candidate {
                    offset: local_offset,
                    header,
                    complete: frame.ac3_frame_complete.unwrap_or(false),
                    crc1_valid: frame.ac3_crc1_valid,
                    crc2_valid: frame.ac3_crc2_valid,
                    containing_pes_pts_90khz: containing.and_then(|value| value.pts_90khz),
                    containing_pes_unwrapped_pts_90khz: containing.and_then(|value| value.pts_unwrapped_90khz),
                    pts_90khz_subticks: Some(local_pts),
                    duration_90khz_subticks: Some(duration),
                });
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
        self.write_frame_event("trimmed_frame", frame, local_offset)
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
        let Some(writer) = self.audio_timing_writer.as_mut() else { return Ok(()); };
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
            "pts_anchor_frame_delta": anchor_delta
        });
        serde_json::to_writer(&mut *writer, &value)?;
        writer.write_all(b"\n")?;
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
        let codec = match decision.codec { StreamCodec::TrueHd => "TrueHD", StreamCodec::Ac3 => "AC-3" };
        let disposition = match decision.disposition {
            FrameDisposition::Kept => "kept",
            FrameDisposition::Dropped => "dropped",
        };
        let value = serde_json::json!({
            "event": "selection_decision",
            "codec": codec,
            "play_item_index": decision.play_item_index,
            "source_offset": decision.source_offset,
            "disposition": disposition,
            "reason": decision.reason
        });
        serde_json::to_writer(&mut self.provenance_writer, &value)?;
        self.provenance_writer.write_all(b"\n")?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        for index in 0..self.items.len() {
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
        self.provenance_writer.flush().context("flushing audio source provenance report")?;
        if let Some(writer) = self.audio_timing_writer.as_mut() {
            writer.flush().context("flushing streamed audio timing rows")?;
        }
        Ok(())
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

    fn on_selection_decision(&mut self, decision: &FrameSelectionDecision) -> Result<()> {
        self.0.borrow_mut().observe_decision(decision)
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

fn ac3_pcm_edges_for_timeline_from_reader<R: Read + Seek>(
    elementary_stream: &mut R,
    candidates: &[crate::audio_split::Ac3Candidate],
    timeline: &crate::PlayItemAudioTimeline,
) -> Result<Vec<Ac3PcmFrameEdge>> {
    let mut edges = Vec::new();
    for frame_index in pcm_edge_frame_indices(timeline.frames.len()) {
        let Some(frame) = timeline.frames.get(frame_index) else { continue };
        let Some(candidate) = candidates.iter().find(|candidate| candidate.offset as u64 == frame.source_offset) else { continue };
        let mut bytes = vec![0u8; candidate.header.frame_size_bytes];
        elementary_stream.seek(SeekFrom::Start(candidate.offset as u64))
            .context("seeking original ES spool to AC-3 frame")?;
        elementary_stream.read_exact(&mut bytes)
            .context("reading AC-3 frame from original ES spool")?;
        let decoded = filmcraft_ac3::Decoder::new().decode(&bytes);
        edges.push(match decoded {
            Ok(decoded) => Ac3PcmFrameEdge {
                source_offset: frame.source_offset,
                sample_rate_hz: candidate.header.sample_rate_hz,
                channel_count: decoded.channels.len(),
                frame_complete: candidate.complete,
                crc1_valid: candidate.crc1_valid,
                crc2_valid: candidate.crc2_valid,
                pcm_channels: decoded.channels,
                decode_error: None,
            },
            Err(error) => Ac3PcmFrameEdge {
                source_offset: frame.source_offset,
                sample_rate_hz: candidate.header.sample_rate_hz,
                channel_count: 0,
                frame_complete: candidate.complete,
                crc1_valid: candidate.crc1_valid,
                crc2_valid: candidate.crc2_valid,
                pcm_channels: Vec::new(),
                decode_error: Some(error.to_string()),
            },
        });
    }
    Ok(edges)
}

fn ac3_pcm_edge_for_frame<'a>(
    timelines: &[crate::PlayItemAudioTimeline],
    edges: &'a [Vec<Ac3PcmFrameEdge>],
    item_index: usize,
    frame_index: usize,
) -> Option<&'a Ac3PcmFrameEdge> {
    let offset = timelines.get(item_index)?.frames.get(frame_index)?.source_offset;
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

fn ac3_pcm_duplicate_match(a: &Ac3PcmFrameEdge, b: &Ac3PcmFrameEdge) -> bool {
    ac3_pcm_comparison(a, b)
        .map(|(relative_rms, correlation)| relative_rms < 0.001 && correlation > 0.999)
        .unwrap_or(false)
}

/// AC-3 uses the same decoded-PCM duplicate test as TrueHD, but has no major-sync
/// restriction: on a confirmed duplicate, drop the outgoing copy and retain the
/// incoming frame. Both CC=5 and CC=6 boundaries are evaluated.
fn apply_ac3_pcm_duplicate_selection(
    timelines: &[crate::PlayItemAudioTimeline],
    edges: &[Vec<Ac3PcmFrameEdge>],
    plan: &mut PlaylistFrameSelectionPlan,
) -> Result<usize> {
    ensure!(timelines.len() == plan.play_items.len(), "AC-3 timeline/plan counts differ");
    ensure!(edges.len() == timelines.len(), "AC-3 PCM/timeline counts differ");
    let mut removed = 0usize;
    for (index, (selection, timeline)) in plan.play_items.iter_mut().zip(timelines).enumerate() {
        ensure!(!timeline.frames.is_empty(), "PlayItem {} has no AC-3 frames", index + 1);
        if index > 0 {
            let condition = timeline.connection_condition
                .with_context(|| format!("PlayItem {} has no connection-condition metadata", index + 1))?;
            ensure!(condition == 5 || condition == 6,
                "PlayItem {} has unsupported/non-seamless connection condition {}; refusing to flatten it",
                index + 1, condition);
        }
        selection.selected_frame_indices = (0..timeline.frames.len()).collect();
        selection.dropped_frame_indices.clear();
    }
    for connection in &mut plan.connections {
        connection.selection = None;
        if !matches!(connection.connection_condition, 5 | 6) { continue; }
        let out_index = connection.outgoing_play_item.saturating_sub(1);
        let in_index = connection.incoming_play_item.saturating_sub(1);
        let Some(out_frame_index) = timelines.get(out_index).and_then(|item| item.frames.len().checked_sub(1)) else { continue };
        if timelines.get(in_index).is_none_or(|item| item.frames.is_empty()) { continue; }
        let distinct_pts = boundary_has_distinct_presentation_pts(
            timelines, out_index, out_frame_index, in_index, 0,
        );
        let same_presentation_unit = boundary_is_same_presentation_unit(
            timelines, out_index, out_frame_index, in_index, 0,
        );
        if !distinct_pts && !same_presentation_unit { continue; }
        let Some(out_edge) = ac3_pcm_edge_for_frame(timelines, edges, out_index, out_frame_index) else { continue };
        let Some(in_edge) = ac3_pcm_edge_for_frame(timelines, edges, in_index, 0) else { continue };
        if ac3_pcm_duplicate_match(out_edge, in_edge) {
            let selection = &mut plan.play_items[out_index];
            selection.selected_frame_indices.retain(|index| *index != out_frame_index);
            selection.dropped_frame_indices.push(out_frame_index);
            removed += 1;
        }
    }
    plan.total_excess_before_90khz_subticks = 0;
    plan.total_excess_after_90khz_subticks = 0;
    Ok(removed)
}

fn ac3_pcm_frame_diagnostics(
    timeline: &crate::PlayItemAudioTimeline,
    selection: Option<&crate::PlayItemFrameSelection>,
    edges: &[Ac3PcmFrameEdge],
    indices: impl IntoIterator<Item = usize>,
) -> Vec<Ac3PcmFrameDiagnostic> {
    indices.into_iter().filter_map(|frame_index| {
        let frame = timeline.frames.get(frame_index)?;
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
        let out_frame_index = out_timeline.map(|timeline| timeline.frames.len().saturating_sub(1)).unwrap_or(0);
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
                timeline.frames.len().saturating_sub(2)..timeline.frames.len(),
            )).unwrap_or_default(),
            incoming_first_two_frames: in_timeline.map(|timeline| ac3_pcm_frame_diagnostics(
                timeline, plan.play_items.get(in_idx), edges.get(in_idx).map(Vec::as_slice).unwrap_or(&[]),
                0..timeline.frames.len().min(2),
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
    pub leading_unanchored_bytes: usize,
    pub leading_unanchored_packets: usize,
    pub elementary_start: Option<u64>,
    pub elementary_end: Option<u64>,
    /// Extracted TrueHD AUs whose source byte ranges overlap the unanchored prefix.
    pub truehd_access_units_overlapping_prefix: usize,
    /// Prefix bytes before the first extracted complete TrueHD AU, when one exists.
    pub prefix_bytes_before_first_truehd_au: Option<usize>,
    pub first_truehd_au_source_offset: Option<usize>,
    pub last_truehd_au_source_offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistBuildReport {
    pub disc_scan: DiscScanReport,
    pub audio_layout: String,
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
    writeln!(writer, "codec,play_item_index,clip_id,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,source_elementary_offset,byte_length,pts_90khz_subticks,duration_90khz_subticks,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,pts_provenance,pts_anchor_pes_index,pts_anchor_elementary_offset,pts_anchor_unwrapped_90khz,pts_anchor_frame_delta,selected_for_output")?;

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

fn write_audio_timing_csv(
    path: &Path,
    truehd: &[crate::PlayItemAudioTimeline],
    truehd_plan: &PlaylistFrameSelectionPlan,
    ac3: Option<&[crate::PlayItemAudioTimeline]>,
    ac3_plan: Option<&PlaylistFrameSelectionPlan>,
) -> Result<()> {
    let file = fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "codec,play_item_index,clip_id,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,source_elementary_offset,byte_length,pts_90khz_subticks,duration_90khz_subticks,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,pts_provenance,pts_anchor_pes_index,pts_anchor_elementary_offset,pts_anchor_unwrapped_90khz,pts_anchor_frame_delta,selected_for_output")?;
    let write_rows = |writer: &mut BufWriter<fs::File>, codec: &str,
        timelines: &[crate::PlayItemAudioTimeline], plan: &PlaylistFrameSelectionPlan| -> Result<()> {
        for (item_index, timeline) in timelines.iter().enumerate() {
            let selected = plan.play_items.get(item_index)
                .map(|item| item.selected_frame_indices.as_slice()).unwrap_or(&[]);
            for (frame_index, frame) in timeline.frames.iter().enumerate() {
                let fields = [
                    csv_field(codec),
                    timeline.play_item_index.map(|v| v.to_string()).unwrap_or_default(),
                    csv_field(&timeline.clip_id),
                    timeline.in_time_45khz.to_string(), timeline.out_time_45khz.to_string(),
                    frame_index.to_string(), frame.source_offset.to_string(), frame.byte_len.to_string(),
                    frame.pts_90khz_subticks.to_string(), frame.duration_90khz_subticks.to_string(),
                    frame.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                    frame.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                    csv_field(frame.pts_provenance.as_deref().unwrap_or("")),
                    frame.pts_anchor_pes_index.map(|v| v.to_string()).unwrap_or_default(),
                    frame.pts_anchor_elementary_offset.map(|v| v.to_string()).unwrap_or_default(),
                    frame.pts_anchor_unwrapped_90khz.map(|v| v.to_string()).unwrap_or_default(),
                    frame.pts_anchor_frame_delta.map(|v| v.to_string()).unwrap_or_default(),
                    selected.contains(&frame_index).to_string(),
                ];
                writeln!(writer, "{}", fields.join(","))?;
            }
        }
        Ok(())
    };
    write_rows(&mut writer, "TrueHD", truehd, truehd_plan)?;
    if let (Some(timelines), Some(plan)) = (ac3, ac3_plan) {
        write_rows(&mut writer, "AC-3", timelines, plan)?;
    }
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

fn boundary_has_distinct_presentation_pts(
    timelines: &[crate::PlayItemAudioTimeline],
    outgoing_item: usize,
    outgoing_frame: usize,
    incoming_item: usize,
    incoming_frame: usize,
) -> bool {
    boundary_presentation_pts(timelines, outgoing_item, outgoing_frame, incoming_item, incoming_frame)
        .is_some_and(|(outgoing, incoming)| outgoing != incoming)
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
    let Some(outgoing) = timelines.get(outgoing_item).and_then(|item| item.frames.get(outgoing_frame)) else {
        return false;
    };
    let Some(incoming) = timelines.get(incoming_item).and_then(|item| item.frames.get(incoming_frame)) else {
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
    let source_offset = timelines.get(item_index)?.frames.get(frame_index)?.source_offset;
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
            selected_frame_indices: (0..timeline.frames.len()).collect(),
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

#[derive(Debug, Clone, Copy)]
struct TrueHdMajorSyncEdge {
    source_offset: u64,
    major_sync: bool,
}

fn major_sync_edges_for_timeline(
    timeline: &crate::PlayItemAudioTimeline,
    ranges: &[crate::audio_split::TrueHdTimelineFrame],
) -> Vec<TrueHdMajorSyncEdge> {
    let mut edges = Vec::with_capacity(2);
    for frame in timeline.frames.first().into_iter().chain(timeline.frames.last()) {
        if let Some(au) = ranges.iter().find(|au| au.offset as u64 == frame.source_offset) {
            edges.push(TrueHdMajorSyncEdge { source_offset: frame.source_offset, major_sync: au.major_sync });
        }
    }
    edges
}

fn apply_pcm_duplicate_selection(
    timelines: &[crate::PlayItemAudioTimeline],
    edges: &[Vec<TrueHdPcmFrameEdge>],
    major_sync_edges: &[Vec<TrueHdMajorSyncEdge>],
    plan: &mut PlaylistFrameSelectionPlan,
) -> Result<usize> {
    ensure!(timelines.len() == plan.play_items.len(), "TrueHD timeline/plan counts differ");
    ensure!(major_sync_edges.len() == timelines.len(), "TrueHD major-sync/timeline counts differ");
    for (index, timeline) in timelines.iter().enumerate() {
        ensure!(!timeline.frames.is_empty(), "PlayItem {} has no retained TrueHD AUs", index + 1);
        if index > 0 {
            let condition = timeline.connection_condition
                .with_context(|| format!("PlayItem {} has no connection-condition metadata", index + 1))?;
            ensure!(condition == 5 || condition == 6,
                "PlayItem {} has unsupported/non-seamless connection condition {}; refusing to flatten it",
                index + 1, condition);
        }
    }
    let mut removed = 0usize;

    for (selection, timeline) in plan.play_items.iter_mut().zip(timelines) {
        selection.selected_frame_indices = (0..timeline.frames.len()).collect();
        selection.dropped_frame_indices.clear();
    }
    for connection in &mut plan.connections {
        connection.selection = None;
        if !matches!(connection.connection_condition, 5 | 6) { continue; }
        let out_index = connection.outgoing_play_item.saturating_sub(1);
        let in_index = connection.incoming_play_item.saturating_sub(1);
        let Some(out_timeline) = timelines.get(out_index) else { continue };
        let Some(in_timeline) = timelines.get(in_index) else { continue };
        let Some(out_frame_index) = out_timeline.frames.len().checked_sub(1) else { continue };
        if in_timeline.frames.is_empty() { continue; }
        let out_frame = &out_timeline.frames[out_frame_index];
        let in_frame = &in_timeline.frames[0];
        let distinct_pts = boundary_has_distinct_presentation_pts(
            timelines, out_index, out_frame_index, in_index, 0,
        );
        let same_presentation_unit = boundary_is_same_presentation_unit(
            timelines, out_index, out_frame_index, in_index, 0,
        );
        if !distinct_pts && !same_presentation_unit { continue; }
        let Some(out_edge) = pcm_edge_for_frame(timelines, edges, out_index, out_frame_index) else { continue };
        let Some(in_edge) = pcm_edge_for_frame(timelines, edges, in_index, 0) else { continue };
        if !pcm_duplicate_match(out_edge, in_edge) { continue; }

        let out_major = major_sync_edges.get(out_index).and_then(|ranges|
            ranges.iter().find(|range| range.source_offset == out_frame.source_offset))
            .map(|range| range.major_sync);
        let in_major = major_sync_edges.get(in_index).and_then(|ranges|
            ranges.iter().find(|range| range.source_offset == in_frame.source_offset))
            .map(|range| range.major_sync);
        // Preserve whichever copy is a major-sync AU. Prefer dropping the outgoing
        // minor AU; if it is a major sync, drop the incoming minor copy instead.
        let drop_location = match (out_major, in_major) {
            (Some(false), _) => Some((out_index, out_frame_index)),
            (Some(true), Some(false)) => Some((in_index, 0)),
            _ => None,
        };
        if let Some((item_index, frame_index)) = drop_location {
            let selection = &mut plan.play_items[item_index];
            selection.selected_frame_indices.retain(|index| *index != frame_index);
            selection.dropped_frame_indices.push(frame_index);
            removed += 1;
        }
    }
    plan.total_excess_before_90khz_subticks = 0;
    plan.total_excess_after_90khz_subticks = 0;
    Ok(removed)
}

fn truehd_pcm_edges_for_timeline(
    timeline: &crate::PlayItemAudioTimeline,
    evidence: &[crate::mixed_split::TrueHdPcmEdgeEvidence],
) -> Vec<TrueHdPcmFrameEdge> {
    pcm_edge_frame_indices(timeline.frames.len()).into_iter().filter_map(|frame_index| {
        let frame = timeline.frames.get(frame_index)?;
        let edge = evidence.iter().find(|entry| entry.source_offset == frame.source_offset)?;
        Some(TrueHdPcmFrameEdge {
            source_offset: edge.source_offset,
            sample_rate_hz: edge.sample_rate_hz,
            channel_count: edge.channel_count,
            first_sample: edge.first_sample,
            last_sample: edge.last_sample,
            head_local_peak_abs_delta: edge.head_local_peak_abs_delta,
            head_local_sum_squares: edge.head_local_sum_squares,
            head_local_delta_count: edge.head_local_delta_count,
            tail_local_peak_abs_delta: edge.tail_local_peak_abs_delta,
            tail_local_sum_squares: edge.tail_local_sum_squares,
            tail_local_delta_count: edge.tail_local_delta_count,
            pcm_samples: edge.pcm_samples.clone(),
        })
    }).collect()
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
        let frame = timeline.frames.get(frame_index)?;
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
                timeline.frames.len().saturating_sub(2)..timeline.frames.len(),
            )
        }).unwrap_or_default();
        let incoming_first_two_aus = timelines.get(in_idx).map(|timeline| {
            pcm_au_diagnostics_for_indices(
                timeline,
                in_selection,
                edges.get(in_idx).map(Vec::as_slice).unwrap_or(&[]),
                0..timeline.frames.len().min(2),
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
                timelines.get(out_idx).map(|item| item.frames.len().saturating_sub(1)).unwrap_or(0),
                in_idx,
                0,
            );
            if same_unit {
                let original_out = timelines.get(out_idx)
                    .and_then(|item| item.frames.len().checked_sub(1))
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
        let source = timeline.frames.get(frame_index).context("branch diagnostic frame out of range")?;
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
        ensure!(outgoing.frames.len() >= 2 && incoming.frames.len() >= 2,
            "branch diagnostic needs two boundary AUs on each side");
        let previous_index = outgoing.frames.len() - 2;
        let last_index = outgoing.frames.len() - 1;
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
        let a_m = i64::try_from(out_boundary - i128::from(outgoing.frames[last_index].pts_90khz_subticks))
            .context("outgoing boundary offset exceeds signed 64-bit range")?;
        let b_n = i64::try_from(i128::from(incoming.frames[0].pts_90khz_subticks) - in_boundary)
            .context("incoming boundary offset exceeds signed 64-bit range")?;
        let outgoing_excess = outgoing.frames[last_index].duration_90khz_subticks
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
        let source = timeline.frames.get(frame_index).context("AC-3 branch diagnostic frame out of range")?;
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
        ensure!(outgoing.frames.len() >= 2 && incoming.frames.len() >= 2,
            "AC-3 branch diagnostic needs two boundary frames on each side");
        let previous_index = outgoing.frames.len() - 2;
        let last_index = outgoing.frames.len() - 1;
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
        let a_m = i64::try_from(out_boundary - i128::from(outgoing.frames[last_index].pts_90khz_subticks))
            .context("AC-3 outgoing boundary offset exceeds signed 64-bit range")?;
        let b_n = i64::try_from(i128::from(incoming.frames[0].pts_90khz_subticks) - in_boundary)
            .context("AC-3 incoming boundary offset exceeds signed 64-bit range")?;
        let outgoing_excess = outgoing.frames[last_index].duration_90khz_subticks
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
        largest_gap_subticks: report.largest_gap_90khz_subticks,
        largest_overlap_subticks: report.largest_overlap_90khz_subticks,
        status: if report.timeline_gap_count == 0 && report.timeline_overlap_count == 0 {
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
    ensure!(matches!(audio_layout, "separate" | "interleaved" | "both"),
        "invalid audio layout {audio_layout:?}; expected separate, interleaved, or both");
    let scan = scan_disc_folder(disc_root, playlist)?;
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating output directory {}", output_dir.display()))?;
    cleanup_stale_work_directories(output_dir)?;

    let write_separate = matches!(audio_layout, "separate" | "both");
    let write_interleaved = matches!(audio_layout, "interleaved" | "both");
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
    let stream_plan = PlaylistStreamPlan::new(stream_items)
        .context("constructing playlist-wide streaming plan")?;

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
        let run = stream_plan.run_interleaved_with_separate_outputs(
            BufWriter::new(truehd_temp.reopen().context("reopening temporary TrueHD output")?),
            BufWriter::new(ac3_temp.reopen().context("reopening temporary AC-3 output")?),
            BufWriter::new(interleaved_temp_ref.reopen()
                .context("reopening temporary interleaved output")?),
            |_| Ok(()),
        ).context("streaming playlist into separate and interleaved outputs")?;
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
        let run = stream_plan.run(
            BufWriter::new(truehd_temp.reopen().context("reopening temporary TrueHD output")?),
            BufWriter::new(ac3_temp.reopen().context("reopening temporary AC-3 output")?),
            |_| Ok(()),
        ).context("streaming playlist into separate codec outputs")?;
        let mut truehd_writer = run.truehd_output;
        let mut ac3_writer = run.ac3_output;
        truehd_writer.flush().context("flushing streamed TrueHD output")?;
        ac3_writer.flush().context("flushing streamed AC-3 output")?;
        drop((truehd_writer, ac3_writer));
        truehd_temp.as_file().sync_all().context("syncing temporary TrueHD output")?;
        ac3_temp.as_file().sync_all().context("syncing temporary AC-3 output")?;
        (run.report, None)
    };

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
    let ac3_presence = ac3_counts.first().is_some_and(|count| *count > 0);
    ensure!(ac3_counts.iter().all(|count| (*count > 0) == ac3_presence),
        "AC-3 core presence differs between PlayItems; refusing to assemble an incomplete playlist AC-3 track");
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
        audio_layout: audio_layout.to_string(),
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
        warning: "TrueHD and AC-3 selection removes only confirmed PCM-matching boundary duplicates. Retained compressed frame/AU bytes and embedded timing fields are not retimed. AC-3 boundary PCM is decoded with a fresh decoder per frame; reference-disc and player interoperability have not yet been validated.".to_string(),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayItemTrueHdExtractorErrorDiagnostic {
    pub play_item_index: usize,
    pub clip_id: String,
    pub event: crate::mixed_split::TrueHdExtractorErrorEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistTimingReport {
    pub play_item_count: usize,
    pub truehd_access_unit_count: usize,
    pub ac3_frame_count: usize,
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
    pub video_timing_json: String,
    pub video_timing_boundaries_csv: String,
    pub video_timing_pes_csv: String,
    pub video_timing_access_units_csv: String,
    pub audio_timing_json: String,
    pub audio_timing_csv: String,
    #[serde(default)]
    pub audio_source_provenance_jsonl: String,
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
    let scan = scan_disc_folder(disc_root, playlist)?;
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating timing output directory {}", output_dir.display()))?;

    let video_timing_json_path = output_dir.join("video-timing.json");
    let video_timing_csv_path = output_dir.join("video-timing-boundaries.csv");
    let video_timing_pes_csv_path = output_dir.join("video-timing-pes.csv");
    let video_timing_access_units_csv_path = output_dir.join("video-timing-access-units.csv");
    let audio_timing_csv_path = output_dir.join("audio-timing.csv");
    let audio_source_provenance_jsonl_path = output_dir.join("audio-source-provenance.jsonl");
    let audio_timing_stream_path = output_dir.join(".audio-timing-stream.jsonl.tmp");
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
    // collector. Frame payloads/PCM are copied only into the bounded boundary
    // edge windows; source/PES provenance is written incrementally as JSONL.
    let capture = Rc::new(RefCell::new(
        PlaylistDiagnosticCapture::new(
            &scan.items, &audio_source_provenance_jsonl_path,
            full_audio_timing.then_some(audio_timing_stream_path.as_path()),
            include_truehd_internal_timing,
        )?
    ));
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
    let stream_plan = PlaylistStreamPlan::new(stream_items)
        .context("constructing authoritative diagnostic streaming plan")?;

    // Capture only the selected primary-video TS packets while the shared
    // playlist reader is already traversing each M2TS for audio. One temporary
    // packet spool per logical PlayItem keeps PID changes and repeated clips
    // distinct; the video codec parser still runs independently afterwards.
    let mut video_transport_spools = scan.items.iter()
        .map(|_| tempfile::tempfile().context("creating temporary per-PlayItem video transport spool"))
        .collect::<Result<Vec<_>>>()?;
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
        ensure!(ts.first() == Some(&0x47), "TS sync byte missing during shared video capture");
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == video_pid {
            video_transport_spools[active_video_item].write_all(packet)
                .context("writing selected video transport packet spool")?;
        }
        Ok(())
    };
    let event_capture = Rc::clone(&capture);
    let stream_report = stream_plan.run_observed_with_transport_packets(
        PlaylistDiagnosticObserver(Rc::clone(&capture)),
        PlaylistDiagnosticObserver(Rc::clone(&capture)),
        move |event| event_capture.borrow_mut().observe_pes_event(event),
        &mut capture_video_transport_packet,
    ).context("running authoritative playlist audio/video transport diagnostics")?;
    drop(capture_video_transport_packet);
    ensure!(stream_report.demux.continuity_errors == 0,
        "playlist audio PID schedule has {} transport continuity errors",
        stream_report.demux.continuity_errors);
    ensure!(stream_report.demux.transport_errors == 0,
        "playlist audio PID schedule has {} transport error indicators",
        stream_report.demux.transport_errors);
    capture.borrow_mut().finish()?;

    let mut truehd_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_timelines = Vec::with_capacity(scan.items.len());
    let mut truehd_pcm_edges = Vec::with_capacity(scan.items.len());
    let mut ac3_pcm_edges = Vec::with_capacity(scan.items.len());
    let mut truehd_major_sync_edges = Vec::with_capacity(scan.items.len());
    let mut truehd_ranges = Vec::with_capacity(scan.items.len());
    let mut play_item_reports = Vec::with_capacity(scan.items.len());
    let mut ac3_presence: Option<bool> = None;
    let mut truehd_access_unit_count = 0usize;
    let mut ac3_frame_count = 0usize;
    let mut pusi_prefix_play_items;
    let mut selection_decisions;
    let mut truehd_filtered_items = Vec::new();
    let mut elementary_bases = Vec::new();
    let mut truehd_decision_count = 0usize;
    let mut ac3_decision_count = 0usize;

    {
        let mut captured = capture.borrow_mut();
        pusi_prefix_play_items = captured.pusi_prefix.clone();
        selection_decisions = captured.decisions.clone();
        truehd_filtered_items = captured.truehd_filtered_items.clone();
        elementary_bases = captured.elementary_bases.clone();
        truehd_decision_count = captured.truehd_decision_count;
        ac3_decision_count = captured.ac3_decision_count;
        for (index, item) in scan.items.iter().enumerate() {
            let item_capture = &mut captured.item_captures[index];
            truehd_access_unit_count = truehd_access_unit_count
                .saturating_add(item_capture.truehd_all_frames);
            ac3_frame_count = ac3_frame_count.saturating_add(item_capture.ac3_all_frames);

            let has_ac3 = item_capture.ac3_all_frames > 0;
            if let Some(previous) = ac3_presence {
                ensure!(previous == has_ac3,
                    "AC-3 core presence differs between PlayItems; timing report cannot describe a complete playlist AC-3 track");
            } else {
                ac3_presence = Some(has_ac3);
            }

            let mut truehd_timeline = truehd_timeline_from_compact_frames(
                &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                &item_capture.truehd_timeline_frames,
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
                timeline.connection_condition = Some(item.connection_condition);
                timeline.source_path = Some(item.stream_path.clone().into());
                Some(timeline)
            } else {
                None
            };

            let truehd_timeline_frames = truehd_timeline.frames.len();
            let ac3_timeline_frames = ac3_timeline.as_ref().map_or(0, |timeline| timeline.frames.len());
            truehd_major_sync_edges.push(major_sync_edges_for_timeline(
                &truehd_timeline, &item_capture.truehd_timeline_frames,
            ));
            truehd_pcm_edges.push(std::mem::take(&mut item_capture.truehd_pcm_first));
            ac3_pcm_edges.push(std::mem::take(&mut item_capture.ac3_pcm_first));
            truehd_ranges.push(std::mem::take(&mut item_capture.truehd_ranges));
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

    let mut video_collector = crate::video_timing::VideoTimingCollector::new(scan.items.len());
    for (item, transport_spool) in scan.items.iter().zip(video_transport_spools.iter_mut()) {
        transport_spool.flush().context("flushing shared-pass video transport spool")?;
        video_collector.push_item_from_transport_spool(item, transport_spool);
    }
    let video_timing = video_collector.finish();
    crate::write_json(&video_timing, &video_timing_json_path)?;
    crate::video_timing::write_boundaries_csv(&video_timing, &video_timing_csv_path)?;
    crate::video_timing::write_pes_csv(&video_timing, &video_timing_pes_csv_path)?;
    crate::video_timing::write_access_units_csv(&video_timing, &video_timing_access_units_csv_path)?;

    let truehd_extractor_errors = stream_report.truehd.extractor_errors;
    let truehd_parse_errors = stream_report.truehd.parse_errors;
    let truehd_decode_errors = stream_report.truehd.decode_errors;
    let mut truehd_extractor_error_events = Vec::<PlayItemTrueHdExtractorErrorDiagnostic>::new();
    let mut truehd_extractor_error_events_omitted = stream_report.truehd.extractor_error_events_omitted;
    for event in &stream_report.truehd.extractor_error_events {
        let source_au = truehd_filtered_items.iter().find(|(filtered_offset, _, _, byte_len)|
            filtered_offset.saturating_add(*byte_len) == event.last_complete_au_end_offset
        );
        if let Some((_, item_index, source_offset, byte_len)) = source_au {
            let mut mapped_event = event.clone();
            mapped_event.last_complete_source_end_offset = Some(
                usize::try_from(source_offset.saturating_add(*byte_len as u64))
                    .context("mapped TrueHD extractor source offset exceeds usize")?
            );
            truehd_extractor_error_events.push(PlayItemTrueHdExtractorErrorDiagnostic {
                play_item_index: scan.items[*item_index].index,
                clip_id: scan.items[*item_index].clip_id.clone(),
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

    if let Some(writer) = truehd_internal_timing_writer.as_mut() {
        for ((item, ranges), timeline) in scan.items.iter()
            .zip(truehd_ranges.iter().cloned())
            .zip(&truehd_timelines)
        {
            writer.write_item(item, ranges, timeline)?;
        }
    }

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
    crate::write_json(&serde_json::json!({
        "note": "Leading PUSI=0 TS payload before the first PUSI=1 PES start is retained as unanchored elementary-stream bytes and has no directly associated PTS. If the clip begins mid-AU, the incomplete leading AU cannot be reconstructed; the TrueHD extractor may resynchronise at the next complete AU. The overlap count includes extracted TrueHD AUs whose source byte ranges intersect the prefix. prefix_bytes_before_first_truehd_au measures how much of the prefix precedes the first extracted complete AU.",
        "play_items": &pusi_prefix_play_items
    }), &pusi_prefix_json_path)?;
    let mut pusi_prefix_csv = String::from(
        "play_item_index,clip_id,pid,leading_unanchored_bytes,leading_unanchored_packets,elementary_start,elementary_end,truehd_access_units_overlapping_prefix,prefix_bytes_before_first_truehd_au,first_truehd_au_source_offset,last_truehd_au_source_offset\n"
    );
    for row in &pusi_prefix_play_items {
        pusi_prefix_csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\n",
            row.play_item_index, csv_field(&row.clip_id), row.pid,
            row.leading_unanchored_bytes, row.leading_unanchored_packets,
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
        "note": if full_audio_timing { "Per-PlayItem audio timing summaries. The optional companion CSV contains one row per trimmed TrueHD/AC-3 AU." } else { "Per-PlayItem audio timing summaries. The all-frame audio-timing.csv is omitted unless --full-audio-timing is requested." },
        "timebase": av_timing.timebase,
        "truehd": av_timing.audio_play_items.iter().filter(|row| row.codec == "TrueHD").collect::<Vec<_>>(),
        "ac3": av_timing.audio_play_items.iter().filter(|row| row.codec == "AC-3").collect::<Vec<_>>()
    }), &audio_timing_json_path)?;
    if full_audio_timing {
        write_audio_timing_csv_from_stream(
            &audio_timing_csv_path, &audio_timing_stream_path, &selection_decisions,
        )?;
        fs::remove_file(&audio_timing_stream_path)
            .with_context(|| format!("removing streamed timing scratch file {}", audio_timing_stream_path.display()))?;
    }
    let truehd_extractor_error_json_path = output_dir.join("truehd-extractor-errors.json");
    crate::write_json(&serde_json::json!({
        "note": "Unexpected extractor errors and incomplete EOF tails are attached to their PlayItem and clip. A terminal InsufficientData result is treated as normal termination and omitted when the last complete AU ends exactly at the filtered input frontier. filtered_input_end_offset is the end of bytes supplied to the extractor; last_complete_au_end_offset is the end of the last complete AU accepted by the caller. unconsumed_filtered_bytes is the remaining filtered input between those offsets. Source offsets are supplied only where the filtered-to-source run map covers the relevant byte; these values identify the input frontier/tail, not an asserted exact failing byte.",
        "extractor_error_count": truehd_extractor_errors,
        "events_omitted_after_per_play_item_cap": truehd_extractor_error_events_omitted,
        "events": &truehd_extractor_error_events
    }), &truehd_extractor_error_json_path)?;

    let av_timing_json_path = output_dir.join("av-boundaries.json");
    crate::write_json(&av_timing, &av_timing_json_path)?;

    Ok(PlaylistTimingReport {
        play_item_count: scan.items.len(),
        truehd_access_unit_count,
        ac3_frame_count,
        duplicate_truehd_aus_removed,
        duplicate_ac3_frames_removed,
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
        pusi_prefix_json: pusi_prefix_json_path.display().to_string(),
        pusi_prefix_csv: pusi_prefix_csv_path.display().to_string(),
        video_timing_json: video_timing_json_path.display().to_string(),
        video_timing_boundaries_csv: video_timing_csv_path.display().to_string(),
        video_timing_pes_csv: video_timing_pes_csv_path.display().to_string(),
        video_timing_access_units_csv: video_timing_access_units_csv_path.display().to_string(),
        audio_timing_json: audio_timing_json_path.display().to_string(),
        audio_timing_csv: if full_audio_timing { audio_timing_csv_path.display().to_string() } else { String::new() },
        audio_source_provenance_jsonl: audio_source_provenance_jsonl_path.display().to_string(),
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
mod pcm_duplicate_selection_tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemAudioTimeline, PlayItemFrameSelection};

    fn timeline(clip: &str, item: usize, offsets: [u64; 2]) -> PlayItemAudioTimeline {
        PlayItemAudioTimeline {
            clip_id: clip.into(),
            play_item_index: Some(item),
            connection_condition: Some(5),
            source_path: None,
            in_time_45khz: 0,
            out_time_45khz: 100,
            frames: offsets.into_iter().enumerate().map(|(index, offset)| PlaylistAudioFrame {
                source_offset: offset,
                byte_len: 16,
                pts_90khz_subticks: index as i64 * 75 * PTS_SUBTICKS_PER_TICK,
                duration_90khz_subticks: 75 * PTS_SUBTICKS_PER_TICK,
                containing_pes_pts_90khz: None,
                containing_pes_unwrapped_pts_90khz: None,
                pts_provenance: None,
                pts_anchor_pes_index: None,
                pts_anchor_elementary_offset: None,
                pts_anchor_unwrapped_90khz: None,
                pts_anchor_frame_delta: None,
            }).collect(),
        }
    }

    fn matching_samples() -> Vec<[i32; 16]> {
        (0..40).map(|index| {
            let mut sample = [0; 16];
            sample[0] = 10_000 + index;
            sample[1] = -5_000 + index * 2;
            sample
        }).collect()
    }

    fn edge(offset: u64, samples: Vec<[i32; 16]>) -> TrueHdPcmFrameEdge {
        TrueHdPcmFrameEdge {
            source_offset: offset,
            sample_rate_hz: Some(48_000),
            channel_count: Some(2),
            first_sample: samples.first().copied(),
            last_sample: samples.last().copied(),
            head_local_peak_abs_delta: None,
            head_local_sum_squares: None,
            head_local_delta_count: 0,
            tail_local_peak_abs_delta: None,
            tail_local_sum_squares: None,
            tail_local_delta_count: 0,
            pcm_samples: Some(samples),
        }
    }

    fn selection_plan() -> PlaylistFrameSelectionPlan {
        PlaylistFrameSelectionPlan {
            play_items: vec![
                PlayItemFrameSelection {
                    clip_id: "out".into(), play_item_index: Some(1),
                    selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![],
                },
                PlayItemFrameSelection {
                    clip_id: "in".into(), play_item_index: Some(2),
                    selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![],
                },
            ],
            connections: vec![ConnectionPlanEntry {
                outgoing_play_item: 1, incoming_play_item: 2,
                connection_condition: 5, selection: None,
            }],
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        }
    }

    fn source_ranges(out_major: bool, in_major: bool) -> Vec<Vec<TrueHdMajorSyncEdge>> {
        vec![
            vec![TrueHdMajorSyncEdge { source_offset: 20, major_sync: out_major }],
            vec![TrueHdMajorSyncEdge { source_offset: 30, major_sync: in_major }],
        ]
    }

    fn fixture(out_major: bool, in_major: bool) -> (
        Vec<PlayItemAudioTimeline>, Vec<Vec<TrueHdPcmFrameEdge>>,
        Vec<Vec<TrueHdMajorSyncEdge>>, PlaylistFrameSelectionPlan
    ) {
        let samples = matching_samples();
        (
            vec![timeline("out", 1, [10, 20]), timeline("in", 2, [30, 40])],
            vec![vec![edge(20, samples.clone())], vec![edge(30, samples)]],
            source_ranges(out_major, in_major),
            selection_plan(),
        )
    }

    #[test]
    fn removes_outgoing_minor_duplicate_and_preserves_incoming_copy() {
        let (timelines, edges, ranges, mut plan) = fixture(false, true);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].selected_frame_indices, vec![0]);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
        assert_eq!(plan.play_items[1].selected_frame_indices, vec![0, 1]);
    }

    #[test]
    fn removes_incoming_minor_copy_when_outgoing_is_major_sync() {
        let (timelines, edges, ranges, mut plan) = fixture(true, false);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].selected_frame_indices, vec![0, 1]);
        assert_eq!(plan.play_items[1].selected_frame_indices, vec![1]);
        assert_eq!(plan.play_items[1].dropped_frame_indices, vec![0]);
    }

    #[test]
    fn retains_both_copies_when_both_are_major_syncs() {
        let (timelines, edges, ranges, mut plan) = fixture(true, true);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert_eq!(plan.play_items[0].selected_frame_indices, vec![0, 1]);
        assert_eq!(plan.play_items[1].selected_frame_indices, vec![0, 1]);
    }

    #[test]
    fn does_not_remove_a_near_match_that_exceeds_the_pcm_error_threshold() {
        let (timelines, mut edges, ranges, mut plan) = fixture(false, false);
        edges[1][0].pcm_samples.as_mut().unwrap()[0][0] += 1_000;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert_eq!(plan.play_items[0].selected_frame_indices, vec![0, 1]);
        assert_eq!(plan.play_items[1].selected_frame_indices, vec![0, 1]);
    }

    #[test]
    fn does_not_remove_when_full_pcm_is_unavailable() {
        let (timelines, mut edges, ranges, mut plan) = fixture(false, false);
        edges[1][0].pcm_samples = None;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
    }

    #[test]
    fn applies_pcm_duplicate_selection_to_cc6_when_pts_are_distinct() {
        let (mut timelines, edges, ranges, mut plan) = fixture(false, true);
        timelines[1].connection_condition = Some(6);
        plan.connections[0].connection_condition = 6;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
    }

    fn configure_cc6(
        timelines: &mut [PlayItemAudioTimeline],
        plan: &mut PlaylistFrameSelectionPlan,
    ) {
        timelines[1].connection_condition = Some(6);
        plan.connections[0].connection_condition = 6;
    }

    #[test]
    fn cc6_drops_outgoing_minor_copy_when_incoming_is_major_sync() {
        let (mut timelines, edges, ranges, mut plan) = fixture(false, true);
        configure_cc6(&mut timelines, &mut plan);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
        assert!(plan.play_items[1].selected_frame_indices.contains(&0));
    }

    #[test]
    fn cc6_drops_incoming_minor_copy_when_outgoing_is_major_sync() {
        let (mut timelines, edges, ranges, mut plan) = fixture(true, false);
        configure_cc6(&mut timelines, &mut plan);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert!(plan.play_items[0].selected_frame_indices.contains(&1));
        assert_eq!(plan.play_items[1].dropped_frame_indices, vec![0]);
    }

    #[test]
    fn cc6_retains_both_matching_copies_when_both_are_major_syncs() {
        let (mut timelines, edges, ranges, mut plan) = fixture(true, true);
        configure_cc6(&mut timelines, &mut plan);
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert!(plan.play_items[0].selected_frame_indices.contains(&1));
        assert!(plan.play_items[1].selected_frame_indices.contains(&0));
    }

    #[test]
    fn cc6_retains_both_matching_copies_when_major_sync_status_is_unknown() {
        let (mut timelines, edges, mut ranges, mut plan) = fixture(true, false);
        configure_cc6(&mut timelines, &mut plan);
        ranges[1].clear();
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert!(plan.play_items[0].selected_frame_indices.contains(&1));
        assert!(plan.play_items[1].selected_frame_indices.contains(&0));
    }

    #[test]
    fn removes_one_view_of_the_same_presentation_unit_when_pcm_matches() {
        let (mut timelines, edges, ranges, mut plan) = fixture(false, false);
        timelines[1].frames[0].pts_90khz_subticks = -125 * PTS_SUBTICKS_PER_TICK;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
        assert!(plan.play_items[1].selected_frame_indices.contains(&0));
    }

    #[test]
    fn retains_same_presentation_pts_when_pcm_differs() {
        let (mut timelines, mut edges, ranges, mut plan) = fixture(false, false);
        timelines[1].frames[0].pts_90khz_subticks = -125 * PTS_SUBTICKS_PER_TICK;
        edges[1][0].pcm_samples.as_mut().unwrap()[0][0] += 1_000;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert!(plan.play_items[0].dropped_frame_indices.is_empty());
        assert!(plan.play_items[1].dropped_frame_indices.is_empty());
    }

    #[test]
    fn retains_same_presentation_pts_when_durations_differ() {
        let (mut timelines, edges, ranges, mut plan) = fixture(false, false);
        timelines[1].frames[0].pts_90khz_subticks = -125 * PTS_SUBTICKS_PER_TICK;
        timelines[1].frames[0].duration_90khz_subticks += 1;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
        assert!(plan.play_items[0].dropped_frame_indices.is_empty());
    }
}

#[cfg(test)]
mod ac3_pcm_duplicate_tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemAudioTimeline, PTS_SUBTICKS_PER_TICK};

    fn timeline(clip: &str, play_item_index: usize, condition: u8, offset: u64) -> PlayItemAudioTimeline {
        PlayItemAudioTimeline {
            clip_id: clip.into(),
            play_item_index: Some(play_item_index),
            connection_condition: Some(condition),
            source_path: None,
            in_time_45khz: 1_000,
            out_time_45khz: 2_000,
            frames: vec![
                PlaylistAudioFrame {
                    source_offset: offset, byte_len: 128,
                    pts_90khz_subticks: 1_900 * PTS_SUBTICKS_PER_TICK,
                    duration_90khz_subticks: 2_880 * PTS_SUBTICKS_PER_TICK,
                    containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None, pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,
                },
                PlaylistAudioFrame {
                    source_offset: offset + 128, byte_len: 128,
                    pts_90khz_subticks: 1_975 * PTS_SUBTICKS_PER_TICK,
                    duration_90khz_subticks: 2_880 * PTS_SUBTICKS_PER_TICK,
                    containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None, pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,
                },
            ],
        }
    }

    fn edge(offset: u64, samples: Vec<f32>) -> Ac3PcmFrameEdge {
        Ac3PcmFrameEdge {
            source_offset: offset, sample_rate_hz: 48_000, channel_count: 1,
            frame_complete: true, crc1_valid: Some(true), crc2_valid: Some(true),
            pcm_channels: vec![samples], decode_error: None,
        }
    }

    #[test]
    fn drops_outgoing_ac3_frame_only_when_pcm_matches() {
        let a = timeline("00001", 1, 5, 100);
        let b = timeline("00002", 2, 5, 500);
        let samples: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.071).sin()).collect();
        let edges = vec![
            vec![edge(228, samples.clone())],
            vec![edge(500, samples)],
        ];
        let mut plan = initial_pcm_selection_plan(&[a.clone(), b.clone()]).unwrap();
        let removed = apply_ac3_pcm_duplicate_selection(&[a, b], &edges, &mut plan).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
        assert!(plan.play_items[1].selected_frame_indices.contains(&0));
    }

    #[test]
    fn preserves_ac3_frames_when_pcm_differs() {
        let a = timeline("00001", 1, 5, 100);
        let b = timeline("00002", 2, 5, 500);
        let left: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.071).sin()).collect();
        let right: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.113).cos()).collect();
        let edges = vec![vec![edge(228, left)], vec![edge(500, right)]];
        let mut plan = initial_pcm_selection_plan(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(apply_ac3_pcm_duplicate_selection(&[a.clone(), b.clone()], &edges, &mut plan).unwrap(), 0);
        assert!(plan.play_items[0].dropped_frame_indices.is_empty());
    }

    #[test]
    fn applies_pcm_duplicate_selection_to_cc6_when_pts_are_distinct() {
        let a = timeline("00001", 1, 5, 100);
        let b = timeline("00002", 2, 6, 500);
        let samples: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.071).sin()).collect();
        let edges = vec![vec![edge(228, samples.clone())], vec![edge(500, samples)]];
        let mut plan = initial_pcm_selection_plan(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(apply_ac3_pcm_duplicate_selection(&[a, b], &edges, &mut plan).unwrap(), 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
    }

    #[test]
    fn removes_one_ac3_view_of_the_same_presentation_unit_when_pcm_matches() {
        let a = timeline("00001", 1, 5, 100);
        let mut b = timeline("00002", 2, 6, 500);
        b.frames[0].pts_90khz_subticks = -25 * PTS_SUBTICKS_PER_TICK;
        b.frames[1].pts_90khz_subticks = 1_975 * PTS_SUBTICKS_PER_TICK;
        let samples: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.071).sin()).collect();
        let edges = vec![vec![edge(228, samples.clone())], vec![edge(500, samples)]];
        let mut plan = initial_pcm_selection_plan(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(apply_ac3_pcm_duplicate_selection(&[a, b], &edges, &mut plan).unwrap(), 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, vec![1]);
    }

    #[test]
    fn retains_ac3_frames_at_same_pts_when_pcm_differs() {
        let a = timeline("00001", 1, 5, 100);
        let mut b = timeline("00002", 2, 6, 500);
        b.frames[0].pts_90khz_subticks = -25 * PTS_SUBTICKS_PER_TICK;
        b.frames[1].pts_90khz_subticks = 1_975 * PTS_SUBTICKS_PER_TICK;
        let left: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.071).sin()).collect();
        let right: Vec<f32> = (0..256).map(|i| ((i as f32) * 0.113).cos()).collect();
        let edges = vec![vec![edge(228, left)], vec![edge(500, right)]];
        let mut plan = initial_pcm_selection_plan(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(apply_ac3_pcm_duplicate_selection(&[a, b], &edges, &mut plan).unwrap(), 0);
    }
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
            disposition: FrameDisposition::Dropped,
            reason: "drop_outgoing_minor_sync_duplicate",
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
