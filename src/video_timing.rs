//! Video-frame timing diagnostics for each MPLS PlayItem.
//!
//! Native Rust TS/PES demux and AVC/HEVC/MPEG-2 access-unit timing diagnostics.
//! PES timestamps are kept distinct from picture timestamps; no FFmpeg tools are invoked.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use memmap2::MmapOptions;
use std::{collections::HashMap, io::{Seek, SeekFrom, Write}, path::Path};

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
    pes_timestamps: Vec<VideoPesTimestamp>,
    access_units: Vec<VideoAccessUnitDiagnostic>,
    frame_rate: Option<String>,
    median_picture_interval_subticks: Option<i64>,
    frame_timing_provenance: Option<String>,
    codec_timing_provenance: Option<String>,
    whole_clip_access_unit_count: u64,
    ts_packet_count: u64,
    pes_count: u64,
    packets: Vec<TimedVideoUnit>,
    frames: Vec<TimedVideoUnit>,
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
    /// Median of adjacent picture PTS intervals; individual durations remain per-picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_picture_interval_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_timing_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_timing_provenance: Option<String>,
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
    /// Number of coded pictures with an exact PES PTS anchor in [IN, OUT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_timestamp_anchored_access_unit_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_picture_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_picture_pts_clip_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_pts_clip_90khz_subticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_picture_start_playlist_90khz_subticks: Option<i64>,
    /// Natural end inferred from the next source-clip picture PTS, before MPLS OUT clipping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_picture_natural_end_playlist_90khz_subticks: Option<i64>,
    /// Effective selected interval end, clipped to the PlayItem OUT endpoint.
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTimingReport {
    pub note: String,
    pub probe: String,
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

fn observed_average_frame_rate(frames: &[TimedVideoUnit]) -> Option<String> {
    let first = frames.first()?.pts_subticks;
    let last = frames.last()?.pts_subticks;
    let intervals = i128::try_from(frames.len().checked_sub(1)?).ok()?;
    let elapsed = i128::from(last.checked_sub(first)?);
    if intervals <= 0 || elapsed <= 0 { return None; }
    let rate = (90_000.0 * 1_568.0 * intervals as f64) / elapsed as f64;
    Some(format!("{rate:.6} fps (PTS-derived average)"))
}

fn video_codec(coding_type: u8) -> Result<crate::native_video::VideoCodec> {
    use crate::native_video::VideoCodec;
    match coding_type {
        0x02 => Ok(VideoCodec::Mpeg2),
        0x1b => Ok(VideoCodec::Avc),
        0x24 => Ok(VideoCodec::Hevc),
        other => anyhow::bail!("unsupported MPLS primary-video coding_type 0x{other:02x}"),
    }
}

fn probe_clip(path: &Path, pid: u16, coding_type: u8) -> Result<ClipVideoProbe> {
    let source_len = std::fs::metadata(path)
        .with_context(|| format!("reading video clip metadata {}", path.display()))?
        .len();
    // Keep source M2TS access behind the shared segmented-reader abstraction.
    let mut source = crate::SegmentedReader::new([path]);
    let mut es_file = tempfile::tempfile().context("creating temporary video elementary-stream spool")?;
    let demux = crate::demux_segmented_pid_to_writer(&mut source, pid, 0, &mut es_file)
        .with_context(|| format!("native streaming TS/PES demux of video PID 0x{pid:04x}"))?;
    es_file.flush().context("flushing temporary video elementary-stream spool")?;
    probe_clip_from_es_file(coding_type, source_len, es_file, demux)
}

/// Build video timing from an elementary-stream spool produced by a shared
/// audio/video transport demux pass.
fn probe_clip_from_demuxed_es(
    source_path: &Path,
    pid: u16,
    coding_type: u8,
    es_path: &Path,
    demux: crate::DemuxReport,
) -> Result<ClipVideoProbe> {
    let source_len = std::fs::metadata(source_path)
        .with_context(|| format!("reading video clip metadata {}", source_path.display()))?
        .len();
    let es_file = std::fs::File::open(es_path)
        .with_context(|| format!("opening demuxed video elementary spool {}", es_path.display()))?;
    probe_clip_from_es_file(coding_type, source_len, es_file, demux)
}

fn probe_clip_from_es_file(
    coding_type: u8,
    source_len: u64,
    mut es_file: std::fs::File,
    demux: crate::DemuxReport,
) -> Result<ClipVideoProbe> {
    use crate::native_video::{access_units, VideoCodec};
    if let Some(error) = &demux.demux_error {
        anyhow::bail!("video PID demux failed: {error}");
    }
    let codec = video_codec(coding_type)?;
    es_file.seek(SeekFrom::Start(0)).context("rewinding temporary video elementary-stream spool")?;
    // SAFETY: the temporary elementary file is immutable while this mapping is alive.
    let es = unsafe { MmapOptions::new().map(&es_file) }
        .context("memory-mapping temporary video elementary-stream spool")?;
    let ranges = access_units(&es, codec);
    let timing = crate::native_video::codec_timing(&es, codec);

    let packets = demux.pes_segments.iter().filter_map(|segment| {
        let pts = i64::try_from(i128::from(segment.unwrapped_pts_90khz?) * 1_568).ok()?;
        Some(TimedVideoUnit { pts_subticks: pts, duration_subticks: None, duration_provenance: None, pts_provenance: "PES_PTS".to_owned() })
    }).collect::<Vec<_>>();

    // Associate AUs with PES segments in one forward pass. The previous code
    // rescanned every AU for every PES (and vice versa), making long clips quadratic.
    let mut associations = vec![None::<(usize, bool)>; ranges.len()];
    let mut first_au_by_pes = vec![None::<usize>; demux.pes_segments.len()];
    let mut pes_index = 0usize;
    for (au_index, range) in ranges.iter().enumerate() {
        let start = range.start as u64;
        while pes_index < demux.pes_segments.len()
            && start >= demux.pes_segments[pes_index].elementary_end
        {
            pes_index += 1;
        }
        if let Some(segment) = demux.pes_segments.get(pes_index) {
            if start >= segment.elementary_start && start < segment.elementary_end {
                let is_first = first_au_by_pes[pes_index].is_none();
                if is_first { first_au_by_pes[pes_index] = Some(au_index); }
                associations[au_index] = Some((pes_index, is_first));
            }
        }
    }

    // A PES PTS anchors only the first coded-picture AU beginning in that PES.
    // No timestamp is invented for a second picture in the same PES.
    let mut frames = Vec::new();
    for association in &associations {
        if let Some((pes_index, true)) = association {
            if let Some(raw_pts) = demux.pes_segments[*pes_index].unwrapped_pts_90khz {
                if let Ok(pts_subticks) = i64::try_from(i128::from(raw_pts) * 1_568) {
                    frames.push(TimedVideoUnit {
                        pts_subticks,
                        duration_subticks: None,
                        duration_provenance: None,
                        pts_provenance: "PES_PTS_for_first_AU_in_PES".to_owned(),
                    });
                }
            }
        }
    }
    let pts_strictly_increasing = assign_adjacent_pts_durations(&mut frames);
    let frame_structure_is_progressive = timing.picture_units_are_frames == Some(true);
    let picture_timing_complete = !ranges.is_empty()
        && frames.len() == ranges.len()
        && frame_structure_is_progressive
        && pts_strictly_increasing;
    let inferred_final_picture_duration = if picture_timing_complete {
        infer_final_picture_duration(&mut frames)
    } else {
        None
    };

    let picture_timing_status = if ranges.is_empty() {
        "no_coded_picture_access_units"
    } else if timing.picture_units_are_frames == Some(false) {
        "interlaced_or_field_picture_timing_not_supported"
    } else if timing.picture_units_are_frames.is_none() {
        "picture_structure_not_confirmed"
    } else if frames.len() != ranges.len() {
        "missing_picture_level_pes_pts_anchor"
    } else if !pts_strictly_increasing {
        "duplicate_or_non_increasing_picture_pts"
    } else {
        "complete_pes_pts_anchor_per_progressive_picture"
    }.to_owned();

    let frame_rate = if picture_timing_complete { observed_average_frame_rate(&frames) } else { None };
    let median_interval = if picture_timing_complete { median_picture_interval(&frames) } else { None };
    Ok(ClipVideoProbe {
        codec_name: Some(match codec {
            VideoCodec::Avc => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Mpeg2 => "mpeg2video",
        }.to_owned()),
        picture_timing_complete,
        picture_timing_status,
        timestamped_picture_count: frames.len(),
        frame_rate,
        median_picture_interval_subticks: median_interval,
        frame_timing_provenance: if picture_timing_complete {
            Some(if inferred_final_picture_duration.is_some() {
                "PES_PTS_adjacent_picture_deltas_with_stable_cadence_final_picture_extrapolation".to_owned()
            } else {
                "PES_PTS_delta_between_adjacent_pictures".to_owned()
            })
        } else { None },
        codec_timing_provenance: timing.provenance.clone(),
        whole_clip_access_unit_count: ranges.len() as u64,
        ts_packet_count: source_len / demux.packet_size as u64,
        pes_count: demux.pes_packets,
        pes_timestamps: demux.pes_segments.iter().enumerate().map(|(index, segment)| VideoPesTimestamp {
            pes_index: index,
            elementary_start: segment.elementary_start,
            elementary_end: segment.elementary_end,
            pts_90khz: segment.pts_90khz,
            unwrapped_pts_90khz: segment.unwrapped_pts_90khz,
        }).collect(),
        access_units: ranges.iter().enumerate().map(|(au_index, range)| {
            let association = associations[au_index];
            let containing = association.map(|(pes_index, is_anchor)| {
                (pes_index, &demux.pes_segments[pes_index], is_anchor)
            });
            VideoAccessUnitDiagnostic {
                access_unit_index: au_index,
                elementary_start: range.start as u64,
                elementary_end: range.end as u64,
                containing_pes_index: containing.map(|v| v.0),
                containing_pes_pts_90khz: containing.and_then(|v| v.1.pts_90khz),
                containing_pes_unwrapped_pts_90khz: containing.and_then(|v| v.1.unwrapped_pts_90khz),
                is_pes_timestamp_anchor: containing.map(|v| v.2).unwrap_or(false),
            }
        }).collect(),
        packets,
        frames,
    })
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
        frame_timing_provenance: None,
        codec_timing_provenance: None,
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

fn diagnostic_for_item(item: &crate::DiscPlayItemReport, pid: u16, probe: &ClipVideoProbe, start: i64)
    -> VideoPlayItemDiagnostic {
    let input = i64::try_from(i128::from(item.in_time_45khz) * 2 * 1_568).unwrap_or(i64::MAX);
    let output = i64::try_from(i128::from(item.out_time_45khz) * 2 * 1_568).unwrap_or(i64::MAX);
    let packets = select_range(&probe.packets, input, output);
    let frames = select_range(&probe.frames, input, output);
    let first = frames.first();
    let last = frames.last();
    let first_playlist = first.map(|frame|
        start.saturating_add(frame.pts_subticks.saturating_sub(input)));
    let natural_end_clip = last.and_then(|frame| frame.duration_subticks
        .and_then(|duration| frame.pts_subticks.checked_add(duration)));
    let natural_end_playlist = natural_end_clip.map(|end|
        start.saturating_add(end.saturating_sub(input)));
    // MPLS OUT is the exclusive end of this PlayItem's selected presentation interval.
    // A final source-clip picture has a natural duration only when the complete
    // source-clip PTS sequence demonstrated a stable adjacent-picture cadence.
    let is_final_source_picture = last.zip(probe.frames.last())
        .map(|(selected, final_picture)| selected.pts_subticks == final_picture.pts_subticks)
        .unwrap_or(false);
    let effective_end_clip = match natural_end_clip {
        Some(end) => Some(end.min(output)),
        None if probe.picture_timing_complete && is_final_source_picture && last.is_some() => Some(output),
        None => None,
    };
    let effective_end_playlist = effective_end_clip.map(|end|
        start.saturating_add(end.saturating_sub(input)));
    let effective_duration = last.zip(effective_end_clip)
        .and_then(|(frame, end)| end.checked_sub(frame.pts_subticks));
    let effective_duration_minus_median = effective_duration.zip(probe.median_picture_interval_subticks)
        .map(|(duration, median)| duration.saturating_sub(median));
    let effective_end_provenance = match (natural_end_clip, effective_end_clip) {
        (Some(natural), Some(effective)) if natural > output && effective == output
            && is_final_source_picture && last
                .and_then(|frame| frame.duration_provenance.as_deref())
                == Some("stable_adjacent_picture_PTS_cadence_mean") =>
            Some("stable_adjacent_picture_PTS_cadence_inferred_natural_end_clipped_at_MPLS_OUT".to_owned()),
        (Some(natural), Some(effective)) if natural > output && effective == output =>
            Some("MPLS_OUT_clips_natural_picture_interval".to_owned()),
        (Some(_), Some(_)) if is_final_source_picture && last
            .and_then(|frame| frame.duration_provenance.as_deref())
            == Some("stable_adjacent_picture_PTS_cadence_mean") =>
            Some("stable_adjacent_picture_PTS_cadence_inferred_final_picture_end".to_owned()),
        (Some(_), Some(_)) => Some("next_picture_PTS".to_owned()),
        (None, Some(_)) if is_final_source_picture && probe.picture_timing_complete =>
            Some("MPLS_OUT_endpoint_final_source_picture_natural_duration_unknown".to_owned()),
        _ => None,
    };
    let duration_clipped = natural_end_clip.map(|end| end > output);
    VideoPlayItemDiagnostic {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        video_pid: Some(pid),
        mpls_in_time_45khz: item.in_time_45khz,
        mpls_out_time_45khz: item.out_time_45khz,
        status: if probe.picture_timing_complete && first.is_some() {
            "complete_picture_pts_and_adjacent_durations"
        } else if frames.is_empty() {
            "no_picture_pts_in_playitem_range"
        } else {
            "partial_picture_timing_not_sufficient_for_boundary_verdict"
        }.to_owned(),
        detail: None,
        codec_name: probe.codec_name.clone(),
        frame_rate: probe.frame_rate.clone(),
        median_picture_interval_90khz_subticks: probe.median_picture_interval_subticks,
        frame_timing_provenance: probe.frame_timing_provenance.clone(),
        codec_timing_provenance: probe.codec_timing_provenance.clone(),
        whole_clip_ts_packet_count: Some(probe.ts_packet_count),
        whole_clip_video_pes_count: Some(probe.pes_count),
        whole_clip_video_access_unit_count: Some(probe.whole_clip_access_unit_count),
        whole_clip_timestamped_picture_count: Some(probe.timestamped_picture_count as u64),
        picture_timing_complete: probe.picture_timing_complete,
        picture_timing_status: probe.picture_timing_status.clone(),
        video_pes_timestamps: probe.pes_timestamps.clone(),
        video_access_units: probe.access_units.clone(),
        selected_timestamped_video_pes_count: Some(packets.len()),
        selected_timestamp_anchored_access_unit_count: Some(frames.len()),
        selected_picture_count: if probe.picture_timing_complete { Some(frames.len()) } else { None },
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

/// Pre-demuxed video elementary streams keyed by (source path, PID, coding type).
pub type VideoDemuxCache = HashMap<(String, u16, u8), (std::path::PathBuf, crate::DemuxReport)>;

/// Incrementally builds playlist video timing while allowing each temporary
/// elementary-stream spool to be deleted as soon as its clip has been probed.
pub struct VideoTimingCollector {
    cache: HashMap<(String, u16, u8), std::result::Result<ClipVideoProbe, String>>,
    diagnostics: Vec<VideoPlayItemDiagnostic>,
    playlist_start: i64,
}

impl VideoTimingCollector {
    pub fn new(item_capacity: usize) -> Self {
        Self {
            cache: HashMap::new(),
            diagnostics: Vec::with_capacity(item_capacity),
            playlist_start: 0,
        }
    }

    /// Add one PlayItem. If a shared-demux video spool is supplied, it is read
    /// immediately and is no longer needed when this method returns. Repeated
    /// references reuse the in-memory clip probe rather than reopening a spool.
    pub fn push_item(
        &mut self,
        item: &crate::DiscPlayItemReport,
        demuxed_es: Option<(&Path, &crate::DemuxReport)>,
    ) {
        let pids = &item.playlist_primary_video_pids;
        let coding_types = &item.playlist_primary_video_coding_types;
        let diagnostic = if pids.len() != 1 {
            empty_item(item, pids.first().copied(), "primary_video_pid_ambiguous",
                Some(format!("MPLS STN reports {} primary-video PIDs; expected exactly one", pids.len())), self.playlist_start)
        } else if coding_types.len() != 1 {
            empty_item(item, pids.first().copied(), "primary_video_codec_ambiguous",
                Some(format!("MPLS STN reports {} primary-video coding types; expected exactly one", coding_types.len())), self.playlist_start)
        } else {
            let pid = pids[0];
            let coding_type = coding_types[0];
            let key = (item.stream_path.clone(), pid, coding_type);
            let result = self.cache.entry(key).or_insert_with(|| {
                if let Some((es_path, demux)) = demuxed_es {
                    probe_clip_from_demuxed_es(
                        Path::new(&item.stream_path), pid, coding_type, es_path, demux.clone(),
                    ).map_err(|error| format!("{error:#}"))
                } else {
                    probe_clip(Path::new(&item.stream_path), pid, coding_type)
                        .map_err(|error| format!("{error:#}"))
                }
            }).clone();
            match result {
                Ok(probe) => diagnostic_for_item(item, pid, &probe, self.playlist_start),
                Err(error) => empty_item(item, Some(pid),
                    if error.contains("No such file") || error.contains("not found") { "video_source_unavailable" } else { "native_video_parse_failed" },
                    Some(error), self.playlist_start),
            }
        };
        self.diagnostics.push(diagnostic);
        let duration = i128::from(item.out_time_45khz.saturating_sub(item.in_time_45khz)) * 2 * 1_568;
        self.playlist_start = self.playlist_start.saturating_add(i64::try_from(duration).unwrap_or(i64::MAX));
    }

    /// Consume a per-PlayItem transport-packet spool captured by the shared
    /// playlist reader. Only the selected video PID is present in this spool;
    /// demux it to a short-lived elementary stream and parse immediately.
    pub fn push_item_from_transport_spool(
        &mut self,
        item: &crate::DiscPlayItemReport,
        transport: &mut std::fs::File,
    ) {
        let selection = (item.playlist_primary_video_pids.len() == 1
            && item.playlist_primary_video_coding_types.len() == 1)
            .then(|| (item.playlist_primary_video_pids[0], item.playlist_primary_video_coding_types[0]));
        let Some((pid, coding_type)) = selection else {
            self.push_item(item, None);
            return;
        };
        let key = (item.stream_path.clone(), pid, coding_type);
        if self.cache.contains_key(&key) {
            self.push_item(item, None);
            return;
        }

        let result = (|| -> Result<ClipVideoProbe> {
            use std::io::{Seek, SeekFrom, Write};
            transport.seek(SeekFrom::Start(0)).context("rewinding captured video transport packets")?;
            let mut elementary = tempfile::NamedTempFile::new()
                .context("creating temporary video elementary-stream spool")?;
            let demux = crate::demux_pid_to_writer(transport, pid, 0, elementary.as_file_mut())
                .with_context(|| format!("demultiplexing captured video PID 0x{pid:04x}"))?;
            elementary.flush().context("flushing captured video elementary-stream spool")?;
            let source_len = std::fs::metadata(&item.stream_path)
                .with_context(|| format!("reading video clip metadata {}", item.stream_path))?.len();
            let file = elementary.reopen().context("reopening captured video elementary stream")?;
            probe_clip_from_es_file(coding_type, source_len, file, demux)
        })().map_err(|error| format!("{error:#}"));
        self.cache.insert(key, result);
        self.push_item(item, None);
    }

    pub fn finish(self) -> VideoTimingReport {
        let boundaries = build_boundaries(&self.diagnostics);
        VideoTimingReport {
            note: "Native Rust TS/PES demux and codec access-unit scan. A picture PTS is accepted only from the PES timestamp anchoring the first picture AU in that PES. When every progressive picture has its own anchor, each picture's natural duration is derived from the next picture PTS in presentation order; no fixed codec cadence or equal-spacing interpolation is required. The final source-clip picture's natural duration is inferred from the mean adjacent-picture PTS interval only when all observed intervals span no more than one 90 kHz tick; otherwise it remains unknown. The inferred natural end is kept distinct from its effective selected end clipped at MPLS OUT. At each PlayItem, the natural outgoing picture end is reported separately from its effective end clipped to the MPLS OUT endpoint; the incoming picture's playlist start is mapped from its clip-local PTS relative to IN. Boundary diagnostics therefore distinguish natural picture-interval gap/overlap from any gap after the playlist OUT endpoint. Interlaced/field picture structures, missing anchors, duplicate PTS and non-increasing presentation timestamps remain indeterminate. Detailed PES/AU byte ranges are exported only with --debug. PTS values are in 1/1568 of a 90 kHz tick; MPLS IN/OUT values are in 45 kHz ticks. Diagnostic only; remux and audio selection are unchanged.".to_owned(),
            probe: "native Rust TS/PES demux + AVC/HEVC/MPEG-2 access-unit and picture-structure parser; adjacent-picture PTS duration inference".to_owned(),
            play_items: self.diagnostics,
            boundaries,
        }
    }
}

/// Probe failures are reported but do not abort audio reconstruction. Repeated clips are cached.
pub fn collect(items: &[crate::DiscPlayItemReport]) -> VideoTimingReport {
    collect_with_demux_cache(items, &HashMap::new())
}

/// Collect video timing while reusing elementary-stream spools produced by the
/// playlist's shared audio/video TS demux pass.
pub fn collect_with_demux_cache(
    items: &[crate::DiscPlayItemReport],
    demux_cache: &VideoDemuxCache,
) -> VideoTimingReport {
    let mut collector = VideoTimingCollector::new(items.len());
    for item in items {
        let selection = (item.playlist_primary_video_pids.len() == 1
            && item.playlist_primary_video_coding_types.len() == 1)
            .then(|| (item.playlist_primary_video_pids[0], item.playlist_primary_video_coding_types[0]));
        let cached = selection.and_then(|(pid, coding)| demux_cache.get(&(item.stream_path.clone(), pid, coding)));
        collector.push_item(item, cached.map(|(path, report)| (path.as_path(), report)));
    }
    collector.finish()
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
