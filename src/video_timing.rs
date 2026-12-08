//! Video-frame timing diagnostics for each MPLS PlayItem.
//!
//! Native Rust TS/PES demux and AVC/HEVC/MPEG-2 access-unit timing diagnostics.
//! PES timestamps are kept distinct from picture timestamps. An opt-in FFmpeg decoder pass
//! independently counts displayed frames inside each PlayItem's exact MPLS IN/OUT interval.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::BinaryHeap, io::{BufReader, Read, Write}, path::Path, process::Command};

const PTS_WRAP_SUBTICKS: i128 = (1i128 << 33) * 1_568;

#[derive(Debug, Clone)]
struct TimedVideoUnit {
    pts_subticks: i64,
    /// Natural presentation duration inferred from the next picture PTS, or
    /// extrapolated for the final picture when the clip has a stable cadence.
    duration_subticks: Option<i64>,
    duration_provenance: Option<String>,
    pts_provenance: String,
}

#[derive(Debug, Clone)]
struct ClipVideoProbe {
    codec_name: Option<String>,
    picture_timing_complete: bool,
    picture_timing_status: String,
    timestamped_picture_count: usize,
    frame_rate: Option<String>,
    median_picture_interval_subticks: Option<i64>,
    frame_timing_provenance: Option<String>,
    codec_timing_provenance: Option<String>,
    codec_frame_duration_90khz_subticks: Option<i64>,
    picture_units_are_frames: Option<bool>,
    picture_structure_provenance: Option<String>,
    whole_clip_access_unit_count: u64,
    ts_packet_count: u64,
    pes_count: u64,
    selected_timestamped_pes_count: usize,
    selected_picture_count: usize,
    trimmed_before_playlist_start_count: usize,
    trimmed_after_playlist_end_count: usize,
    unknown_duration_retained_count: usize,
    cross_play_item_eligible_count: usize,
    first_selected_picture: Option<TimedVideoUnit>,
    last_selected_picture: Option<TimedVideoUnit>,
    last_source_picture_pts: Option<i64>,
    decoder_selected_frame_count: Option<u64>,
    decoder_validation_status: Option<String>,
}


const MAX_PTS_REORDER_DEPTH: usize = 128;

/// Jain-Chlamtac P² online quantile estimator, configured for the median.
#[derive(Debug, Clone)]
struct P2Median {
    initial: Vec<f64>,
    heights: [f64; 5],
    positions: [i64; 5],
    desired: [f64; 5],
    increments: [f64; 5],
    count: u64,
}

impl Default for P2Median {
    fn default() -> Self {
        Self {
            initial: Vec::with_capacity(5),
            heights: [0.0; 5],
            positions: [0; 5],
            desired: [0.0; 5],
            increments: [0.0, 0.25, 0.5, 0.75, 1.0],
            count: 0,
        }
    }
}

impl P2Median {
    fn push(&mut self, value: i64) {
        let value = value as f64;
        self.count += 1;
        if self.initial.len() < 5 {
            self.initial.push(value);
            if self.initial.len() == 5 {
                self.initial.sort_by(f64::total_cmp);
                self.heights.copy_from_slice(&self.initial);
                self.positions = [1, 2, 3, 4, 5];
                self.desired = [1.0, 2.0, 3.0, 4.0, 5.0];
            }
            return;
        }

        let cell = if value < self.heights[0] {
            self.heights[0] = value;
            0
        } else if value >= self.heights[4] {
            self.heights[4] = value;
            3
        } else {
            (0..4).find(|&index| value < self.heights[index + 1]).unwrap_or(3)
        };
        for index in (cell + 1)..5 {
            self.positions[index] += 1;
        }
        for index in 0..5 {
            self.desired[index] += self.increments[index];
        }

        for index in 1..4 {
            let delta = self.desired[index] - self.positions[index] as f64;
            let direction = if delta >= 1.0 && self.positions[index + 1] - self.positions[index] > 1 {
                1
            } else if delta <= -1.0 && self.positions[index - 1] - self.positions[index] < -1 {
                -1
            } else {
                0
            };
            if direction == 0 { continue; }

            let i = index;
            let d = direction as f64;
            let n0 = self.positions[i - 1] as f64;
            let n1 = self.positions[i] as f64;
            let n2 = self.positions[i + 1] as f64;
            let q0 = self.heights[i - 1];
            let q1 = self.heights[i];
            let q2 = self.heights[i + 1];
            let parabolic = q1 + d / (n2 - n0) * (
                (n1 - n0 + d) * (q2 - q1) / (n2 - n1)
                    + (n2 - n1 - d) * (q1 - q0) / (n1 - n0)
            );
            if parabolic > q0 && parabolic < q2 {
                self.heights[i] = parabolic;
            } else {
                let neighbour = if direction > 0 { i + 1 } else { i - 1 };
                let step = d * (self.heights[neighbour] - self.heights[i])
                    / (self.positions[neighbour] - self.positions[i]) as f64;
                self.heights[i] += step;
            }
            self.positions[i] += direction;
        }
    }

    fn estimate(&self) -> Option<i64> {
        if self.count == 0 { return None; }
        let estimate = if self.initial.len() < 5 {
            let mut values = self.initial.clone();
            values.sort_by(f64::total_cmp);
            let middle = values.len() / 2;
            if values.len() % 2 == 1 { values[middle] }
            else { (values[middle - 1] + values[middle]) / 2.0 }
        } else {
            self.heights[2]
        };
        if estimate.is_finite() && estimate > 0.0 { Some(estimate.round() as i64) } else { None }
    }
}

#[derive(Debug)]
struct PictureTimelineSummary {
    timestamped_picture_count: usize,
    selected_picture_count: usize,
    trimmed_before_playlist_start_count: usize,
    trimmed_after_playlist_end_count: usize,
    unknown_duration_retained_count: usize,
    cross_play_item_eligible_count: usize,
    first_selected_picture: Option<TimedVideoUnit>,
    last_selected_picture: Option<TimedVideoUnit>,
    last_source_picture_pts: Option<i64>,
    frame_rate: Option<String>,
    median_interval_estimate: Option<i64>,
    final_picture_duration_inferred: bool,
    strictly_increasing: bool,
    reorder_overflow: bool,
}

struct PictureTimelineAccumulator {
    input: i64,
    segment_start: i64,
    segment_end: i64,
    playlist_end: i64,
    reorder: BinaryHeap<Reverse<(i64, u64)>>,
    next_sequence: u64,
    last_emitted_pts: Option<i64>,
    previous: Option<TimedVideoUnit>,
    first_source_pts: Option<i64>,
    last_source_pts: Option<i64>,
    timestamped_picture_count: usize,
    selected_picture_count: usize,
    trimmed_before_playlist_start_count: usize,
    trimmed_after_playlist_end_count: usize,
    unknown_duration_retained_count: usize,
    cross_play_item_eligible_count: usize,
    first_selected_picture: Option<TimedVideoUnit>,
    last_selected_picture: Option<TimedVideoUnit>,
    strictly_increasing: bool,
    reorder_overflow: bool,
    interval_min: Option<i64>,
    interval_max: Option<i64>,
    interval_sum: i128,
    interval_count: usize,
    median: P2Median,
}

impl PictureTimelineAccumulator {
    fn new(input: i64, segment_start: i64, segment_end: i64, playlist_end: i64) -> Self {
        Self {
            input, segment_start, segment_end, playlist_end,
            reorder: BinaryHeap::with_capacity(MAX_PTS_REORDER_DEPTH + 1),
            next_sequence: 0,
            last_emitted_pts: None,
            previous: None,
            first_source_pts: None,
            last_source_pts: None,
            timestamped_picture_count: 0,
            selected_picture_count: 0,
            trimmed_before_playlist_start_count: 0,
            trimmed_after_playlist_end_count: 0,
            unknown_duration_retained_count: 0,
            cross_play_item_eligible_count: 0,
            first_selected_picture: None,
            last_selected_picture: None,
            strictly_increasing: true,
            reorder_overflow: false,
            interval_min: None,
            interval_max: None,
            interval_sum: 0,
            interval_count: 0,
            median: P2Median::default(),
        }
    }

    fn push(&mut self, pts_subticks: i64) {
        if self.last_emitted_pts.is_some_and(|last| pts_subticks < last) {
            self.reorder_overflow = true;
        }
        self.reorder.push(Reverse((pts_subticks, self.next_sequence)));
        self.next_sequence += 1;
        self.timestamped_picture_count += 1;
        if self.reorder.len() > MAX_PTS_REORDER_DEPTH {
            if let Some(Reverse((pts, _))) = self.reorder.pop() {
                self.accept_in_presentation_order(pts);
            }
        }
    }

    fn accept_in_presentation_order(&mut self, pts: i64) {
        if let Some(mut previous) = self.previous.take() {
            match pts.checked_sub(previous.pts_subticks) {
                Some(delta) if delta > 0 => {
                    previous.duration_subticks = Some(delta);
                    previous.duration_provenance = Some("next_picture_PTS".to_owned());
                    self.interval_min = Some(self.interval_min.map_or(delta, |value| value.min(delta)));
                    self.interval_max = Some(self.interval_max.map_or(delta, |value| value.max(delta)));
                    self.interval_sum += i128::from(delta);
                    self.interval_count += 1;
                    self.median.push(delta);
                }
                _ => {
                    previous.duration_subticks = None;
                    previous.duration_provenance = None;
                    self.strictly_increasing = false;
                }
            }
            self.record_selected(previous);
        } else {
            self.first_source_pts = Some(pts);
        }
        self.last_source_pts = Some(pts);
        self.last_emitted_pts = Some(pts);
        self.previous = Some(TimedVideoUnit {
            pts_subticks: pts,
            duration_subticks: None,
            duration_provenance: None,
            pts_provenance: "PES_PTS_for_first_AU_in_PES".to_owned(),
        });
    }

    /// Test the complete presentation interval after mapping clip-local PTS into
    /// concatenated playlist time. The valid playlist window is [0, playlist_end).
    fn record_selected(&mut self, mut picture: TimedVideoUnit) {
        let selected_pts = unwrap_near(picture.pts_subticks, self.input);
        picture.pts_subticks = selected_pts;
        let Some(playlist_pts) = self.segment_start.checked_add(selected_pts.saturating_sub(self.input)) else {
            self.trimmed_after_playlist_end_count += 1;
            return;
        };
        let known_duration = picture.duration_subticks.filter(|duration| *duration > 0);
        let picture_end = known_duration.and_then(|duration| playlist_pts.checked_add(duration));
        if picture_end.is_some_and(|end| end <= 0) {
            self.trimmed_before_playlist_start_count += 1;
            return;
        }
        if playlist_pts >= self.playlist_end {
            self.trimmed_after_playlist_end_count += 1;
            return;
        }
        if picture_end.is_none() {
            self.unknown_duration_retained_count += 1;
        }
        if playlist_pts < self.segment_start || picture_end.is_some_and(|end| end > self.segment_end) {
            self.cross_play_item_eligible_count += 1;
        }
        if self.first_selected_picture.is_none() {
            self.first_selected_picture = Some(picture.clone());
        }
        self.last_selected_picture = Some(picture);
        self.selected_picture_count += 1;
    }

    fn finish(mut self) -> PictureTimelineSummary {
        while let Some(Reverse((pts, _))) = self.reorder.pop() {
            self.accept_in_presentation_order(pts);
        }
        let final_duration = if self.strictly_increasing
            && self.interval_count >= 3
            && self.interval_max.zip(self.interval_min)
                .is_some_and(|(maximum, minimum)| maximum.saturating_sub(minimum) <= 1_568)
        {
            let count = self.interval_count as i128;
            i64::try_from((self.interval_sum + count / 2) / count).ok()
                .filter(|duration| *duration > 0)
        } else { None };
        let final_picture_duration_inferred = final_duration.is_some();
        if let Some(mut final_picture) = self.previous.take() {
            if let Some(duration) = final_duration {
                final_picture.duration_subticks = Some(duration);
                final_picture.duration_provenance =
                    Some("stable_adjacent_picture_PTS_cadence_mean".to_owned());
            }
            self.record_selected(final_picture);
        }
        let frame_rate = self.first_source_pts.zip(self.last_source_pts).and_then(|(first, last)| {
            let intervals = self.timestamped_picture_count.checked_sub(1)?;
            let elapsed = last.checked_sub(first)?;
            if intervals == 0 || elapsed <= 0 { return None; }
            let rate = (90_000.0 * 1_568.0 * intervals as f64) / elapsed as f64;
            Some(format!("{rate:.6} fps (PTS-derived average)"))
        });
        PictureTimelineSummary {
            timestamped_picture_count: self.timestamped_picture_count,
            selected_picture_count: self.selected_picture_count,
            trimmed_before_playlist_start_count: self.trimmed_before_playlist_start_count,
            trimmed_after_playlist_end_count: self.trimmed_after_playlist_end_count,
            unknown_duration_retained_count: self.unknown_duration_retained_count,
            cross_play_item_eligible_count: self.cross_play_item_eligible_count,
            first_selected_picture: if self.reorder_overflow { None } else { self.first_selected_picture },
            last_selected_picture: if self.reorder_overflow { None } else { self.last_selected_picture },
            last_source_picture_pts: self.last_source_pts,
            frame_rate,
            median_interval_estimate: self.median.estimate(),
            final_picture_duration_inferred,
            strictly_increasing: self.strictly_increasing,
            reorder_overflow: self.reorder_overflow,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoAccessUnitDiagnostic {
    pub access_unit_index: usize,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub containing_pes_index: Option<usize>,
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    pub is_pes_timestamp_anchor: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoPesTimestamp {
    pub pes_index: usize,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub pts_90khz: Option<u64>,
    pub unwrapped_pts_90khz: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoPlayItemDiagnostic {
    pub play_item_index: usize,
    pub clip_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_pid: Option<u16>,
    pub mpls_in_time_45khz: u64,
    pub mpls_out_time_45khz: u64,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_name: Option<String>,
    /// Average picture rate measured from the first and last anchored picture PTS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<String>,
    /// Online P² estimate of the median adjacent-picture PTS interval.
    #[serde(rename = "median_picture_interval_estimate_90khz_subticks", skip_serializing_if = "Option::is_none")]
    pub median_picture_interval_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_picture_interval_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_timing_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_timing_provenance: Option<String>,
    /// Exact fixed picture duration parsed from codec sequence syntax; never PTS-estimated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_frame_duration_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture_units_are_frames: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture_structure_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_clip_ts_packet_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_clip_video_pes_count: Option<u64>,
    /// Number of coded-picture access units found by the native codec scanner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_clip_video_access_unit_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_clip_timestamped_picture_count: Option<u64>,
    pub picture_timing_complete: bool,
    pub picture_timing_status: String,
    #[serde(skip_serializing)]
    pub video_pes_timestamps: Vec<VideoPesTimestamp>,
    #[serde(skip_serializing)]
    pub video_access_units: Vec<VideoAccessUnitDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_timestamped_video_pes_count: Option<usize>,
    /// Number of coded pictures with an exact PES PTS anchor mapped inside the playlist window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_timestamp_anchored_access_unit_count: Option<usize>,
    /// Number of complete picture intervals overlapping the playlist-global presentation window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_picture_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trimmed_before_playlist_start_picture_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trimmed_after_playlist_end_picture_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_duration_retained_picture_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_play_item_eligible_picture_count: Option<usize>,
    /// Confirmed complete frames whose presentation intervals overlap the playlist timeline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_video_frame_count: Option<usize>,
    /// Optional independent FFmpeg count for this source clip's own [IN, OUT) interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoder_selected_frame_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoder_validation_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_picture_pts_clip_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_pts_clip_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_picture_start_playlist_90khz_subticks: Option<i64>,
    /// Natural end inferred from the next source-clip picture PTS, without clipping at PlayItem OUT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_natural_end_playlist_90khz_subticks: Option<i64>,
    /// Effective presentation interval end; may extend beyond this PlayItem's OUT endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_end_playlist_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_natural_duration_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_natural_duration_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_effective_duration_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_effective_duration_minus_median_interval_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_effective_end_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_duration_clipped_at_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_picture_pts_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_pts_provenance: Option<String>,
    pub segment_start_playlist_90khz_subticks: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoBoundaryDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    /// Difference between the incoming first-picture start and the outgoing last picture's
    /// natural end. Positive is a gap; negative is natural-interval overlap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_overlap_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_last_picture_natural_end_playlist_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_last_picture_end_playlist_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_last_picture_effective_duration_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_segment_end_playlist_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_first_picture_start_playlist_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_first_picture_offset_from_segment_start_90khz_subticks: Option<i64>,
    /// Gap from the outgoing PlayItem OUT endpoint to the incoming first picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_boundary_gap_90khz_subticks: Option<i64>,
    pub status: String,
}

fn playlist_duration_subticks(items: &[crate::DiscPlayItemReport]) -> Result<i64> {
    let total = items.iter().try_fold(0i128, |sum, item| {
        let duration = i128::from(item.out_time_45khz)
            .checked_sub(i128::from(item.in_time_45khz))?;
        if duration <= 0 { return None; }
        sum.checked_add(duration.checked_mul(2 * 1_568)?)
    }).context("invalid or overflowing concatenated playlist duration")?;
    i64::try_from(total).context("concatenated playlist duration exceeds supported PTS range")
}

fn complete_selected_frame_sum(items: &[VideoPlayItemDiagnostic]) -> Option<usize> {
    if items.iter().all(|item| item.selected_video_frame_count.is_some()) {
        Some(items.iter().map(|item| item.selected_video_frame_count.unwrap_or(0)).sum())
    } else {
        None
    }
}

fn timestamp_anchored_picture_sum(items: &[VideoPlayItemDiagnostic]) -> usize {
    items.iter().map(|item| item.selected_timestamp_anchored_access_unit_count.unwrap_or(0)).sum()
}

fn complete_decoder_frame_sum(items: &[VideoPlayItemDiagnostic]) -> Option<u64> {
    if items.iter().all(|item| item.decoder_selected_frame_count.is_some()) {
        Some(items.iter().map(|item| item.decoder_selected_frame_count.unwrap_or(0)).sum())
    } else {
        None
    }
}

fn decoder_validation_summary(
    requested: bool,
    _native_count: Option<usize>,
    decoder_count: Option<u64>,
    items: &[VideoPlayItemDiagnostic],
) -> String {
    if !requested { return "not_requested".to_owned(); }
    if decoder_count.is_some() {
        return "clip_local_ffmpeg_counts_available_not_comparable_to_playlist_global_eligibility".to_owned();
    }
    if items.iter().all(|item|
        item.decoder_validation_status.as_deref() == Some("ffmpeg_not_installed"))
    {
        "ffmpeg_not_installed".to_owned()
    } else {
        "decoder_validation_incomplete".to_owned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTimingReport {
    pub note: String,
    pub probe: String,
    pub decoder_validation_requested: bool,
    /// Decode-reference dependencies are not parsed by the current native picture scanner.
    pub decode_dependency_analysis_status: String,
    /// Sum of per-PlayItem picture candidates whose intervals overlap the playlist timeline.
    /// Candidates from adjacent PlayItems are not content-deduplicated.
    pub selected_video_frame_count: Option<usize>,
    pub trimmed_before_playlist_start_picture_count: Option<usize>,
    pub trimmed_after_playlist_end_picture_count: Option<usize>,
    pub unknown_duration_retained_picture_count: Option<usize>,
    pub cross_play_item_eligible_picture_count: Option<usize>,
    /// Coded pictures with exact PES PTS anchors inside the playlist timeline.
    pub timestamp_anchored_picture_count: usize,
    /// Sum of clip-local FFmpeg counts for each source's own [IN, OUT) interval.
    /// This is not a playlist-global picture eligibility count.
    pub decoder_selected_frame_count: Option<u64>,
    pub decoder_validation_status: String,
    pub play_items: Vec<VideoPlayItemDiagnostic>,
    pub boundaries: Vec<VideoBoundaryDiagnostic>,
}

fn unwrap_near(value: i64, expected: i64) -> i64 {
    let delta = i128::from(expected) - i128::from(value);
    let modulus = PTS_WRAP_SUBTICKS;
    let wraps = if delta >= 0 { (delta + modulus / 2) / modulus }
        else { -((-delta + modulus / 2) / modulus) };
    i64::try_from(i128::from(value) + wraps * modulus).unwrap_or(value)
}

#[cfg(test)]
fn assign_adjacent_pts_durations(frames: &mut [TimedVideoUnit]) -> bool {
    frames.sort_by_key(|unit| unit.pts_subticks);
    let strictly_increasing = frames.windows(2).all(|pair| pair[1].pts_subticks > pair[0].pts_subticks);
    for index in 0..frames.len() {
        let duration = frames.get(index + 1).and_then(|next| {
            let delta = next.pts_subticks.checked_sub(frames[index].pts_subticks)?;
            (delta > 0).then_some(delta)
        });
        frames[index].duration_subticks = duration;
        frames[index].duration_provenance =
            duration.map(|_| "next_picture_PTS".to_owned());
    }
    strictly_increasing
}

#[cfg(test)]
fn median_picture_interval(frames: &[TimedVideoUnit]) -> Option<i64> {
    let mut intervals = frames.windows(2).filter_map(|pair| {
        let delta = pair[1].pts_subticks.checked_sub(pair[0].pts_subticks)?;
        (delta > 0).then_some(delta)
    }).collect::<Vec<_>>();
    if intervals.is_empty() { return None; }
    intervals.sort_unstable();
    let middle = intervals.len() / 2;
    if intervals.len() % 2 == 1 { Some(intervals[middle]) }
    else {
        i64::try_from((i128::from(intervals[middle - 1]) + i128::from(intervals[middle])) / 2).ok()
    }
}

/// Infer the final picture duration only when the full observed cadence is stable.
/// Blu-ray PTS is quantized to whole 90 kHz ticks, so constant-rate 23.976 fps
/// naturally alternates 3,753/3,754 ticks. The mean preserves the fractional tick
/// rather than choosing the (biased) integer median. A spread of at most one tick
/// is accepted; larger variation may indicate variable cadence or a discontinuity.
#[cfg(test)]
fn infer_final_picture_duration(frames: &mut [TimedVideoUnit]) -> Option<i64> {
    if frames.len() < 4 { return None; }
    let intervals = frames.windows(2).map(|pair|
        pair[1].pts_subticks.checked_sub(pair[0].pts_subticks)
    ).collect::<Option<Vec<_>>>()?;
    if intervals.iter().any(|interval| *interval <= 0) { return None; }
    let minimum = *intervals.iter().min()?;
    let maximum = *intervals.iter().max()?;
    if maximum.checked_sub(minimum)? > 1_568 { return None; }
    let total = intervals.iter().try_fold(0i128, |sum, interval|
        sum.checked_add(i128::from(*interval)))?;
    let count = i128::try_from(intervals.len()).ok()?;
    let duration = i64::try_from((total + count / 2) / count).ok()?;
    if duration <= 0 { return None; }
    let final_picture = frames.last_mut()?;
    final_picture.duration_subticks = Some(duration);
    final_picture.duration_provenance =
        Some("stable_adjacent_picture_PTS_cadence_mean".to_owned());
    Some(duration)
}


const CODEC_PROBE_LIMIT: usize = 1024 * 1024;

#[derive(Default)]
struct VideoCsvWriters {
    pes: Option<std::io::BufWriter<std::fs::File>>,
    access_units: Option<std::io::BufWriter<std::fs::File>>,
    mpls_trimming: Option<std::io::BufWriter<std::fs::File>>,
}

fn csv_escape_video(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn write_pes_row(
    writer: &mut std::io::BufWriter<std::fs::File>,
    item: &crate::DiscPlayItemReport,
    pid: u16,
    pes: &VideoPesTimestamp,
) -> std::io::Result<()> {
    writeln!(writer, "{},{},{},{},{},{},{},{},{},{}",
        item.index, item.clip_id, pid, item.in_time_45khz, item.out_time_45khz,
        pes.pes_index, pes.elementary_start, pes.elementary_end,
        pes.pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
        pes.unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default())
}

fn write_access_unit_row(
    writer: &mut std::io::BufWriter<std::fs::File>,
    item: &crate::DiscPlayItemReport,
    pid: u16,
    au: &crate::native_video::StreamingAccessUnit,
) -> std::io::Result<()> {
    writeln!(writer, "{},{},{},{},{},{},{},{},{},{},{},{}",
        item.index, item.clip_id, pid, item.in_time_45khz, item.out_time_45khz,
        au.access_unit_index, au.elementary_start, au.elementary_end,
        au.containing_pes_index, au.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
        au.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
        au.is_pes_timestamp_anchor)
}

/// Count frames emitted by FFmpeg for the selected video PID and exact MPLS
/// interval. FFmpeg normalizes the source's initial timestamp to zero, matching
/// the clip-relative IN/OUT time domain used by MPLS. This is deliberately opt-in:
/// a full independent decode can be expensive on long playlists.
fn decode_selected_video_frames(
    source_path: &Path,
    pid: u16,
    in_time_45khz: u64,
    out_time_45khz: u64,
) -> (Option<u64>, Option<String>) {
    let start = in_time_45khz as f64 / 45_000.0;
    let end = out_time_45khz as f64 / 45_000.0;
    if end <= start {
        return (None, Some("invalid_mpls_interval".to_owned()));
    }
    let filter = format!("select=gte(t\\,{start:.9})*lt(t\\,{end:.9})");
    let map = format!("0:i:0x{pid:04x}");
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-xerror", "-nostats",
            "-progress", "pipe:1", "-i"])
        .arg(source_path)
        .args(["-map", &map, "-vf", &filter, "-fps_mode", "passthrough",
            "-an", "-sn", "-dn", "-f", "null", "-"])
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
            return (None, Some("ffmpeg_not_installed".to_owned())),
        Err(error) => return (None, Some(format!("ffmpeg_launch_failed: {error}"))),
    };
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim().chars().take(500).collect::<String>();
        return (None, Some(format!("ffmpeg_decode_failed: {detail}")));
    }
    let count = String::from_utf8_lossy(&output.stdout).lines()
        .filter_map(|line| line.strip_prefix("frame="))
        .filter_map(|value| value.trim().parse::<u64>().ok())
        .last();
    match count {
        Some(count) => (Some(count), Some("ffmpeg_decoded_selected_mpls_interval".to_owned())),
        None => (None, Some("ffmpeg_frame_count_missing".to_owned())),
    }
}

fn probe_clip_reader<R: Read>(
    reader: &mut R,
    source_path: &Path,
    item: &crate::DiscPlayItemReport,
    pid: u16,
    coding_type: u8,
    writers: &mut VideoCsvWriters,
    decoder_video_validation: bool,
    segment_start: i64,
    playlist_end: i64,
) -> Result<ClipVideoProbe> {
    use crate::native_video::{StreamingAccessUnitScanner, VideoCodec};
    let codec = match coding_type {
        0x02 => VideoCodec::Mpeg2,
        0x1b => VideoCodec::Avc,
        0x24 => VideoCodec::Hevc,
        other => anyhow::bail!("unsupported MPLS primary-video coding_type 0x{other:02x}"),
    };
    let input = i64::try_from(i128::from(item.in_time_45khz) * 2 * 1_568).unwrap_or(i64::MAX);
    let output = i64::try_from(i128::from(item.out_time_45khz) * 2 * 1_568).unwrap_or(i64::MAX);
    let segment_duration = output.checked_sub(input).context("invalid PlayItem IN/OUT interval")?;
    let segment_end = segment_start.checked_add(segment_duration)
        .context("playlist segment endpoint exceeds timestamp range")?;
    let source_len = std::fs::metadata(source_path)
        .with_context(|| format!("reading video clip metadata {}", source_path.display()))?.len();
    let mut scanner = StreamingAccessUnitScanner::new(codec);
    let mut codec_probe = Vec::with_capacity(CODEC_PROBE_LIMIT.min(64 * 1024));
    let mut timeline = PictureTimelineAccumulator::new(input, segment_start, segment_end, playlist_end);
    let mut access_unit_count = 0u64;
    let mut selected_timestamped_pes_count = 0usize;
    let mut current_pes: Option<VideoPesTimestamp> = None;
    let mut callback_error: Option<std::io::Error> = None;


    let demux = crate::video_stream::demux_pid_reader(reader, pid, 0, |chunk| {
        let is_new_pes = current_pes.as_ref()
            .map(|pes| pes.pes_index as u64 != chunk.pes_index)
            .unwrap_or(true);
        if is_new_pes {
            if let Some(previous) = current_pes.take() {
                if let Some(writer) = writers.pes.as_mut() {
                    if let Err(error) = write_pes_row(writer, item, pid, &previous) {
                        callback_error = Some(error);
                    }
                }
            }
            current_pes = Some(VideoPesTimestamp {
                pes_index: chunk.pes_index as usize,
                elementary_start: chunk.elementary_offset,
                elementary_end: chunk.elementary_offset,
                pts_90khz: chunk.pts_90khz,
                unwrapped_pts_90khz: chunk.unwrapped_pts_90khz,
            });
            if let Some(pts) = chunk.unwrapped_pts_90khz {
                if let Ok(subticks) = i64::try_from(i128::from(pts) * 1_568) {
                    let selected = unwrap_near(subticks, input);
                    let playlist_pts = segment_start.saturating_add(selected.saturating_sub(input));
                    if playlist_pts >= 0 && playlist_pts < playlist_end {
                        selected_timestamped_pes_count += 1;
                    }
                }
            }
        }
        if let Some(pes) = current_pes.as_mut() {
            pes.elementary_end = chunk.elementary_offset.saturating_add(chunk.bytes.len() as u64);
        }

        if codec_probe.len() < CODEC_PROBE_LIMIT {
            let take = (CODEC_PROBE_LIMIT - codec_probe.len()).min(chunk.bytes.len());
            codec_probe.extend_from_slice(&chunk.bytes[..take]);
        }

        scanner.push(chunk, &mut |au| {
            access_unit_count += 1;
            if let Some(writer) = writers.access_units.as_mut() {
                if callback_error.is_none() {
                    if let Err(error) = write_access_unit_row(writer, item, pid, &au) {
                        callback_error = Some(error);
                    }
                }
            }
            if au.is_pes_timestamp_anchor {
                if let Some(raw_pts) = au.containing_pes_unwrapped_pts_90khz {
                    if let Ok(pts_subticks) = i64::try_from(i128::from(raw_pts) * 1_568) {
                        timeline.push(pts_subticks);
                        // The complete interval is classified after the next picture PTS
                        // establishes its duration in presentation order.
                    }
                }
            }
        });
        if let Some(error) = callback_error.take() {
            return Err(error.into());
        }
        Ok(())
    }).with_context(|| format!("streaming TS/PES demux of video PID 0x{pid:04x}"))?;

    scanner.finish(demux.elementary_bytes, &mut |au| {
        access_unit_count += 1;
        if let Some(writer) = writers.access_units.as_mut() {
            if callback_error.is_none() {
                if let Err(error) = write_access_unit_row(writer, item, pid, &au) {
                    callback_error = Some(error);
                }
            }
        }
        if au.is_pes_timestamp_anchor {
            if let Some(raw_pts) = au.containing_pes_unwrapped_pts_90khz {
                if let Ok(pts_subticks) = i64::try_from(i128::from(raw_pts) * 1_568) {
                    timeline.push(pts_subticks);
                    // The complete interval is classified after the next picture PTS
                    // establishes its duration in presentation order.
                }
            }
        }
    });
    if let Some(error) = callback_error {
        return Err(anyhow::Error::from(error)).context("writing streamed video diagnostics");
    }
    if let Some(previous) = current_pes {
        if let Some(writer) = writers.pes.as_mut() {
            write_pes_row(writer, item, pid, &previous)
                .context("writing final streamed PES diagnostic")?;
        }
    }

    let timing = crate::native_video::codec_timing(&codec_probe, codec);
    let timeline = timeline.finish();
    let frame_structure_is_progressive = timing.picture_units_are_frames == Some(true);
    let picture_timing_complete = access_unit_count > 0
        && timeline.timestamped_picture_count as u64 == access_unit_count
        && frame_structure_is_progressive
        && timeline.strictly_increasing
        && !timeline.reorder_overflow;
    let picture_timing_status = if access_unit_count == 0 {
        "no_coded_picture_access_units"
    } else if timing.picture_units_are_frames == Some(false) {
        "interlaced_or_field_picture_timing_not_supported"
    } else if timing.picture_units_are_frames.is_none() {
        "picture_structure_not_confirmed"
    } else if timeline.reorder_overflow {
        "picture_pts_reorder_depth_exceeded_streaming_window"
    } else if timeline.timestamped_picture_count as u64 != access_unit_count {
        "missing_picture_level_pes_pts_anchor"
    } else if !timeline.strictly_increasing {
        "duplicate_or_non_increasing_picture_pts"
    } else {
        "complete_pes_pts_anchor_per_progressive_picture"
    }.to_owned();

    if let Some(writer) = writers.mpls_trimming.as_mut() {
        writeln!(writer, "SUMMARY,VIDEO,{},{},playlist_global_picture_intervals,{},{},{},{},{},{},{}",
            item.index, csv_escape_video(&item.clip_id),
            if picture_timing_complete { timeline.trimmed_before_playlist_start_count.to_string() } else { String::new() },
            if picture_timing_complete { timeline.trimmed_after_playlist_end_count.to_string() } else { String::new() },
            if picture_timing_complete { timeline.selected_picture_count.to_string() } else { String::new() },
            timeline.timestamped_picture_count,
            if picture_timing_complete { timeline.unknown_duration_retained_count.to_string() } else { String::new() },
            if picture_timing_complete { timeline.cross_play_item_eligible_count.to_string() } else { String::new() },
            picture_timing_complete)
            .context("writing playlist-global video interval summary")?;
    }

    let frame_rate = if picture_timing_complete { timeline.frame_rate.clone() } else { None };
    let median_interval = if picture_timing_complete { timeline.median_interval_estimate } else { None };
    let inferred_final_picture_duration = timeline.final_picture_duration_inferred;
    let (decoder_selected_frame_count, decoder_validation_status) = if decoder_video_validation {
        decode_selected_video_frames(source_path, pid, item.in_time_45khz, item.out_time_45khz)
    } else {
        (None, Some("not_requested".to_owned()))
    };

    Ok(ClipVideoProbe {
        codec_name: Some(match codec {
            VideoCodec::Avc => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Mpeg2 => "mpeg2video",
        }.to_owned()),
        picture_timing_complete,
        picture_timing_status,
        timestamped_picture_count: timeline.timestamped_picture_count,
        frame_rate,
        median_picture_interval_subticks: median_interval,
        frame_timing_provenance: if picture_timing_complete {
            Some(if inferred_final_picture_duration {
                "PES_PTS_adjacent_picture_deltas_with_stable_cadence_final_picture_extrapolation".to_owned()
            } else {
                "PES_PTS_delta_between_adjacent_pictures".to_owned()
            })
        } else { None },
        codec_timing_provenance: timing.provenance.clone(),
        codec_frame_duration_90khz_subticks: timing.frame_duration_90khz_subticks,
        picture_units_are_frames: timing.picture_units_are_frames,
        picture_structure_provenance: timing.picture_structure_provenance.clone(),
        whole_clip_access_unit_count: access_unit_count,
        ts_packet_count: source_len / demux.packet_size as u64,
        pes_count: demux.pes_packets,
        selected_timestamped_pes_count,
        selected_picture_count: timeline.selected_picture_count,
        trimmed_before_playlist_start_count: timeline.trimmed_before_playlist_start_count,
        trimmed_after_playlist_end_count: timeline.trimmed_after_playlist_end_count,
        unknown_duration_retained_count: timeline.unknown_duration_retained_count,
        cross_play_item_eligible_count: timeline.cross_play_item_eligible_count,
        first_selected_picture: timeline.first_selected_picture,
        last_selected_picture: timeline.last_selected_picture,
        last_source_picture_pts: timeline.last_source_picture_pts,
        decoder_selected_frame_count,
        decoder_validation_status,
    })
}

fn probe_clip(
    path: &Path,
    item: &crate::DiscPlayItemReport,
    pid: u16,
    coding_type: u8,
    writers: &mut VideoCsvWriters,
    segment_start: i64,
    playlist_end: i64,
) -> Result<ClipVideoProbe> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening video clip {}", path.display()))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    probe_clip_reader(&mut reader, path, item, pid, coding_type, writers, false, segment_start, playlist_end)
}

fn empty_item(item: &crate::DiscPlayItemReport, pid: Option<u16>, status: &str,
    detail: Option<String>, start: i64) -> VideoPlayItemDiagnostic {
    VideoPlayItemDiagnostic {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        video_pid: pid,
        mpls_in_time_45khz: item.in_time_45khz,
        mpls_out_time_45khz: item.out_time_45khz,
        status: status.to_owned(),
        detail,
        codec_name: None,
        frame_rate: None,
        median_picture_interval_90khz_subticks: None,
        median_picture_interval_method: None,
        frame_timing_provenance: None,
        codec_timing_provenance: None,
        codec_frame_duration_90khz_subticks: None,
        picture_units_are_frames: None,
        picture_structure_provenance: None,
        whole_clip_ts_packet_count: None,
        whole_clip_video_pes_count: None,
        whole_clip_video_access_unit_count: None,
        whole_clip_timestamped_picture_count: None,
        picture_timing_complete: false,
        picture_timing_status: "unavailable".to_owned(),
        video_pes_timestamps: Vec::new(),
        video_access_units: Vec::new(),
        selected_timestamped_video_pes_count: None,
        selected_timestamp_anchored_access_unit_count: None,
        selected_picture_count: None,
        trimmed_before_playlist_start_picture_count: None,
        trimmed_after_playlist_end_picture_count: None,
        unknown_duration_retained_picture_count: None,
        cross_play_item_eligible_picture_count: None,
        selected_video_frame_count: None,
        decoder_selected_frame_count: None,
        decoder_validation_status: None,
        first_picture_pts_clip_90khz_subticks: None,
        last_picture_pts_clip_90khz_subticks: None,
        first_picture_start_playlist_90khz_subticks: None,
        last_picture_natural_end_playlist_90khz_subticks: None,
        last_picture_end_playlist_90khz_subticks: None,
        last_picture_natural_duration_90khz_subticks: None,
        last_picture_natural_duration_provenance: None,
        last_picture_effective_duration_90khz_subticks: None,
        last_picture_effective_duration_minus_median_interval_90khz_subticks: None,
        last_picture_effective_end_provenance: None,
        last_picture_duration_clipped_at_out: None,
        first_picture_pts_provenance: None,
        last_picture_pts_provenance: None,
        segment_start_playlist_90khz_subticks: start,
    }
}
fn diagnostic_for_item(item: &crate::DiscPlayItemReport, pid: u16, probe: &ClipVideoProbe, start: i64)
    -> VideoPlayItemDiagnostic {
    let input = i64::try_from(i128::from(item.in_time_45khz) * 2 * 1_568).unwrap_or(i64::MAX);
    let first = probe.first_selected_picture.as_ref();
    let last = probe.last_selected_picture.as_ref();
    let first_playlist = first.map(|frame|
        start.saturating_add(frame.pts_subticks.saturating_sub(input)));
    let natural_end_clip = last.and_then(|frame| frame.duration_subticks
        .and_then(|duration| frame.pts_subticks.checked_add(duration)));
    let natural_end_playlist = natural_end_clip.map(|end|
        start.saturating_add(end.saturating_sub(input)));
    // Do not clip a picture's natural interval at its source PlayItem OUT:
    // its tail may occupy the next PlayItem's playlist segment.
    let effective_end_playlist = natural_end_playlist;
    let effective_duration = last.and_then(|frame| frame.duration_subticks);
    let effective_duration_minus_median = effective_duration.zip(probe.median_picture_interval_subticks)
        .map(|(duration, median)| duration.saturating_sub(median));
    let effective_end_provenance = last.and_then(|frame| frame.duration_provenance.clone());
    let duration_clipped = Some(false);
    VideoPlayItemDiagnostic {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        video_pid: Some(pid),
        mpls_in_time_45khz: item.in_time_45khz,
        mpls_out_time_45khz: item.out_time_45khz,
        status: if probe.picture_timing_complete && first.is_some() {
            "complete_picture_pts_and_adjacent_durations_playlist_global_eligibility"
        } else if probe.selected_picture_count == 0 {
            "no_picture_intervals_overlap_playlist_timeline"
        } else {
            "partial_picture_timing_not_sufficient_for_boundary_verdict"
        }.to_owned(),
        detail: None,
        codec_name: probe.codec_name.clone(),
        frame_rate: probe.frame_rate.clone(),
        median_picture_interval_90khz_subticks: probe.median_picture_interval_subticks,
        median_picture_interval_method: probe.median_picture_interval_subticks.map(|_| "P² online median estimate (approximate)".to_owned()),
        frame_timing_provenance: probe.frame_timing_provenance.clone(),
        codec_timing_provenance: probe.codec_timing_provenance.clone(),
        codec_frame_duration_90khz_subticks: probe.codec_frame_duration_90khz_subticks,
        picture_units_are_frames: probe.picture_units_are_frames,
        picture_structure_provenance: probe.picture_structure_provenance.clone(),
        whole_clip_ts_packet_count: Some(probe.ts_packet_count),
        whole_clip_video_pes_count: Some(probe.pes_count),
        whole_clip_video_access_unit_count: Some(probe.whole_clip_access_unit_count),
        whole_clip_timestamped_picture_count: Some(probe.timestamped_picture_count as u64),
        picture_timing_complete: probe.picture_timing_complete,
        picture_timing_status: probe.picture_timing_status.clone(),
        video_pes_timestamps: Vec::new(),
        video_access_units: Vec::new(),
        selected_timestamped_video_pes_count: Some(probe.selected_timestamped_pes_count),
        selected_timestamp_anchored_access_unit_count: Some(probe.selected_picture_count),
        selected_picture_count: if probe.picture_timing_complete { Some(probe.selected_picture_count) } else { None },
        trimmed_before_playlist_start_picture_count: probe.picture_timing_complete.then_some(probe.trimmed_before_playlist_start_count),
        trimmed_after_playlist_end_picture_count: probe.picture_timing_complete.then_some(probe.trimmed_after_playlist_end_count),
        unknown_duration_retained_picture_count: probe.picture_timing_complete.then_some(probe.unknown_duration_retained_count),
        cross_play_item_eligible_picture_count: probe.picture_timing_complete.then_some(probe.cross_play_item_eligible_count),
        selected_video_frame_count: if probe.picture_timing_complete { Some(probe.selected_picture_count) } else { None },
        decoder_selected_frame_count: probe.decoder_selected_frame_count,
        decoder_validation_status: probe.decoder_validation_status.clone(),
        first_picture_pts_clip_90khz_subticks: first.map(|frame| frame.pts_subticks),
        last_picture_pts_clip_90khz_subticks: last.map(|frame| frame.pts_subticks),
        first_picture_start_playlist_90khz_subticks: first_playlist,
        last_picture_natural_end_playlist_90khz_subticks: natural_end_playlist,
        last_picture_end_playlist_90khz_subticks: effective_end_playlist,
        last_picture_natural_duration_90khz_subticks: last.and_then(|frame| frame.duration_subticks),
        last_picture_natural_duration_provenance: last.and_then(|frame| frame.duration_provenance.clone()),
        last_picture_effective_duration_90khz_subticks: effective_duration,
        last_picture_effective_duration_minus_median_interval_90khz_subticks: effective_duration_minus_median,
        last_picture_effective_end_provenance: effective_end_provenance,
        last_picture_duration_clipped_at_out: duration_clipped,
        first_picture_pts_provenance: first.map(|frame| frame.pts_provenance.clone()),
        last_picture_pts_provenance: last.map(|frame| frame.pts_provenance.clone()),
        segment_start_playlist_90khz_subticks: start,
    }
}

fn build_boundaries(items: &[VideoPlayItemDiagnostic]) -> Vec<VideoBoundaryDiagnostic> {
    items.windows(2).map(|pair| {
        let outgoing = &pair[0];
        let incoming = &pair[1];
        let natural_delta = outgoing.last_picture_natural_end_playlist_90khz_subticks
            .zip(incoming.first_picture_start_playlist_90khz_subticks)
            .map(|(end, start)| start.saturating_sub(end));
        let outgoing_duration = i128::from(outgoing.mpls_out_time_45khz
            .saturating_sub(outgoing.mpls_in_time_45khz)) * 2 * 1_568;
        let outgoing_segment_end = i64::try_from(outgoing_duration).ok()
            .map(|duration| outgoing.segment_start_playlist_90khz_subticks.saturating_add(duration));
        let playlist_gap = outgoing_segment_end.zip(incoming.first_picture_start_playlist_90khz_subticks)
            .map(|(end, start)| start.saturating_sub(end));
        let incoming_offset = incoming.first_picture_start_playlist_90khz_subticks
            .map(|first| first.saturating_sub(incoming.segment_start_playlist_90khz_subticks));
        let status = if natural_delta.is_some() && playlist_gap.is_some() {
            "measured_natural_picture_interval_and_playlist_boundary"
        } else if playlist_gap.is_some() {
            "measured_playlist_boundary_natural_picture_end_unknown"
        } else {
            "incomplete_video_timing"
        };
        VideoBoundaryDiagnostic {
            outgoing_play_item: outgoing.play_item_index,
            incoming_play_item: incoming.play_item_index,
            outgoing_clip_id: outgoing.clip_id.clone(),
            incoming_clip_id: incoming.clip_id.clone(),
            gap_overlap_90khz_subticks: natural_delta,
            outgoing_last_picture_natural_end_playlist_90khz_subticks:
                outgoing.last_picture_natural_end_playlist_90khz_subticks,
            outgoing_last_picture_end_playlist_90khz_subticks:
                outgoing.last_picture_end_playlist_90khz_subticks,
            outgoing_last_picture_effective_duration_90khz_subticks:
                outgoing.last_picture_effective_duration_90khz_subticks,
            outgoing_segment_end_playlist_90khz_subticks: outgoing_segment_end,
            incoming_first_picture_start_playlist_90khz_subticks:
                incoming.first_picture_start_playlist_90khz_subticks,
            incoming_first_picture_offset_from_segment_start_90khz_subticks: incoming_offset,
            playlist_boundary_gap_90khz_subticks: playlist_gap,
            status: status.to_owned(),
        }
    }).collect()
}

/// Probe failures are reported but do not abort audio reconstruction. Each PlayItem is streamed independently so no per-clip result cache grows with picture count.
pub fn collect(items: &[crate::DiscPlayItemReport]) -> VideoTimingReport {
    collect_with_csv(items, None, None).expect("video timing collection without CSV output is infallible")
}

/// Collect diagnostics while optionally writing detailed PES/AU CSV rows as each
/// record becomes complete. No per-PES or per-access-unit vectors are retained.
pub fn collect_with_csv(
    items: &[crate::DiscPlayItemReport],
    pes_csv: Option<&Path>,
    access_units_csv: Option<&Path>,
) -> Result<VideoTimingReport> {
    let mut writers = VideoCsvWriters::default();
    if let Some(path) = pes_csv {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,pes_index,elementary_start,elementary_end,pts_90khz,unwrapped_pts_90khz")?;
        writers.pes = Some(writer);
    }
    if let Some(path) = access_units_csv {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,elementary_start,elementary_end,containing_pes_index,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,is_pes_timestamp_anchor")?;
        writers.access_units = Some(writer);
    }

    let mut diagnostics = Vec::with_capacity(items.len());
    let playlist_end = playlist_duration_subticks(items)?;
    let mut playlist_start = 0i64;
    for item in items {
        let pids = &item.playlist_primary_video_pids;
        let coding_types = &item.playlist_primary_video_coding_types;
        let diagnostic = if pids.len() != 1 {
            empty_item(item, pids.first().copied(), "primary_video_pid_ambiguous",
                Some(format!("MPLS STN reports {} primary-video PIDs; expected exactly one", pids.len())), playlist_start)
        } else if coding_types.len() != 1 {
            empty_item(item, pids.first().copied(), "primary_video_codec_ambiguous",
                Some(format!("MPLS STN reports {} primary-video coding types; expected exactly one", coding_types.len())), playlist_start)
        } else {
            let pid = pids[0];
            let coding_type = coding_types[0];
            match probe_clip(Path::new(&item.stream_path), item, pid, coding_type, &mut writers, playlist_start, playlist_end) {
                Ok(probe) => diagnostic_for_item(item, pid, &probe, playlist_start),
                Err(error) => {
                    let error = format!("{error:#}");
                    empty_item(item, Some(pid),
                        if error.contains("No such file") || error.contains("not found") { "video_source_unavailable" } else { "native_video_parse_failed" },
                        Some(error), playlist_start)
                }
            }
        };
        diagnostics.push(diagnostic);
        let duration = i128::from(item.out_time_45khz.saturating_sub(item.in_time_45khz)) * 2 * 1_568;
        playlist_start = playlist_start.saturating_add(i64::try_from(duration).unwrap_or(i64::MAX));
    }
    if let Some(writer) = writers.pes.as_mut() { writer.flush().context("flushing streamed PES CSV")?; }
    if let Some(writer) = writers.access_units.as_mut() { writer.flush().context("flushing streamed access-unit CSV")?; }
    if let Some(writer) = writers.mpls_trimming.as_mut() { writer.flush().context("flushing video MPLS trimming CSV")?; }

    let boundaries = build_boundaries(&diagnostics);
    let selected_video_frame_count = complete_selected_frame_sum(&diagnostics);
    let timestamp_anchored_picture_count = timestamp_anchored_picture_sum(&diagnostics);
    let trimmed_before_playlist_start_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.trimmed_before_playlist_start_picture_count?));
    let trimmed_after_playlist_end_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.trimmed_after_playlist_end_picture_count?));
    let unknown_duration_retained_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.unknown_duration_retained_picture_count?));
    let cross_play_item_eligible_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.cross_play_item_eligible_picture_count?));
    let decoder_selected_frame_count = complete_decoder_frame_sum(&diagnostics);
    let decoder_validation_status = decoder_validation_summary(
        false, selected_video_frame_count, decoder_selected_frame_count, &diagnostics,
    );
    Ok(VideoTimingReport {
        note: "Incremental native Rust TS/PES demux and AVC/HEVC/MPEG-2 picture-start scan. Picture eligibility uses complete presentation intervals mapped into concatenated playlist time [0, playlist OUT), preserving incoming pre-IN and outgoing post-OUT candidates that overlap the valid playlist timeline. Unknown-duration pictures are retained conservatively when their start precedes playlist OUT. Per-PlayItem eligible counts are candidate counts and are not content-deduplicated. Decode-reference dependencies are not analysed, so outside-window counts are presentation exclusions, not proof that a coded picture is safe to remove from a decodable stream. The optional FFmpeg check remains clip-local and is not compared with playlist-global candidate counts. Aggregate video durations use the codec-signalled fixed picture duration multiplied by the counted pictures. The P² median adjacent-PTS interval remains an approximate diagnostic only and is never used as a duration basis. If the codec does not provide an unambiguous fixed picture duration, aggregate codec-duration values remain unavailable. Detailed PES/AU CSV records are written as they become complete when requested. PTS values are in 1/1568 of a 90 kHz tick; MPLS IN/OUT values are in 45 kHz ticks. Diagnostic only; remux and audio selection are unchanged.".to_owned(),
        probe: "streaming native Rust TS/PES demux + incremental AVC/HEVC/MPEG-2 picture-boundary parser; adjacent-picture PTS duration inference".to_owned(),
        play_items: diagnostics,
        boundaries,
        decoder_validation_requested: false,
        decode_dependency_analysis_status: "not_analyzed".to_owned(),
        selected_video_frame_count,
        trimmed_before_playlist_start_picture_count,
        trimmed_after_playlist_end_picture_count,
        unknown_duration_retained_picture_count,
        cross_play_item_eligible_picture_count,
        timestamp_anchored_picture_count,
        decoder_selected_frame_count,
        decoder_validation_status,
    })
}


/// Build video diagnostics incrementally from selected-PID packets routed by the
/// authoritative playlist-wide demux pass. No transport or elementary-stream spool
/// and no second read of the source M2TS files are required.

#[derive(Debug)]
enum VideoPacketMessage {
    Packet { bytes: [u8; 192], len: usize },
    EndItem,
}

/// Bounded packet hand-off from the authoritative playlist reader to the
/// incremental video TS/PES and codec scanners. The synchronous channel caps
/// queued transport data; no selected-video transport spool is created.
pub struct VideoTimingPacketStream {
    sender: std::sync::mpsc::SyncSender<VideoPacketMessage>,
    worker: std::thread::JoinHandle<Result<VideoTimingReport>>,
}

impl VideoTimingPacketStream {
    pub fn new(
        items: &[crate::DiscPlayItemReport],
        pes_csv: Option<&Path>,
        access_units_csv: Option<&Path>,
        mpls_trimming_csv: Option<&Path>,
        decoder_video_validation: bool,
    ) -> Result<Self> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(128);
        let items = items.to_vec();
        let pes_csv = pes_csv.map(Path::to_path_buf);
        let access_units_csv = access_units_csv.map(Path::to_path_buf);
        let mpls_trimming_csv = mpls_trimming_csv.map(Path::to_path_buf);
        let worker = std::thread::Builder::new()
            .name("video-timing-stream".to_owned())
            .spawn(move || collect_from_packet_channel(items, receiver, pes_csv.as_deref(), access_units_csv.as_deref(), mpls_trimming_csv.as_deref(), decoder_video_validation))
            .context("starting incremental video timing worker")?;
        Ok(Self { sender, worker })
    }

    /// Submit one selected-PID transport packet. The bounded channel applies
    /// back-pressure if the codec scanner is temporarily behind the source.
    pub fn push_packet(&self, packet: &[u8]) -> Result<()> {
        anyhow::ensure!(matches!(packet.len(), 188 | 192),
            "unexpected transport packet size {}", packet.len());
        let mut bytes = [0u8; 192];
        bytes[..packet.len()].copy_from_slice(packet);
        self.sender.send(VideoPacketMessage::Packet { bytes, len: packet.len() })
            .map_err(|_| anyhow::anyhow!("incremental video timing worker stopped accepting packets"))
    }

    /// Mark the end of one logical PlayItem. Repeated physical clips remain
    /// separate because each item receives its own scanner and timeline.
    pub fn finish_item(&self) -> Result<()> {
        self.sender.send(VideoPacketMessage::EndItem)
            .map_err(|_| anyhow::anyhow!("incremental video timing worker stopped before PlayItem end"))
    }

    /// Close the packet stream and collect the completed bounded report.
    pub fn finish(self) -> Result<VideoTimingReport> {
        let Self { sender, worker } = self;
        drop(sender);
        worker.join().map_err(|_| anyhow::anyhow!("incremental video timing worker panicked"))?
    }
}

struct VideoPacketChannelReader {
    receiver: std::sync::mpsc::Receiver<VideoPacketMessage>,
    packet: [u8; 192],
    packet_len: usize,
    packet_offset: usize,
    item_ended: bool,
}

impl VideoPacketChannelReader {
    fn new(receiver: std::sync::mpsc::Receiver<VideoPacketMessage>) -> Self {
        Self { receiver, packet: [0; 192], packet_len: 0, packet_offset: 0, item_ended: false }
    }

    fn begin_item(&mut self) {
        self.packet_len = 0;
        self.packet_offset = 0;
        self.item_ended = false;
    }

    /// Discard any queued remainder after a parse error so the next PlayItem
    /// starts at its own first packet rather than consuming stale input.
    fn discard_item(&mut self) -> Result<()> {
        if self.item_ended { return Ok(()); }
        self.packet_len = 0;
        self.packet_offset = 0;
        loop {
            match self.receiver.recv() {
                Ok(VideoPacketMessage::Packet { .. }) => {}
                Ok(VideoPacketMessage::EndItem) => {
                    self.item_ended = true;
                    return Ok(());
                }
                Err(_) => anyhow::bail!("video packet stream closed before PlayItem end"),
            }
        }
    }
}

impl Read for VideoPacketChannelReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() { return Ok(0); }
        loop {
            if self.packet_offset < self.packet_len {
                let count = output.len().min(self.packet_len - self.packet_offset);
                output[..count].copy_from_slice(&self.packet[self.packet_offset..self.packet_offset + count]);
                self.packet_offset += count;
                return Ok(count);
            }
            if self.item_ended { return Ok(0); }
            match self.receiver.recv() {
                Ok(VideoPacketMessage::Packet { bytes, len }) => {
                    self.packet = bytes;
                    self.packet_len = len;
                    self.packet_offset = 0;
                }
                Ok(VideoPacketMessage::EndItem) => {
                    self.item_ended = true;
                    return Ok(0);
                }
                Err(_) => return Ok(0),
            }
        }
    }
}

fn collect_from_packet_channel(
    items: Vec<crate::DiscPlayItemReport>,
    receiver: std::sync::mpsc::Receiver<VideoPacketMessage>,
    pes_csv: Option<&Path>,
    access_units_csv: Option<&Path>,
    mpls_trimming_csv: Option<&Path>,
    decoder_video_validation: bool,
) -> Result<VideoTimingReport> {
    let mut reader = VideoPacketChannelReader::new(receiver);
    let mut writers = VideoCsvWriters::default();
    if let Some(path) = mpls_trimming_csv {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writeln!(writer, "record_type,stream,play_item_index,clip_id,unit_type,before_playlist_start,after_playlist_end,eligible_candidates,input_total,unknown_duration_retained,cross_play_item_candidates,picture_timing_complete")?;
        writers.mpls_trimming = Some(writer);
    }
    if let Some(path) = pes_csv {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,pes_index,elementary_start,elementary_end,pts_90khz,unwrapped_pts_90khz")?;
        writers.pes = Some(writer);
    }
    if let Some(path) = access_units_csv {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,elementary_start,elementary_end,containing_pes_index,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,is_pes_timestamp_anchor")?;
        writers.access_units = Some(writer);
    }

    let mut diagnostics = Vec::with_capacity(items.len());
    let playlist_end = playlist_duration_subticks(&items)?;
    let mut playlist_start = 0i64;
    for item in &items {
        reader.begin_item();
        let pids = &item.playlist_primary_video_pids;
        let coding_types = &item.playlist_primary_video_coding_types;
        let diagnostic = if pids.len() != 1 {
            reader.discard_item()?;
            empty_item(item, pids.first().copied(), "primary_video_pid_ambiguous",
                Some(format!("MPLS STN reports {} primary-video PIDs; expected exactly one", pids.len())), playlist_start)
        } else if coding_types.len() != 1 {
            reader.discard_item()?;
            empty_item(item, pids.first().copied(), "primary_video_codec_ambiguous",
                Some(format!("MPLS STN reports {} primary-video coding types; expected exactly one", coding_types.len())), playlist_start)
        } else {
            let pid = pids[0];
            let coding_type = coding_types[0];
            match probe_clip_reader(&mut reader, Path::new(&item.stream_path), item, pid, coding_type, &mut writers, decoder_video_validation, playlist_start, playlist_end) {
                Ok(probe) => diagnostic_for_item(item, pid, &probe, playlist_start),
                Err(error) => {
                    reader.discard_item()?;
                    let error = format!("{error:#}");
                    empty_item(item, Some(pid),
                        if error.contains("No such file") || error.contains("not found") { "video_source_unavailable" } else { "native_video_parse_failed" },
                        Some(error), playlist_start)
                }
            }
        };
        diagnostics.push(diagnostic);
        let duration = i128::from(item.out_time_45khz.saturating_sub(item.in_time_45khz)) * 2 * 1_568;
        playlist_start = playlist_start.saturating_add(i64::try_from(duration).unwrap_or(i64::MAX));
    }
    if let Some(writer) = writers.pes.as_mut() { writer.flush().context("flushing streamed PES CSV")?; }
    if let Some(writer) = writers.access_units.as_mut() { writer.flush().context("flushing streamed access-unit CSV")?; }

    let boundaries = build_boundaries(&diagnostics);
    let selected_video_frame_count = complete_selected_frame_sum(&diagnostics);
    let timestamp_anchored_picture_count = timestamp_anchored_picture_sum(&diagnostics);
    let trimmed_before_playlist_start_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.trimmed_before_playlist_start_picture_count?));
    let trimmed_after_playlist_end_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.trimmed_after_playlist_end_picture_count?));
    let unknown_duration_retained_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.unknown_duration_retained_picture_count?));
    let cross_play_item_eligible_picture_count = diagnostics.iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.cross_play_item_eligible_picture_count?));
    let decoder_selected_frame_count = complete_decoder_frame_sum(&diagnostics);
    let decoder_validation_status = decoder_validation_summary(
        decoder_video_validation, selected_video_frame_count, decoder_selected_frame_count, &diagnostics,
    );
    Ok(VideoTimingReport {
        note: "Incremental native Rust TS/PES demux and AVC/HEVC/MPEG-2 picture-start scan. Selected video PID packets are routed directly from the shared playlist pass through a bounded in-memory channel; no video transport or elementary-stream spool is created. Picture eligibility uses complete presentation intervals mapped from clip-local PTS into concatenated playlist time [0, playlist OUT), preserving incoming pre-IN and outgoing post-OUT candidates that overlap the valid playlist timeline. Unknown-duration pictures are retained conservatively when their start precedes playlist OUT. Per-PlayItem eligible counts are candidate counts and are not content-deduplicated or decode-dependency validated. Aggregate video durations use the codec-signalled fixed picture duration multiplied by the counted pictures; the approximate P² median PTS interval is diagnostic only. The median adjacent-picture interval is a P² online estimate. Detailed PES/AU CSV records are written as they become complete when requested. PTS values are in 1/1568 of a 90 kHz tick; MPLS IN/OUT values are in 45 kHz ticks. Diagnostic only; remux and audio selection are unchanged.".to_owned(),
        probe: "shared-pass selected-video-PID routing + bounded packet channel + incremental TS/PES demux + streaming AVC/HEVC/MPEG-2 picture-boundary parser; adjacent-picture PTS duration inference".to_owned(),
        play_items: diagnostics,
        boundaries,
        decoder_validation_requested: decoder_video_validation,
        decode_dependency_analysis_status: "not_analyzed".to_owned(),
        selected_video_frame_count,
        trimmed_before_playlist_start_picture_count,
        trimmed_after_playlist_end_picture_count,
        unknown_duration_retained_picture_count,
        cross_play_item_eligible_picture_count,
        timestamp_anchored_picture_count,
        decoder_selected_frame_count,
        decoder_validation_status,
    })
}

pub fn write_boundaries_csv(report: &VideoTimingReport, path: &Path) -> Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writeln!(writer, "outgoing_play_item,incoming_play_item,outgoing_clip_id,incoming_clip_id,gap_overlap_90khz_subticks,outgoing_last_picture_natural_end_playlist_90khz_subticks,outgoing_last_picture_end_playlist_90khz_subticks,outgoing_last_picture_effective_duration_90khz_subticks,outgoing_segment_end_playlist_90khz_subticks,incoming_first_picture_start_playlist_90khz_subticks,incoming_first_picture_offset_from_segment_start_90khz_subticks,playlist_boundary_gap_90khz_subticks,status")?;
    for boundary in &report.boundaries {
        writeln!(writer, "{},{},{},{},{},{},{},{},{},{},{},{},{}",
            boundary.outgoing_play_item, boundary.incoming_play_item,
            boundary.outgoing_clip_id, boundary.incoming_clip_id,
            opt(boundary.gap_overlap_90khz_subticks),
            opt(boundary.outgoing_last_picture_natural_end_playlist_90khz_subticks),
            opt(boundary.outgoing_last_picture_end_playlist_90khz_subticks),
            opt(boundary.outgoing_last_picture_effective_duration_90khz_subticks),
            opt(boundary.outgoing_segment_end_playlist_90khz_subticks),
            opt(boundary.incoming_first_picture_start_playlist_90khz_subticks),
            opt(boundary.incoming_first_picture_offset_from_segment_start_90khz_subticks),
            opt(boundary.playlist_boundary_gap_90khz_subticks),
            boundary.status)?;
    }
    writer.flush().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

/// Write every source video PES timestamp and its elementary-stream byte range.
pub fn write_pes_csv(report: &VideoTimingReport, path: &Path) -> Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,pes_index,elementary_start,elementary_end,pts_90khz,unwrapped_pts_90khz")?;
    for item in &report.play_items {
        for pes in &item.video_pes_timestamps {
            writeln!(writer, "{},{},{},{},{},{},{},{},{},{}",
                item.play_item_index, item.clip_id, item.video_pid.map(|v| v.to_string()).unwrap_or_default(),
                item.mpls_in_time_45khz, item.mpls_out_time_45khz, pes.pes_index,
                pes.elementary_start, pes.elementary_end,
                pes.pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                pes.unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default())?;
        }
    }
    writer.flush().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}


/// Write every parsed video access unit and its containing PES/timestamp association.
pub fn write_access_units_csv(report: &VideoTimingReport, path: &Path) -> Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writeln!(writer, "play_item_index,clip_id,video_pid,mpls_in_time_45khz,mpls_out_time_45khz,access_unit_index,elementary_start,elementary_end,containing_pes_index,containing_pes_pts_90khz,containing_pes_unwrapped_pts_90khz,is_pes_timestamp_anchor")?;
    for item in &report.play_items {
        for au in &item.video_access_units {
            writeln!(writer, "{},{},{},{},{},{},{},{},{},{},{},{}",
                item.play_item_index, item.clip_id, item.video_pid.map(|v| v.to_string()).unwrap_or_default(),
                item.mpls_in_time_45khz, item.mpls_out_time_45khz, au.access_unit_index,
                au.elementary_start, au.elementary_end,
                au.containing_pes_index.map(|v| v.to_string()).unwrap_or_default(),
                au.containing_pes_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                au.containing_pes_unwrapped_pts_90khz.map(|v| v.to_string()).unwrap_or_default(),
                au.is_pes_timestamp_anchor)?;
        }
    }
    writer.flush().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

fn opt<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

#[cfg(test)]
fn select_range(units: &[TimedVideoUnit], input: i64, output: i64) -> Vec<TimedVideoUnit> {
    let mut selected = units.iter().filter_map(|unit| {
        let pts = unwrap_near(unit.pts_subticks, input);
        (pts >= input && pts < output).then_some(TimedVideoUnit {
            pts_subticks: pts,
            duration_subticks: unit.duration_subticks,
            duration_provenance: unit.duration_provenance.clone(),
            pts_provenance: unit.pts_provenance.clone(),
        })
    }).collect::<Vec<_>>();
    selected.sort_by_key(|unit| unit.pts_subticks);
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(pts: i64) -> TimedVideoUnit {
        TimedVideoUnit {
            pts_subticks: pts,
            duration_subticks: None,
            duration_provenance: None,
            pts_provenance: "test".to_owned(),
        }
    }

    #[test]
    fn p2_median_estimate_tracks_a_long_monotonic_sample() {
        let mut median = P2Median::default();
        for value in 1..=1_000 {
            median.push(value);
        }
        let estimate = median.estimate().unwrap();
        assert!((495..=505).contains(&estimate), "unexpected median estimate: {estimate}");
    }

    #[test]
    fn streaming_picture_timeline_reorders_and_retains_only_selected_edges() {
        let mut timeline = PictureTimelineAccumulator::new(100, 0, 350, 350);
        for pts in [300, 100, 200, 400, 500] {
            timeline.push(pts);
        }
        let summary = timeline.finish();
        assert_eq!(summary.timestamped_picture_count, 5);
        assert_eq!(summary.selected_picture_count, 4);
        assert_eq!(summary.first_selected_picture.as_ref().unwrap().pts_subticks, 100);
        assert_eq!(summary.first_selected_picture.as_ref().unwrap().duration_subticks, Some(100));
        assert_eq!(summary.last_selected_picture.as_ref().unwrap().pts_subticks, 400);
        assert_eq!(summary.last_selected_picture.as_ref().unwrap().duration_subticks, Some(100));
        assert_eq!(summary.median_interval_estimate, Some(100));
        assert!(summary.strictly_increasing);
        assert!(!summary.reorder_overflow);
    }

    #[test]
    fn streaming_picture_timeline_marks_reorder_beyond_window_indeterminate() {
        let mut timeline = PictureTimelineAccumulator::new(-10, 0, 1_010, 1_010);
        for pts in 0..=(MAX_PTS_REORDER_DEPTH as i64) {
            timeline.push(pts);
        }
        timeline.push(-1);
        let summary = timeline.finish();
        assert!(summary.reorder_overflow);
        assert!(!summary.strictly_increasing);
        assert!(summary.first_selected_picture.is_none());
        assert!(summary.last_selected_picture.is_none());
    }

    #[test]
    fn packet_channel_reader_keeps_logical_playitems_separate() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let first = [0x11u8; 188];
        let second = [0x22u8; 192];
        let mut first_packet = [0u8; 192];
        first_packet[..188].copy_from_slice(&first);
        let mut second_packet = [0u8; 192];
        second_packet.copy_from_slice(&second);
        sender.send(VideoPacketMessage::Packet { bytes: first_packet, len: 188 }).unwrap();
        sender.send(VideoPacketMessage::EndItem).unwrap();
        sender.send(VideoPacketMessage::Packet { bytes: second_packet, len: 192 }).unwrap();
        sender.send(VideoPacketMessage::EndItem).unwrap();

        let mut reader = VideoPacketChannelReader::new(receiver);
        let mut first_read = vec![0u8; 188];
        reader.begin_item();
        reader.read_exact(&mut first_read).unwrap();
        assert_eq!(first_read, first);
        let mut byte = [0u8; 1];
        assert_eq!(reader.read(&mut byte).unwrap(), 0);

        reader.begin_item();
        let mut second_read = vec![0u8; 192];
        reader.read_exact(&mut second_read).unwrap();
        assert_eq!(second_read, second);
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn duplicate_pts_prevent_streaming_final_picture_extrapolation() {
        let mut timeline = PictureTimelineAccumulator::new(0, 0, 1_000, 1_000);
        for pts in [0, 100, 100, 200, 300, 400] {
            timeline.push(pts);
        }
        let summary = timeline.finish();
        assert!(!summary.strictly_increasing);
        assert!(!summary.final_picture_duration_inferred);
        assert!(summary.last_selected_picture.as_ref().unwrap().duration_subticks.is_none());
    }

    #[test]
    fn adjacent_picture_pts_define_individual_durations() {
        let mut frames = vec![unit(30_000), unit(22_000), unit(25_753)];
        assert!(assign_adjacent_pts_durations(&mut frames));
        assert_eq!(frames.iter().map(|frame| frame.pts_subticks).collect::<Vec<_>>(),
            vec![22_000, 25_753, 30_000]);
        assert_eq!(frames.iter().map(|frame| frame.duration_subticks).collect::<Vec<_>>(),
            vec![Some(3_753), Some(4_247), None]);
    }

    #[test]
    fn duplicate_picture_pts_do_not_produce_a_complete_timeline() {
        let mut frames = vec![unit(10_000), unit(10_000), unit(13_754)];
        assert!(!assign_adjacent_pts_durations(&mut frames));
        assert_eq!(frames[0].duration_subticks, None);
        assert_eq!(frames[1].duration_subticks, Some(3_754));
        assert_eq!(frames[2].duration_subticks, None);
    }

    #[test]
    fn median_interval_uses_observed_pts_deltas() {
        let mut frames = vec![unit(0), unit(3_753 * 1_568), unit((3_753 + 3_754) * 1_568)];
        assert!(assign_adjacent_pts_durations(&mut frames));
        assert_eq!(median_picture_interval(&frames), Some(3_753 * 1_568 + 784));
    }

    #[test]
    fn stable_3753_3754_tick_cadence_infers_fractional_final_duration() {
        let tick = 1_568i64;
        let mut frames = vec![
            unit(0),
            unit(3_753 * tick),
            unit((3_753 + 3_754) * tick),
            unit((3_753 + 2 * 3_754) * tick),
            unit((3_753 + 3 * 3_754) * tick),
        ];
        assert!(assign_adjacent_pts_durations(&mut frames));
        let inferred = infer_final_picture_duration(&mut frames).unwrap();
        assert_eq!(inferred, 3_753 * tick + 1_176);
        assert_eq!(frames.last().unwrap().duration_provenance.as_deref(),
            Some("stable_adjacent_picture_PTS_cadence_mean"));
    }

    #[test]
    fn variable_cadence_does_not_infer_final_picture_duration() {
        let mut frames = vec![
            unit(0), unit(3_753 * 1_568), unit(8_000 * 1_568),
            unit(11_753 * 1_568),
        ];
        assert!(assign_adjacent_pts_durations(&mut frames));
        assert_eq!(infer_final_picture_duration(&mut frames), None);
        assert_eq!(frames.last().unwrap().duration_subticks, None);
    }

    #[test]
    fn ffmpeg_decoder_validation_counts_only_the_selected_interval() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let generated = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                "testsrc=size=64x64:rate=24000/1001", "-t", "1", "-c:v", "libx264",
                "-f", "mpegts", "-y"])
            .arg(temp.path())
            .status();
        let Ok(status) = generated else { return; };
        if !status.success() { return; }

        // 0.2s <= PTS < 0.8s contains 15 frames at 24000/1001 fps.
        let (count, status) = decode_selected_video_frames(temp.path(), 0x0100, 9_000, 36_000);
        assert_eq!(status.as_deref(), Some("ffmpeg_decoded_selected_mpls_interval"));
        assert_eq!(count, Some(15));
    }

    fn timed_unit_with_duration(pts: i64, duration: Option<i64>) -> TimedVideoUnit {
        TimedVideoUnit {
            pts_subticks: pts,
            duration_subticks: duration,
            duration_provenance: duration.map(|_| "test".to_owned()),
            pts_provenance: "test".to_owned(),
        }
    }

    #[test]
    fn playlist_global_eligibility_keeps_incoming_pre_in_picture_overlapping_previous_segment() {
        let mut timeline = PictureTimelineAccumulator::new(100, 1_000, 2_000, 3_000);
        timeline.record_selected(timed_unit_with_duration(90, Some(20))); // maps to [990, 1010)
        let summary = timeline.finish();
        assert_eq!(summary.selected_picture_count, 1);
        assert_eq!(summary.cross_play_item_eligible_count, 1);
    }

    #[test]
    fn playlist_global_eligibility_keeps_outgoing_post_out_picture_overlapping_next_segment() {
        let mut timeline = PictureTimelineAccumulator::new(100, 0, 1_000, 2_000);
        timeline.record_selected(timed_unit_with_duration(1_090, Some(20))); // maps to [990, 1010)
        let summary = timeline.finish();
        assert_eq!(summary.selected_picture_count, 1);
        assert_eq!(summary.cross_play_item_eligible_count, 1);
    }

    #[test]
    fn playlist_global_eligibility_trims_wholly_pre_start_and_keeps_start_straddler() {
        let mut timeline = PictureTimelineAccumulator::new(100, 0, 1_000, 1_000);
        timeline.record_selected(timed_unit_with_duration(50, Some(20))); // [-50, -30)
        timeline.record_selected(timed_unit_with_duration(90, Some(20))); // [-10, 10)
        let summary = timeline.finish();
        assert_eq!(summary.trimmed_before_playlist_start_count, 1);
        assert_eq!(summary.selected_picture_count, 1);
    }

    #[test]
    fn playlist_global_eligibility_keeps_final_out_straddler_and_trims_exact_out_start() {
        let mut timeline = PictureTimelineAccumulator::new(100, 0, 1_000, 1_000);
        timeline.record_selected(timed_unit_with_duration(1_090, Some(20))); // [990, 1010)
        timeline.record_selected(timed_unit_with_duration(1_100, Some(20))); // [1000, 1020)
        let summary = timeline.finish();
        assert_eq!(summary.selected_picture_count, 1);
        assert_eq!(summary.trimmed_after_playlist_end_count, 1);
    }

    #[test]
    fn playlist_global_eligibility_retains_unknown_duration_conservatively() {
        let mut timeline = PictureTimelineAccumulator::new(100, 0, 1_000, 1_000);
        timeline.record_selected(timed_unit_with_duration(90, None)); // starts at -10
        let summary = timeline.finish();
        assert_eq!(summary.selected_picture_count, 1);
        assert_eq!(summary.unknown_duration_retained_count, 1);
    }

    #[test]
    fn selected_range_is_half_open_and_preserves_source_duration() {
        let frames = vec![TimedVideoUnit {
            pts_subticks: 100,
            duration_subticks: Some(50),
            duration_provenance: Some("test".to_owned()),
            pts_provenance: "test".to_owned(),
        }];
        let selected = select_range(&frames, 100, 150);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].duration_subticks, Some(50));
        assert!(select_range(&frames, 100, 100).is_empty());
        assert!(select_range(&frames, 101, 150).is_empty());
    }
}
