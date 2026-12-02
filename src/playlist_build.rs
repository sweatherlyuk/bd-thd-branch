//! One-command candidate playlist track builder.
//!
//! Produces separate, interleaved, or both candidate elementary-stream layouts.
//! It repairs PCM-derived restart-header checks in the unpublished candidate and validates the rewritten output; reference/player correctness remains separate.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io::{BufReader, BufWriter, Read, Write}, path::Path, time::{Duration, Instant}};

use crate::{
    ac3_timeline_from_frames, assemble_interleaved_track_to_writer, assemble_selected_track_to_writer, demux_pid, find_ac3_candidates,
    plan_playlist_frames, repair_truehd_file, scan_disc_folder, split_mixed_clip_for_playitem, TrueHdStreamValidator,
    trim_playitem_timeline, truehd_timeline_from_frames, AssembledTrackReport,
    DiscScanReport, InterleavedTrackReport, PlaylistFrameSelectionPlan, PlayItemFrameSelection,
    ConnectionPlanEntry, PTS_SUBTICKS_PER_TICK,
};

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
    pub es_path: Option<String>,
    pub pes_report_path: Option<String>,
    pub item_report_path: Option<String>,
    pub split_report_path: Option<String>,
    pub truehd_clip_path: Option<String>,
    pub ac3_clip_path: Option<String>,
    pub truehd_frames: usize,
    pub ac3_frames: usize,
    pub truehd_timeline_frames: usize,
    pub ac3_timeline_frames: usize,
    pub video: crate::video_timing::VideoPlayItemDiagnostic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistBuildReport {
    pub disc_scan: DiscScanReport,
    pub audio_layout: String,
    pub debug_files_retained: bool,
    pub play_items: Vec<BuiltPlayItemReport>,
    pub video_timing: crate::video_timing::VideoTimingReport,
    pub video_timing_json: String,
    pub video_timing_csv: String,
    pub video_timing_pes_csv: String,
    pub video_timing_access_units_csv: String,
    pub av_timing_json: String,
    pub truehd_output: Option<String>,
    pub ac3_output: Option<String>,
    pub interleaved_output: Option<String>,
    pub interleaved_assembly: Option<InterleavedTrackReport>,
    pub interleaved_mkvmerge_sync_ms: Option<f64>,
    pub truehd_plan: PlaylistFrameSelectionPlan,
    pub duplicate_truehd_aus_removed: usize,
    pub truehd_branch_timing: Vec<TrueHdBranchTimingDiagnostic>,
    pub truehd_branch_timing_json: String,
    pub truehd_branch_timing_csv: String,
    pub truehd_internal_timing_json: String,
    pub truehd_internal_timing_csv: String,
    pub truehd_internal_boundaries_csv: String,
    pub truehd_pcm_boundary: Vec<TrueHdPcmBoundaryDiagnostic>,
    pub truehd_pcm_boundary_json: String,
    pub ac3_plan: Option<PlaylistFrameSelectionPlan>,
    pub truehd_assembly: AssembledTrackReport,
    pub ac3_assembly: Option<AssembledTrackReport>,
    /// Whether the assembled playlist TrueHD stream was fully inspected/decoded.
    pub truehd_inspection_performed: bool,
    /// Time spent feeding the incremental parser/decoder, excluding source reads and output writes.
    pub truehd_validation_elapsed_ms: Option<u64>,
    /// Whether final assembled TrueHD output validation was skipped by explicit request.
    pub output_file_validation_skipped: bool,
    pub truehd_parse_errors: Option<usize>,
    /// `None` means inspection was skipped (normal non-debug processing).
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
    /// Not applicable: TrueHD and its AC-3 core are parallel representations, not one sequential timeline.
    pub interleaved_timeline_continuity: Option<TimelineContinuityCheck>,
    pub truehd_mkvmerge_sync_ms: f64,
    pub ac3_mkvmerge_sync_ms: Option<f64>,
    pub mkvmerge_command: String,
    pub warning: String,
    pub audio_audit_json: String,
    pub audio_audit_csv: String,
    pub audio_timing_json: String,
    pub audio_timing_csv: String,
    pub truehd_timecodes: Option<String>,
    pub ac3_timecodes: Option<String>,
    pub interleaved_timecodes: Option<String>,
}



fn audio_timing_rows(
    codec: &str,
    timelines: &[crate::PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    for (item_index, timeline) in timelines.iter().enumerate() {
        let selected = plan.play_items.get(item_index)
            .map(|item| item.selected_frame_indices.as_slice()).unwrap_or(&[]);
        for (frame_index, frame) in timeline.frames.iter().enumerate() {
            rows.push(serde_json::json!({
                "codec": codec,
                "play_item_index": timeline.play_item_index,
                "clip_id": timeline.clip_id,
                "mpls_in_time_45khz": timeline.in_time_45khz,
                "mpls_out_time_45khz": timeline.out_time_45khz,
                "access_unit_index": frame_index,
                "source_elementary_offset": frame.source_offset,
                "byte_length": frame.byte_len,
                "pts_90khz_subticks": frame.pts_90khz_subticks,
                "duration_90khz_subticks": frame.duration_90khz_subticks,
                "containing_pes_pts_90khz": frame.containing_pes_pts_90khz,
                "containing_pes_unwrapped_pts_90khz": frame.containing_pes_unwrapped_pts_90khz,
                "pts_provenance": frame.pts_provenance,
                "pts_anchor_pes_index": frame.pts_anchor_pes_index,
                "pts_anchor_elementary_offset": frame.pts_anchor_elementary_offset,
                "pts_anchor_unwrapped_90khz": frame.pts_anchor_unwrapped_90khz,
                "pts_anchor_frame_delta": frame.pts_anchor_frame_delta,
                "selected_for_output": selected.contains(&frame_index),
            }));
        }
    }
    rows
}

fn csv_field(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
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
fn apply_pcm_duplicate_selection(
    timelines: &[crate::PlayItemAudioTimeline],
    edges: &[Vec<TrueHdPcmFrameEdge>],
    source_ranges: &[Vec<crate::audio_split::TrueHdRange>],
    plan: &mut PlaylistFrameSelectionPlan,
) -> Result<usize> {
    ensure!(timelines.len() == plan.play_items.len(), "TrueHD timeline/plan counts differ");
    ensure!(source_ranges.len() == timelines.len(), "TrueHD source-range/timeline counts differ");
    for (index, timeline) in timelines.iter().enumerate() {
        ensure!(timeline.frames.len() >= 2, "PlayItem {} has fewer than two TrueHD AUs", index + 1);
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
        if connection.connection_condition != 5 { continue; }
        let out_index = connection.outgoing_play_item.saturating_sub(1);
        let in_index = connection.incoming_play_item.saturating_sub(1);
        let Some(out_timeline) = timelines.get(out_index) else { continue };
        let Some(in_timeline) = timelines.get(in_index) else { continue };
        let Some(out_frame_index) = out_timeline.frames.len().checked_sub(1) else { continue };
        if in_timeline.frames.is_empty() { continue; }
        let out_frame = &out_timeline.frames[out_frame_index];
        let in_frame = &in_timeline.frames[0];
        let Some(out_edge) = pcm_edge_for_frame(timelines, edges, out_index, out_frame_index) else { continue };
        let Some(in_edge) = pcm_edge_for_frame(timelines, edges, in_index, 0) else { continue };
        if !pcm_duplicate_match(out_edge, in_edge) { continue; }

        let out_major = source_ranges.get(out_index).and_then(|ranges|
            ranges.iter().find(|range| range.offset as u64 == out_frame.source_offset))
            .map(|range| range.major_sync);
        let in_major = source_ranges.get(in_index).and_then(|ranges|
            ranges.iter().find(|range| range.offset as u64 == in_frame.source_offset))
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

        if let (Some(out), Some(input)) = (outgoing, incoming) {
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
    let mut carried_excess = plan.total_excess_before_90khz_subticks;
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
        let selection = connection.selection;
        let excess_before = selection
            .map(|value| value.total_excess_before_90khz_subticks)
            .unwrap_or(carried_excess);
        let excess_after = selection
            .map(|value| value.total_excess_after_90khz_subticks)
            .unwrap_or(carried_excess);
        carried_excess = excess_after;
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
            a_m_90khz_subticks: selection.map(|value| value.a_m_90khz_subticks),
            b_n_90khz_subticks: selection.map(|value| value.b_n_90khz_subticks),
            outgoing_excess_90khz_subticks: selection.map(|value| value.outgoing_excess_90khz_subticks),
            incoming_excess_90khz_subticks: selection.map(|value| value.incoming_excess_90khz_subticks),
            total_excess_before_90khz_subticks: excess_before,
            total_excess_after_90khz_subticks: excess_after,
            decision: if let Some(value) = selection {
                format!(
                    "CC=5: outgoing_last={}, incoming_first={}, accumulated_excess_before={}, after={}",
                    if value.process_outgoing_last { "keep" } else { "drop" },
                    if value.process_incoming_first { "keep" } else { "drop" },
                    value.total_excess_before_90khz_subticks,
                    value.total_excess_after_90khz_subticks
                )
            } else {
                format!("CC={}: preserve boundary AUs (no splice arithmetic)", connection.connection_condition)
            },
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
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},\"{}\"\n",
                d.outgoing_play_item, d.incoming_play_item, d.outgoing_clip_id, d.incoming_clip_id,
                d.connection_condition, d.outgoing_out_time_45khz, d.incoming_in_time_45khz,
                role, f.frame_index, f.source_offset, f.byte_len, f.pts_90khz_subticks,
                f.duration_90khz_subticks, f.selected_for_output,
                f.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_provenance.as_deref().unwrap_or(""),
                f.pts_anchor_pes_index.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_elementary_offset.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_unwrapped_90khz.map(|v| v.to_string()).unwrap_or_default(),
                f.pts_anchor_frame_delta.map(|v| v.to_string()).unwrap_or_default(),
                d.a_m_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.b_n_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.outgoing_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.incoming_excess_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
                d.total_excess_before_90khz_subticks, d.total_excess_after_90khz_subticks,
                d.decision.replace('"', "\"\"")
            ));
        }
    }
    fs::write(path, csv).with_context(|| format!("writing {}", path.display()))
}

fn sync_ms(report: &AssembledTrackReport) -> f64 {
    report.initial_offset_90khz_subticks as f64
        / (90.0 * PTS_SUBTICKS_PER_TICK as f64)
}

fn interleaved_sync_ms(report: &InterleavedTrackReport) -> f64 {
    report.initial_offset_90khz_subticks as f64
        / (90.0 * PTS_SUBTICKS_PER_TICK as f64)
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
/// Intermediate diagnostics are retained only when `debug` is true.
/// Final assembled-stream validation runs by default; `skip_output_file_validation` opts out.
pub fn build_playlist_candidates(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
    audio_layout: &str,
    skip_output_file_validation: bool,
) -> Result<PlaylistBuildReport> {
    // Process never retains diagnostic/intermediate files; use generate-timings instead.
    let debug = false;
    ensure!(matches!(audio_layout, "separate" | "interleaved" | "both"),
        "invalid audio layout {audio_layout:?}; expected separate, interleaved, or both");
    let scan = scan_disc_folder(disc_root, playlist)?;
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating output directory {}", output_dir.display()))?;
    // Video inspection is independent of audio selection and cached per unique clip/PID.
    let video_timing = crate::video_timing::collect(&scan.items);
    let video_timing_json_path = output_dir.join("video-timing.json");
    let video_timing_csv_path = output_dir.join("video-timing-boundaries.csv");
    let video_timing_pes_csv_path = output_dir.join("video-timing-pes.csv");
    let video_timing_access_units_csv_path = output_dir.join("video-timing-access-units.csv");
    if debug {
        crate::write_json(&video_timing, &video_timing_json_path)?;
        crate::video_timing::write_boundaries_csv(&video_timing, &video_timing_csv_path)?;
        crate::video_timing::write_pes_csv(&video_timing, &video_timing_pes_csv_path)?;
        crate::video_timing::write_access_units_csv(&video_timing, &video_timing_access_units_csv_path)?;
    }

    // A previous run may have been interrupted, leaving its temporary directory behind.
    // Clean only our own prefixed work directories; preserve all other user content.
    cleanup_stale_work_directories(output_dir)?;

    // The assembler reads source byte ranges back from disk. Keep temporary
    // elementary payloads alive until every selected track has been assembled,
    // but do not leave them in the user's output directory unless --debug is set.
    let temporary_working_directory = tempfile::Builder::new()
        .prefix(".bd-thd-branch-work-")
        .tempdir_in(output_dir)
        .context("creating temporary processing directory")?;
    let working_dir = temporary_working_directory.path();

    let mut truehd_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_presence: Option<bool> = None;
    let mut play_item_reports = Vec::with_capacity(scan.items.len());
    let mut truehd_source_frames: Vec<Vec<crate::audio_audit::AuditSourceFrame>> = Vec::with_capacity(scan.items.len());
    let mut truehd_internal_ranges: Vec<Vec<crate::audio_split::TrueHdRange>> = Vec::with_capacity(scan.items.len());
    let mut truehd_pcm_edges: Vec<Vec<TrueHdPcmFrameEdge>> = Vec::with_capacity(scan.items.len());
    let mut ac3_source_frames: Vec<Vec<crate::audio_audit::AuditSourceFrame>> = Vec::with_capacity(scan.items.len());

    for item in &scan.items {
        let video_diagnostic = video_timing.play_items.get(item.index.saturating_sub(1))
            .cloned().context("video timing diagnostic missing for PlayItem")?;
        ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}",
            item.index, item.stream_path);
        ensure!(item.matched_truehd_pids.len() == 1,
            "PlayItem {} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
            item.index, item.clip_id, item.matched_truehd_pids.len());
        let pid = item.matched_truehd_pids[0];
        let m2ts = fs::read(&item.stream_path)
            .with_context(|| format!("reading {}", item.stream_path))?;
        let (es, demux_report) = demux_pid(&m2ts, pid, 0)
            .with_context(|| format!("demuxing PlayItem {} PID 0x{pid:04x}", item.index))?;
        ensure!(demux_report.pes_packets > 0, "PlayItem {} contains no PES packets for PID 0x{pid:04x}", item.index);
        ensure!(demux_report.continuity_errors == 0,
            "PlayItem {} PID 0x{pid:04x} has {} transport continuity errors",
            item.index, demux_report.continuity_errors);
        ensure!(demux_report.transport_errors == 0,
            "PlayItem {} PID 0x{pid:04x} has {} transport error indicators",
            item.index, demux_report.transport_errors);

        let stem = format!("{:03}-clip-{}-pid-{:04x}", item.index, item.clip_id, pid);
        let es_path = working_dir.join(format!("{stem}.es"));
        let pes_report_path = working_dir.join(format!("{stem}.pes.json"));
        let item_report_path = working_dir.join(format!("{stem}.item.json"));
        let split_report_path = working_dir.join(format!("{stem}.split.json"));
        fs::write(&es_path, &es)?;
        if debug {
            crate::write_json(&demux_report, &pes_report_path)?;
            crate::write_json(&serde_json::json!({
                "play_item_index": item.index,
                "clip_id": item.clip_id,
                "connection_condition": item.connection_condition,
                "in_time_45khz": item.in_time_45khz,
                "out_time_45khz": item.out_time_45khz
            }), &item_report_path)?;
        }

        let split = split_mixed_clip_for_playitem(
            &es, &demux_report.pes_segments, item.in_time_45khz, item.out_time_45khz,
        ).with_context(|| format!("splitting mixed audio for PlayItem {}", item.index))?;
        truehd_internal_ranges.push(split.report.truehd_access_units.clone());
        truehd_source_frames.push(split.report.truehd_access_units.iter().map(|f| crate::audio_audit::AuditSourceFrame { offset: f.offset as u64, byte_len: f.length, pts: f.pts_90khz_subticks, duration: f.duration_90khz_subticks }).collect());
        ac3_source_frames.push(split.report.ac3_frames.iter().map(|f| crate::audio_audit::AuditSourceFrame { offset: f.offset as u64, byte_len: f.header.frame_size_bytes, pts: f.pts_90khz_subticks, duration: f.duration_90khz_subticks }).collect());
        let truehd_clip_path = working_dir.join(format!("{stem}.thd"));
        if debug {
            fs::write(&truehd_clip_path, &split.truehd_bytes)?;
        }
        let has_ac3 = !split.ac3_bytes.is_empty();
        let ac3_clip_path = if has_ac3 && debug {
            let path = working_dir.join(format!("{stem}.ac3"));
            fs::write(&path, &split.ac3_bytes)?;
            Some(path)
        } else {
            None
        };
        if debug {
            crate::write_json(&serde_json::json!({
                "play_item_index": item.index,
                "clip_id": item.clip_id,
                "split_report": split.report,
                "truehd_bytes": split.truehd_bytes.len(),
                "ac3_bytes": split.ac3_bytes.len()
            }), &split_report_path)?;
        }
        if let Some(previous) = ac3_presence {
            ensure!(previous == has_ac3,
                "AC-3 core presence differs between PlayItems; refusing to assemble an incomplete playlist AC-3 track");
        } else {
            ac3_presence = Some(has_ac3);
        }

        let source_path = es_path.canonicalize()
            .with_context(|| format!("resolving {}", es_path.display()))?;
        let mut truehd_timeline = truehd_timeline_from_frames(
            &item.clip_id, item.in_time_45khz, item.out_time_45khz,
            &split.report.truehd_access_units,
        ).and_then(|timeline| trim_playitem_timeline(&timeline))
            .with_context(|| format!("building TrueHD timeline for PlayItem {}", item.index))?;
        truehd_timeline.source_path = Some(source_path.clone());
        truehd_timeline.play_item_index = Some(item.index);
        truehd_timeline.connection_condition = Some(item.connection_condition);
        let truehd_timeline_frames = truehd_timeline.frames.len();
        let edge_indices = pcm_edge_frame_indices(truehd_timeline.frames.len());
        let mut item_pcm_edges = Vec::with_capacity(edge_indices.len());
        for frame_index in edge_indices {
            let timeline_frame = &truehd_timeline.frames[frame_index];
            if let Some(au_index) = split.report.truehd_access_units.iter()
                .position(|au| au.offset as u64 == timeline_frame.source_offset)
            {
                let au = &split.report.truehd_access_units[au_index];
                item_pcm_edges.push(TrueHdPcmFrameEdge {
                    source_offset: au.offset as u64,
                    sample_rate_hz: au.sample_rate_hz,
                    channel_count: au.pcm_channel_count,
                    first_sample: au.pcm_first_sample,
                    last_sample: au.pcm_last_sample,
                    head_local_peak_abs_delta: au.pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: au.pcm_head_local_sum_squares,
                    head_local_delta_count: au.pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: au.pcm_tail_local_peak_abs_delta,
                    tail_local_sum_squares: au.pcm_tail_local_sum_squares,
                    tail_local_delta_count: au.pcm_tail_local_delta_count,
                    pcm_samples: split.truehd_pcm_samples.get(au_index).cloned().flatten(),
                });
            }
        }
        truehd_pcm_edges.push(item_pcm_edges);
        truehd_timelines.push(truehd_timeline);

        let ac3_timeline_frames = if has_ac3 {
            let mut timeline = ac3_timeline_from_frames(
                &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                &split.report.ac3_frames,
            ).and_then(|timeline| trim_playitem_timeline(&timeline))
                .with_context(|| format!("building AC-3 timeline for PlayItem {}", item.index))?;
            timeline.source_path = Some(source_path);
            timeline.play_item_index = Some(item.index);
            timeline.connection_condition = Some(item.connection_condition);
            let count = timeline.frames.len();
            ac3_timelines.push(timeline);
            count
        } else {
            0
        };

        play_item_reports.push(BuiltPlayItemReport {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            connection_condition: item.connection_condition,
            pid,
            es_path: debug.then(|| output_dir.join(format!("{stem}.es")).display().to_string()),
            pes_report_path: debug.then(|| output_dir.join(format!("{stem}.pes.json")).display().to_string()),
            item_report_path: debug.then(|| output_dir.join(format!("{stem}.item.json")).display().to_string()),
            split_report_path: debug.then(|| output_dir.join(format!("{stem}.split.json")).display().to_string()),
            truehd_clip_path: debug.then(|| output_dir.join(format!("{stem}.thd")).display().to_string()),
            ac3_clip_path: ac3_clip_path.as_ref().map(|_| output_dir.join(format!("{stem}.ac3")).display().to_string()),
            truehd_frames: split.report.truehd_access_units.len(),
            ac3_frames: split.report.ac3_frames.len(),
            truehd_timeline_frames,
            ac3_timeline_frames,
            video: video_diagnostic,
        });
    }

    let mut truehd_plan = PlaylistFrameSelectionPlan {
        play_items: truehd_timelines.iter().map(|timeline| PlayItemFrameSelection {
            clip_id: timeline.clip_id.clone(),
            play_item_index: timeline.play_item_index,
            selected_frame_indices: (0..timeline.frames.len()).collect(),
            dropped_frame_indices: Vec::new(),
        }).collect(),
        connections: truehd_timelines.windows(2).enumerate().map(|(index, pair)| ConnectionPlanEntry {
            outgoing_play_item: index + 1,
            incoming_play_item: index + 2,
            connection_condition: pair[1].connection_condition.expect("connection metadata validated before planning"),
            selection: None,
        }).collect(),
        total_excess_before_90khz_subticks: 0,
        total_excess_after_90khz_subticks: 0,
    };
    let duplicate_truehd_aus_removed = apply_pcm_duplicate_selection(
        &truehd_timelines, &truehd_pcm_edges, &truehd_internal_ranges, &mut truehd_plan,
    )?;
    let ac3_plan = if ac3_presence.unwrap_or(false) {
        Some(plan_playlist_frames(&ac3_timelines, 0)?)
    } else {
        None
    };
    let truehd_internal_timing_json_path = output_dir.join("truehd-internal-timing.json");
    let truehd_internal_timing_csv_path = output_dir.join("truehd-internal-timing.csv");
    let truehd_internal_boundaries_csv_path = output_dir.join("truehd-internal-boundaries.csv");
    if debug {
        let internal_timing = crate::truehd_internal_timing::build(
            &scan.items, &truehd_internal_ranges, &truehd_timelines, &truehd_plan,
        )?;
        crate::write_json(&internal_timing, &truehd_internal_timing_json_path)?;
        crate::truehd_internal_timing::write_aus_csv(&internal_timing, &truehd_internal_timing_csv_path)?;
        crate::truehd_internal_timing::write_boundaries_csv(&internal_timing, &truehd_internal_boundaries_csv_path)?;
    }
    let truehd_branch_timing = if debug {
        build_truehd_branch_timing_diagnostics(&truehd_timelines, &truehd_plan)?
    } else { Vec::new() };
    let truehd_pcm_boundary = if debug {
        build_truehd_pcm_boundary_diagnostics(&truehd_timelines, &truehd_plan, &truehd_pcm_edges)
    } else { Vec::new() };
    drop(truehd_internal_ranges);
    let truehd_pcm_boundary_json_path = output_dir.join("truehd-pcm-boundary.json");
    if debug {
        crate::write_json(&serde_json::json!({
            "note": "PCM decoded in source-clip AU order; boundary report contains the full PCM matrices for the final two outgoing and first two incoming AUs.",
            "connections": &truehd_pcm_boundary
        }), &truehd_pcm_boundary_json_path)?;
    }
    let truehd_branch_timing_json_path = output_dir.join("truehd-branch-timing.json");
    let truehd_branch_timing_csv_path = output_dir.join("truehd-branch-timing.csv");
    if debug {
        crate::write_json(&serde_json::json!({
            "note": "PTS values are anchored at exact PES payload-start AU boundaries and propagated by decoded AU duration.",
            "connections": &truehd_branch_timing
        }), &truehd_branch_timing_json_path)?;
        write_truehd_branch_timing_csv(&truehd_branch_timing, &truehd_branch_timing_csv_path)?;
    }
    let audio_timing_json_path = output_dir.join("audio-timing.json");
    let audio_timing_csv_path = output_dir.join("audio-timing.csv");
    let av_timing_json_path = output_dir.join("av-boundaries.json");
    if debug {
        let av_timing = crate::av_timing::build(&video_timing, &play_item_reports,
            &truehd_timelines, &truehd_plan,
            ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref());
        crate::write_json(&serde_json::json!({
            "note": "Compact per-PlayItem audio timing summaries.",
            "timebase": av_timing.timebase,
            "truehd": av_timing.audio_play_items.iter().filter(|row| row.codec == "TrueHD").collect::<Vec<_>>(),
            "ac3": av_timing.audio_play_items.iter().filter(|row| row.codec == "AC-3").collect::<Vec<_>>()
        }), &audio_timing_json_path)?;
        crate::write_json(&av_timing, &av_timing_json_path)?;
        write_audio_timing_csv(&audio_timing_csv_path, &truehd_timelines, &truehd_plan,
            ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref())?;
    }
    // Publish the optional per-clip debug files only after all timing reports are
    // complete, so the timing reports appear first in long debug runs.
    if debug {
        for entry in fs::read_dir(working_dir)
            .with_context(|| format!("listing staged debug files in {}", working_dir.display()))?
        {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                let destination = output_dir.join(entry.file_name());
                fs::copy(entry.path(), &destination)
                    .with_context(|| format!("publishing debug file {}", destination.display()))?;
            }
        }
    }
    let write_separate = matches!(audio_layout, "separate" | "both");
    let write_interleaved = matches!(audio_layout, "interleaved" | "both");
    let truehd_output_path = output_dir.join("playlist.thd");

    // Write selected frames directly to a temporary file. The same bounded chunks
    // are fed into one persistent extractor/parser/decoder instance. Keeping the
    // extractor buffer small avoids repeatedly moving the tail of a playlist-sized
    // allocation in truehd::Extractor::consume_front.
    let mut truehd_temp = tempfile::NamedTempFile::new_in(output_dir)
        .context("creating temporary TrueHD output file")?;
    let mut validator = if skip_output_file_validation {
        None
    } else {
        Some(TrueHdStreamValidator::new_all_presentations()?)
    };
    let mut validation_elapsed = Duration::ZERO;
    let truehd_assembly_report = {
        let mut writer = BufWriter::new(truehd_temp.as_file_mut());
        let report = assemble_selected_track_to_writer(
            &truehd_timelines,
            &truehd_plan,
            &mut writer,
            |chunk| {
                if let Some(validator) = validator.as_mut() {
                    let started = Instant::now();
                    validator.push_bytes(chunk)?;
                    validation_elapsed += started.elapsed();
                }
                Ok(())
            },
        )?;
        writer.flush().context("flushing temporary TrueHD output")?;
        drop(writer);
        truehd_temp.as_file().sync_all().context("syncing temporary TrueHD output")?;
        report
    };
    let mut truehd_validation = validator.map(|validator| validator.finish());
    let mut truehd_repair_summary = None;
    let truehd_lossless_check_mismatches_before_repair =
        truehd_validation.as_ref().map(|report| report.lossless_check_mismatch_count);
    if let Some(report) = &truehd_validation {
        ensure!(report.parse_errors == 0 && report.decode_errors == 0,
            "assembled TrueHD candidate did not pass parser/decoder audit ({} parse errors, {} decode/audit errors)",
            report.parse_errors, report.decode_errors);
    }

    if truehd_validation.as_ref().is_some_and(|report| report.lossless_check_mismatch_count > 0) {
        let repair_started = Instant::now();
        let repair = repair_truehd_file(truehd_temp.path())
            .context("repairing TrueHD restart-header lossless checks")?;
        truehd_repair_summary = Some(repair);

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
        validation_elapsed += repair_started.elapsed();
    }

    let truehd_validation_elapsed_ms = truehd_validation.as_ref().map(|_| {
        u64::try_from(validation_elapsed.as_millis()).unwrap_or(u64::MAX)
    });

    // Keep the temporary file unpublished until every requested output has
    // assembled successfully. A failure later in the pipeline must not expose
    // a partially completed set of playlist tracks.

    let (ac3_assembly_report, ac3_output_path, ac3_crc_valid, ac3_temp) =
        if let Some(plan) = ac3_plan.as_ref() {
            let path = output_dir.join("playlist.ac3");
            let mut temporary = tempfile::NamedTempFile::new_in(output_dir)
                .context("creating temporary AC-3 output file")?;
            let mut validated_frames = 0usize;
            let report = {
                let mut writer = BufWriter::new(temporary.as_file_mut());
                let report = assemble_selected_track_to_writer(
                    &ac3_timelines, &plan, &mut writer,
                    |frame_bytes| {
                        let candidates = find_ac3_candidates(frame_bytes, &[]);
                        ensure!(candidates.len() == 1
                            && candidates[0].offset == 0
                            && candidates[0].header.frame_size_bytes == frame_bytes.len()
                            && candidates[0].crc_valid(),
                            "selected AC-3 frame failed final A/52 CRC validation");
                        validated_frames += 1;
                        Ok(())
                    },
                )?;
                writer.flush().context("flushing temporary AC-3 output")?;
        drop(writer);
                temporary.as_file().sync_all().context("syncing temporary AC-3 output")?;
                report
            };
            ensure!(validated_frames == report.selected_frame_count,
                "validated {validated_frames} AC-3 frames but assembled {}",
                report.selected_frame_count);
            (Some(report), Some(path), Some(true), write_separate.then_some(temporary))
        } else {
            (None, None, None, None)
        };

    if write_interleaved {
        ensure!(ac3_plan.is_some() && ac3_assembly_report.is_some(),
            "interleaved output was requested, but the playlist has no AC-3 core");
    }

    let interleaved_output_path = output_dir.join("playlist.interleaved.thd");
    let (interleaved_assembled, interleaved_temp) = if write_interleaved {
        ensure!(ac3_plan.is_some() && ac3_assembly_report.is_some(),
            "interleaved output was requested, but the playlist has no AC-3 core");
        let mut temporary = tempfile::NamedTempFile::new_in(output_dir)
            .context("creating temporary interleaved output file")?;
        let report = {
            let mut writer = BufWriter::new(temporary.as_file_mut());
            let report = assemble_interleaved_track_to_writer(
                &truehd_timelines,
                &truehd_plan,
                &ac3_timelines,
                ac3_plan.as_ref().context("missing AC-3 selection plan")?,
                &mut writer,
                |_| Ok(()),
            )?;
            writer.flush().context("flushing temporary interleaved output")?;
        drop(writer);
            temporary.as_file().sync_all().context("syncing temporary interleaved output")?;
            report
        };
        (Some(report), Some(temporary))
    } else {
        (None, None)
    };

    if write_separate {
        truehd_temp.persist(&truehd_output_path)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing {}", truehd_output_path.display()))?;
        if let (Some(temporary), Some(path)) = (ac3_temp, ac3_output_path.as_ref()) {
            temporary.persist(path)
                .map_err(|error| error.error)
                .with_context(|| format!("publishing {}", path.display()))?;
        }
    } else {
        drop(truehd_temp);
        drop(ac3_temp);
    }
    if let Some(temporary) = interleaved_temp {
        temporary.persist(&interleaved_output_path)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing {}", interleaved_output_path.display()))?;
    }

    // Export external MKV v2 timecodes from the exact selected output-frame sequences.
    let truehd_timecodes_path = output_dir.join("playlist.truehd.timecodes.txt");
    let ac3_timecodes_path = output_dir.join("playlist.ac3.timecodes.txt");
    let interleaved_timecodes_path = output_dir.join("playlist.interleaved.timecodes.txt");
    let (truehd_timecodes, ac3_timecodes, interleaved_timecodes) = if debug {
        let truehd = if write_separate {
            let selected = crate::mkv_timecodes::selected_timestamps(&truehd_timelines, &truehd_plan)?;
            crate::mkv_timecodes::write_mkv_v2_timecodes(&selected, &truehd_timecodes_path)?;
            Some(truehd_timecodes_path.display().to_string())
        } else { None };
        let ac3 = if write_separate && ac3_plan.is_some() {
            let selected = crate::mkv_timecodes::selected_timestamps(&ac3_timelines, ac3_plan.as_ref().expect("AC3 plan exists"))?;
            crate::mkv_timecodes::write_mkv_v2_timecodes(&selected, &ac3_timecodes_path)?;
            Some(ac3_timecodes_path.display().to_string())
        } else { None };
        let interleaved = if write_interleaved {
            let selected = crate::mkv_timecodes::interleaved_timestamps(&truehd_timelines, &truehd_plan,
                &ac3_timelines, ac3_plan.as_ref().expect("interleaved requires AC3 plan"))?;
            crate::mkv_timecodes::write_mkv_v2_timecodes(&selected, &interleaved_timecodes_path)?;
            Some(interleaved_timecodes_path.display().to_string())
        } else { None };
        (truehd, ac3, interleaved)
    } else { (None, None, None) };

    let truehd_timeline_continuity = check_timeline_continuity(&truehd_timelines, &truehd_plan)?;
    let ac3_timeline_continuity = ac3_plan.as_ref()
        .map(|plan| check_timeline_continuity(&ac3_timelines, plan))
        .transpose()?;
    // TrueHD and its AC-3 core are two representations carried in one stream,
    // not consecutive audio segments. A single mixed-frame gap/overlap metric
    // is therefore not meaningful; leave this diagnostic unavailable.
    let interleaved_timeline_continuity = None;
    let ac3_decode_check = if write_separate { ac3_output_path.as_ref().map(|path| decode_ac3_natively(path)) } else { None };

    let truehd_sync = sync_ms(&truehd_assembly_report);
    let ac3_sync = ac3_assembly_report.as_ref().map(sync_ms);
    let interleaved_sync = interleaved_assembled.as_ref().map(interleaved_sync_ms);
    let audio_audit_json_path = output_dir.join("audio-audit.json");
    let audio_audit_csv_path = output_dir.join("audio-audit-changes.csv");
    if debug {
        let audio_audit = crate::audio_audit::build_audio_audit(audio_layout, &truehd_source_frames,
            &ac3_source_frames, &truehd_timelines, &truehd_plan,
            ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref(),
            truehd_assembly_report.initial_offset_90khz_subticks,
            ac3_assembly_report.as_ref().map(|r| r.initial_offset_90khz_subticks),
            interleaved_assembled.as_ref().map(|r| r.initial_offset_90khz_subticks));
        crate::write_json(&audio_audit, &audio_audit_json_path)?;
        crate::audio_audit::write_changes_csv(&audio_audit, &audio_audit_csv_path)?;
    }



    let truehd_output = write_separate.then(|| truehd_output_path.display().to_string());
    let ac3_output = if write_separate {
        ac3_output_path.as_ref().filter(|_| ac3_assembly_report.is_some())
            .map(|path| path.display().to_string())
    } else {
        None
    };

    let interleaved_output = interleaved_assembled.as_ref().map(|_| interleaved_output_path.display().to_string());

    // In "both" mode the report recommends the conventional split-track mux
    // command; in "interleaved" mode it points at the combined elementary stream.
    let mkvmerge_command = if debug {
        if audio_layout == "interleaved" {
            let sync = interleaved_sync.context("missing interleaved sync offset")?;
            let path = interleaved_output.as_deref().context("missing interleaved output path")?;
            let timecodes = interleaved_timecodes.as_deref().context("missing interleaved timecode sidecar")?;
            format!("mkvmerge --timestamp-scale -1 -o output.mkv video.mkv --timestamps 0:{timecodes} --sync 0:{sync:.6} {path}")
        } else {
            let truehd_path = truehd_output.as_deref().context("missing separate TrueHD output path")?;
            let thd_tc = truehd_timecodes.as_deref().context("missing TrueHD timecode sidecar")?;
            let mut command = format!(
                "mkvmerge --timestamp-scale -1 -o output.mkv video.mkv --timestamps 0:{thd_tc} --sync 0:{truehd_sync:.6} {truehd_path}"
            );
            if let (Some(sync), Some(path)) = (ac3_sync, &ac3_output) {
                command.push_str(&format!(" --timestamps 0:{} --sync 0:{sync:.6} {path}",
                    ac3_timecodes.as_deref().context("missing AC-3 timecode sidecar")?));
            }
            command
        }
    } else {
        "No timestamp sidecars generated by process; use generate-timings for source timing diagnostics.".to_string()
    };

    Ok(PlaylistBuildReport {
        disc_scan: scan,
        audio_layout: audio_layout.to_string(),
        debug_files_retained: debug,
        output_file_validation_skipped: skip_output_file_validation,
        play_items: play_item_reports,
        video_timing,
        video_timing_json: video_timing_json_path.display().to_string(),
        video_timing_csv: video_timing_csv_path.display().to_string(),
        video_timing_pes_csv: if debug { video_timing_pes_csv_path.display().to_string() } else { String::new() },
        video_timing_access_units_csv: if debug { video_timing_access_units_csv_path.display().to_string() } else { String::new() },
        av_timing_json: av_timing_json_path.display().to_string(),
        truehd_output,
        ac3_output,
        interleaved_output,
        interleaved_assembly: interleaved_assembled,
        interleaved_mkvmerge_sync_ms: interleaved_sync,
        truehd_plan,
        duplicate_truehd_aus_removed,
        truehd_branch_timing,
        truehd_branch_timing_json: truehd_branch_timing_json_path.display().to_string(),
        truehd_branch_timing_csv: truehd_branch_timing_csv_path.display().to_string(),
        truehd_internal_timing_json: truehd_internal_timing_json_path.display().to_string(),
        truehd_internal_timing_csv: truehd_internal_timing_csv_path.display().to_string(),
        truehd_internal_boundaries_csv: truehd_internal_boundaries_csv_path.display().to_string(),
        truehd_pcm_boundary,
        truehd_pcm_boundary_json: truehd_pcm_boundary_json_path.display().to_string(),
        ac3_plan,
        truehd_assembly: truehd_assembly_report,
        ac3_assembly: ac3_assembly_report,
        truehd_inspection_performed: truehd_validation.is_some(),
        truehd_validation_elapsed_ms,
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
        interleaved_timeline_continuity,
        truehd_mkvmerge_sync_ms: truehd_sync,
        ac3_mkvmerge_sync_ms: ac3_sync,
        mkvmerge_command,
        warning: "candidate streams only; PCM-identical boundary AUs are removed when a non-major-sync copy can safely be discarded; reference-disc and player interoperability have not yet been validated".to_string(),
        audio_audit_json: audio_audit_json_path.display().to_string(),
        audio_audit_csv: audio_audit_csv_path.display().to_string(),
        audio_timing_json: audio_timing_json_path.display().to_string(),
        audio_timing_csv: if debug { audio_timing_csv_path.display().to_string() } else { String::new() },
        truehd_timecodes,
        ac3_timecodes,
        interleaved_timecodes,
    })
}


/// Paths and counts produced by the timing-only workflow. No per-clip elementary
/// stream files or playlist candidate tracks are written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistTimingReport {
    pub play_item_count: usize,
    pub truehd_access_unit_count: usize,
    pub ac3_frame_count: usize,
    pub truehd_extractor_errors: usize,
    pub truehd_parse_errors: usize,
    pub truehd_decode_errors: usize,
    pub video_timing_json: String,
    pub video_timing_boundaries_csv: String,
    pub video_timing_pes_csv: String,
    pub video_timing_access_units_csv: String,
    pub audio_timing_json: String,
    pub audio_timing_csv: String,
    pub truehd_branch_timing_json: String,
    pub truehd_branch_timing_csv: String,
    pub truehd_pcm_boundary_json: String,
    pub truehd_internal_timing_json: String,
    pub truehd_internal_timing_csv: String,
    pub truehd_internal_boundaries_csv: String,
    pub av_boundaries_json: String,
}

/// Collect all current timing/debug reports directly from the source M2TS clips.
/// Unlike `process`, this does not materialize per-clip .es/.thd/.ac3 files,
/// split JSON sidecars, or assemble/validate playlist output tracks.
pub fn build_playlist_timing_diagnostics(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
) -> Result<PlaylistTimingReport> {
    let scan = scan_disc_folder(disc_root, playlist)?;
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating timing output directory {}", output_dir.display()))?;

    let video_timing = crate::video_timing::collect(&scan.items);
    let video_timing_json_path = output_dir.join("video-timing.json");
    let video_timing_csv_path = output_dir.join("video-timing-boundaries.csv");
    let video_timing_pes_csv_path = output_dir.join("video-timing-pes.csv");
    let video_timing_access_units_csv_path = output_dir.join("video-timing-access-units.csv");
    crate::write_json(&video_timing, &video_timing_json_path)?;
    crate::video_timing::write_boundaries_csv(&video_timing, &video_timing_csv_path)?;
    crate::video_timing::write_pes_csv(&video_timing, &video_timing_pes_csv_path)?;
    crate::video_timing::write_access_units_csv(&video_timing, &video_timing_access_units_csv_path)?;

    let mut truehd_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_timelines = Vec::with_capacity(scan.items.len());
    let mut ac3_presence: Option<bool> = None;
    let mut play_item_reports = Vec::with_capacity(scan.items.len());
    let mut truehd_internal_ranges = Vec::with_capacity(scan.items.len());
    let mut truehd_pcm_edges: Vec<Vec<TrueHdPcmFrameEdge>> = Vec::with_capacity(scan.items.len());
    let mut truehd_access_unit_count = 0usize;
    let mut ac3_frame_count = 0usize;
    let mut truehd_extractor_errors = 0usize;
    let mut truehd_parse_errors = 0usize;
    let mut truehd_decode_errors = 0usize;

    for item in &scan.items {
        let video = video_timing.play_items.get(item.index.saturating_sub(1))
            .cloned().context("video timing diagnostic missing for PlayItem")?;
        ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}",
            item.index, item.stream_path);
        ensure!(item.matched_truehd_pids.len() == 1,
            "PlayItem {} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
            item.index, item.clip_id, item.matched_truehd_pids.len());
        let pid = item.matched_truehd_pids[0];
        let m2ts = fs::read(&item.stream_path)
            .with_context(|| format!("reading {}", item.stream_path))?;
        let (es, demux_report) = demux_pid(&m2ts, pid, 0)
            .with_context(|| format!("demuxing PlayItem {} PID 0x{pid:04x}", item.index))?;
        ensure!(demux_report.pes_packets > 0,
            "PlayItem {} contains no PES packets for PID 0x{pid:04x}", item.index);
        ensure!(demux_report.continuity_errors == 0,
            "PlayItem {} PID 0x{pid:04x} has {} transport continuity errors",
            item.index, demux_report.continuity_errors);
        ensure!(demux_report.transport_errors == 0,
            "PlayItem {} PID 0x{pid:04x} has {} transport error indicators",
            item.index, demux_report.transport_errors);

        let split = split_mixed_clip_for_playitem(
            &es, &demux_report.pes_segments, item.in_time_45khz, item.out_time_45khz,
        ).with_context(|| format!("splitting mixed audio for timing diagnostics on PlayItem {}", item.index))?;
        truehd_access_unit_count += split.report.truehd_access_units.len();
        ac3_frame_count += split.report.ac3_frames.len();
        truehd_extractor_errors += split.report.extractor_errors;
        truehd_parse_errors += split.report.truehd_parse_errors;
        truehd_decode_errors += split.report.truehd_decode_errors;
        truehd_internal_ranges.push(split.report.truehd_access_units.clone());

        let has_ac3 = !split.ac3_bytes.is_empty();
        if let Some(previous) = ac3_presence {
            ensure!(previous == has_ac3,
                "AC-3 core presence differs between PlayItems; timing report cannot describe a complete playlist AC-3 track");
        } else {
            ac3_presence = Some(has_ac3);
        }

        let mut truehd_timeline = truehd_timeline_from_frames(
            &item.clip_id, item.in_time_45khz, item.out_time_45khz,
            &split.report.truehd_access_units,
        ).and_then(|timeline| trim_playitem_timeline(&timeline))
            .with_context(|| format!("building TrueHD timing timeline for PlayItem {}", item.index))?;
        truehd_timeline.play_item_index = Some(item.index);
        truehd_timeline.connection_condition = Some(item.connection_condition);
        let truehd_timeline_frames = truehd_timeline.frames.len();

        let edge_indices = pcm_edge_frame_indices(truehd_timeline.frames.len());
        let mut item_pcm_edges = Vec::with_capacity(edge_indices.len());
        for frame_index in edge_indices {
            let timeline_frame = &truehd_timeline.frames[frame_index];
            if let Some(au_index) = split.report.truehd_access_units.iter()
                .position(|au| au.offset as u64 == timeline_frame.source_offset)
            {
                let au = &split.report.truehd_access_units[au_index];
                item_pcm_edges.push(TrueHdPcmFrameEdge {
                    source_offset: au.offset as u64,
                    sample_rate_hz: au.sample_rate_hz,
                    channel_count: au.pcm_channel_count,
                    first_sample: au.pcm_first_sample,
                    last_sample: au.pcm_last_sample,
                    head_local_peak_abs_delta: au.pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: au.pcm_head_local_sum_squares,
                    head_local_delta_count: au.pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: au.pcm_tail_local_peak_abs_delta,
                    tail_local_sum_squares: au.pcm_tail_local_sum_squares,
                    tail_local_delta_count: au.pcm_tail_local_delta_count,
                    pcm_samples: split.truehd_pcm_samples.get(au_index).cloned().flatten(),
                });
            }
        }
        truehd_pcm_edges.push(item_pcm_edges);
        truehd_timelines.push(truehd_timeline);

        let ac3_timeline_frames = if has_ac3 {
            let mut timeline = ac3_timeline_from_frames(
                &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                &split.report.ac3_frames,
            ).and_then(|timeline| trim_playitem_timeline(&timeline))
                .with_context(|| format!("building AC-3 timing timeline for PlayItem {}", item.index))?;
            timeline.play_item_index = Some(item.index);
            timeline.connection_condition = Some(item.connection_condition);
            let count = timeline.frames.len();
            ac3_timelines.push(timeline);
            count
        } else {
            0
        };

        play_item_reports.push(BuiltPlayItemReport {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            connection_condition: item.connection_condition,
            pid,
            es_path: None,
            pes_report_path: None,
            item_report_path: None,
            split_report_path: None,
            truehd_clip_path: None,
            ac3_clip_path: None,
            truehd_frames: split.report.truehd_access_units.len(),
            ac3_frames: split.report.ac3_frames.len(),
            truehd_timeline_frames,
            ac3_timeline_frames,
            video,
        });
    }

    let truehd_plan = plan_playlist_frames(&truehd_timelines, 0)?;
    let ac3_plan = if ac3_presence.unwrap_or(false) {
        Some(plan_playlist_frames(&ac3_timelines, 0)?)
    } else {
        None
    };
    let truehd_branch_timing = build_truehd_branch_timing_diagnostics(&truehd_timelines, &truehd_plan)?;
    let truehd_pcm_boundary = build_truehd_pcm_boundary_diagnostics(
        &truehd_timelines, &truehd_plan, &truehd_pcm_edges,
    );
    let truehd_internal_timing = crate::truehd_internal_timing::build(
        &scan.items, &truehd_internal_ranges, &truehd_timelines, &truehd_plan,
    )?;

    let truehd_branch_timing_json_path = output_dir.join("truehd-branch-timing.json");
    let truehd_branch_timing_csv_path = output_dir.join("truehd-branch-timing.csv");
    crate::write_json(&serde_json::json!({
        "note": "PTS values are anchored at exact PES payload-start AU boundaries (or the recognized initial timestamp prefix) and propagated by decoded AU duration; containing-PES PTS alone is not treated as exact AU PTS. Values are integer 1/1568th-of-90kHz subticks.",
        "connections": &truehd_branch_timing
    }), &truehd_branch_timing_json_path)?;
    write_truehd_branch_timing_csv(&truehd_branch_timing, &truehd_branch_timing_csv_path)?;

    let truehd_pcm_boundary_json_path = output_dir.join("truehd-pcm-boundary.json");
    crate::write_json(&serde_json::json!({
        "note": "PCM was decoded in source-clip AU order with TrueHD decoder state carried through each clip. For every playlist join, this report includes the complete decoded PCM sample matrices for the final two timeline AUs of the outgoing PlayItem and initial two timeline AUs of the incoming PlayItem, regardless of whether branch selection retained or dropped them. Each AU includes source/timing identity and selected_for_output. The 16-slot matrices are sample-major in decoder channel order and are not speaker-remapped. AUs are intentionally repeated when they participate in adjacent joins. This is a waveform diagnostic, not a perceptual or player-level pass/fail oracle.",
        "connections": &truehd_pcm_boundary
    }), &truehd_pcm_boundary_json_path)?;

    let truehd_internal_timing_json_path = output_dir.join("truehd-internal-timing.json");
    let truehd_internal_timing_csv_path = output_dir.join("truehd-internal-timing.csv");
    let truehd_internal_boundaries_csv_path = output_dir.join("truehd-internal-boundaries.csv");
    crate::write_json(&truehd_internal_timing, &truehd_internal_timing_json_path)?;
    crate::truehd_internal_timing::write_aus_csv(&truehd_internal_timing, &truehd_internal_timing_csv_path)?;
    crate::truehd_internal_timing::write_boundaries_csv(&truehd_internal_timing, &truehd_internal_boundaries_csv_path)?;
    drop(truehd_internal_timing);
    drop(truehd_internal_ranges);

    let av_timing = crate::av_timing::build(
        &video_timing, &play_item_reports, &truehd_timelines, &truehd_plan,
        ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref(),
    );
    let audio_timing_json_path = output_dir.join("audio-timing.json");
    let audio_timing_csv_path = output_dir.join("audio-timing.csv");
    crate::write_json(&serde_json::json!({
        "note": "Per-PlayItem audio timing summaries. The companion CSV contains one row per trimmed TrueHD/AC-3 AU.",
        "timebase": av_timing.timebase,
        "truehd": av_timing.audio_play_items.iter().filter(|row| row.codec == "TrueHD").collect::<Vec<_>>(),
        "ac3": av_timing.audio_play_items.iter().filter(|row| row.codec == "AC-3").collect::<Vec<_>>()
    }), &audio_timing_json_path)?;
    write_audio_timing_csv(
        &audio_timing_csv_path, &truehd_timelines, &truehd_plan,
        ac3_plan.as_ref().map(|_| ac3_timelines.as_slice()), ac3_plan.as_ref(),
    )?;
    let av_timing_json_path = output_dir.join("av-boundaries.json");
    crate::write_json(&av_timing, &av_timing_json_path)?;

    Ok(PlaylistTimingReport {
        play_item_count: scan.items.len(),
        truehd_access_unit_count,
        ac3_frame_count,
        truehd_extractor_errors,
        truehd_parse_errors,
        truehd_decode_errors,
        video_timing_json: video_timing_json_path.display().to_string(),
        video_timing_boundaries_csv: video_timing_csv_path.display().to_string(),
        video_timing_pes_csv: video_timing_pes_csv_path.display().to_string(),
        video_timing_access_units_csv: video_timing_access_units_csv_path.display().to_string(),
        audio_timing_json: audio_timing_json_path.display().to_string(),
        audio_timing_csv: audio_timing_csv_path.display().to_string(),
        truehd_branch_timing_json: truehd_branch_timing_json_path.display().to_string(),
        truehd_branch_timing_csv: truehd_branch_timing_csv_path.display().to_string(),
        truehd_pcm_boundary_json: truehd_pcm_boundary_json_path.display().to_string(),
        truehd_internal_timing_json: truehd_internal_timing_json_path.display().to_string(),
        truehd_internal_timing_csv: truehd_internal_timing_csv_path.display().to_string(),
        truehd_internal_boundaries_csv: truehd_internal_boundaries_csv_path.display().to_string(),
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
    fn branch_timing_diagnostic_records_four_boundary_access_units_and_patent_arithmetic() {
        let scale = PTS_SUBTICKS_PER_TICK;
        let make_item = |clip: &str, in_time: u64, out_time: u64, pts: [i64; 3], index: usize| {
            crate::PlayItemAudioTimeline {
                clip_id: clip.into(),
                play_item_index: Some(index),
                connection_condition: Some(5),
                source_path: None,
                in_time_45khz: in_time,
                out_time_45khz: out_time,
                frames: pts.into_iter().enumerate().map(|(i, p)| PlaylistAudioFrame {
                    source_offset: (i * 100) as u64,
                    byte_len: 100,
                    pts_90khz_subticks: p * scale,
                    duration_90khz_subticks: 75 * scale,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,
                }).collect(),
            }
        };
        let timelines = vec![
            make_item("out", 900, 1_000, [1_830, 1_905, 1_980], 1),
            make_item("in", 1_000, 1_100, [1_990, 2_065, 2_140], 2),
        ];
        let selection = crate::select_connection_frames(
            1_000,
            crate::AudioFrameTiming { pts_90khz_subticks: 1_980 * scale, duration_90khz_subticks: 75 * scale },
            1_000,
            crate::AudioFrameTiming { pts_90khz_subticks: 1_990 * scale, duration_90khz_subticks: 75 * scale },
            0,
        ).unwrap();
        let plan = PlaylistFrameSelectionPlan {
            play_items: vec![
                PlayItemFrameSelection { clip_id: "out".into(), play_item_index: Some(1),
                    selected_frame_indices: vec![0, 1, 2], dropped_frame_indices: vec![] },
                PlayItemFrameSelection { clip_id: "in".into(), play_item_index: Some(2),
                    selected_frame_indices: vec![0, 1, 2], dropped_frame_indices: vec![] },
            ],
            connections: vec![crate::ConnectionPlanEntry {
                outgoing_play_item: 1, incoming_play_item: 2, connection_condition: 5,
                selection: Some(selection),
            }],
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: selection.total_excess_after_90khz_subticks,
        };
        let diagnostics = build_truehd_branch_timing_diagnostics(&timelines, &plan).unwrap();
        assert_eq!(diagnostics.len(), 1);
        let boundary = &diagnostics[0];
        assert_eq!(boundary.outgoing_previous.pts_90khz_subticks, 1_905 * scale);
        assert_eq!(boundary.outgoing_last.pts_90khz_subticks, 1_980 * scale);
        assert_eq!(boundary.incoming_first.pts_90khz_subticks, 1_990 * scale);
        assert_eq!(boundary.incoming_next.pts_90khz_subticks, 2_065 * scale);
        assert_eq!(boundary.a_m_90khz_subticks, Some(20 * scale));
        assert_eq!(boundary.b_n_90khz_subticks, Some(10 * scale));
        assert_eq!(boundary.outgoing_excess_90khz_subticks, Some(55 * scale));
        assert_eq!(boundary.incoming_excess_90khz_subticks, Some(10 * scale));
        assert_eq!(boundary.total_excess_after_90khz_subticks, 65 * scale);
        assert!(boundary.outgoing_last.selected_for_output);
        assert!(boundary.incoming_first.selected_for_output);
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

    fn source_ranges(out_major: bool, in_major: bool) -> Vec<Vec<crate::audio_split::TrueHdRange>> {
        vec![
            vec![crate::audio_split::TrueHdRange {
                offset: 20, major_sync: out_major, ..Default::default()
            }],
            vec![crate::audio_split::TrueHdRange {
                offset: 30, major_sync: in_major, ..Default::default()
            }],
        ]
    }

    fn fixture(out_major: bool, in_major: bool) -> (
        Vec<PlayItemAudioTimeline>, Vec<Vec<TrueHdPcmFrameEdge>>,
        Vec<Vec<crate::audio_split::TrueHdRange>>, PlaylistFrameSelectionPlan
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
        let (timelines, edges, ranges, mut plan) = fixture(false, false);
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
    fn does_not_remove_when_full_pcm_is_unavailable() {
        let (timelines, mut edges, ranges, mut plan) = fixture(false, false);
        edges[1][0].pcm_samples = None;
        let removed = apply_pcm_duplicate_selection(&timelines, &edges, &ranges, &mut plan).unwrap();
        assert_eq!(removed, 0);
    }
}
