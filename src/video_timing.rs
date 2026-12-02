//! Video-frame timing diagnostics for each MPLS PlayItem.
//!
//! Native Rust TS/PES demux and AVC/HEVC/MPEG-2 access-unit timing diagnostics.
//! PES timestamps are kept distinct from picture timestamps; no FFmpeg tools are invoked.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, path::Path};

const SUBTICKS_PER_SECOND: i128 = 90_000 * 1_568;
const PTS_WRAP_SUBTICKS: i128 = (1i128 << 33) * 1_568;
const GRID_TOLERANCE_SUBTICKS: i64 = 1_568;

#[derive(Debug, Clone)]
struct TimedVideoUnit { pts_subticks: i64, duration_subticks: i64, pts_provenance: String }

#[derive(Debug, Clone)]
struct ClipVideoProbe {
    codec_name: Option<String>,
    pes_timestamps: Vec<VideoPesTimestamp>,
    access_units: Vec<VideoAccessUnitDiagnostic>,
    frame_rate: Option<String>,
    frame_duration_subticks: Option<i64>,
    whole_clip_packet_count: Option<u64>,
    whole_clip_frame_count: Option<u64>,
    ts_packet_count: Option<u64>,
    pes_count: Option<u64>,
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
    pub video_pid: Option<u16>,
    pub mpls_in_time_45khz: u64,
    pub mpls_out_time_45khz: u64,
    pub status: String,
    pub detail: Option<String>,
    pub codec_name: Option<String>,
    pub frame_rate: Option<String>,
    pub frame_duration_90khz_subticks: Option<i64>,
    /// Legacy field name: native diagnostics currently store video PES count here; not TS packets or AUs.
    pub whole_clip_video_packet_count: Option<u64>,
    pub whole_clip_ts_packet_count: Option<u64>,
    pub whole_clip_video_pes_count: Option<u64>,
    pub whole_clip_decoded_frame_count: Option<u64>,
    pub video_pes_timestamps: Vec<VideoPesTimestamp>,
    pub video_access_units: Vec<VideoAccessUnitDiagnostic>,
    pub selected_video_packet_count: Option<usize>,
    /// Number of coded pictures whose containing PES carries a timestamp anchor in [IN, OUT).
    pub selected_timestamp_anchored_access_unit_count: Option<usize>,
    /// Exact per-picture PTS count; None until codec picture-timing syntax is parsed.
    pub selected_decoded_frame_count: Option<usize>,
    /// Clip-local PTS values in 1/1568 of a 90 kHz tick.
    pub first_frame_pts_90khz_subticks: Option<i64>,
    pub last_frame_pts_90khz_subticks: Option<i64>,
    pub first_frame_pts_provenance: Option<String>,
    pub last_frame_pts_provenance: Option<String>,
    pub last_frame_duration_90khz_subticks: Option<i64>,
    pub segment_start_playlist_90khz_subticks: i64,
    /// MLP-equivalent segment duration: whole-clip video packet count multiplied by 1/r_frame_rate.
    pub mlp_segment_duration_90khz_subticks: Option<i64>,
    /// Cumulative segment start using MLP's packet-count-derived durations, not MPLS durations.
    pub mlp_segment_start_playlist_90khz_subticks: Option<i64>,
    pub mlp_segment_end_playlist_90khz_subticks: Option<i64>,
    pub mlp_start_minus_mpls_start_90khz_subticks: Option<i64>,
    pub first_frame_playlist_90khz_subticks: Option<i64>,
    pub last_frame_end_playlist_90khz_subticks: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoBoundaryDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    /// Positive means a presentation gap; negative means the outgoing frame overlaps the incoming start.
    pub gap_overlap_90khz_subticks: Option<i64>,
    pub outgoing_last_frame_end_playlist_90khz_subticks: Option<i64>,
    pub incoming_first_frame_playlist_90khz_subticks: Option<i64>,
    pub incoming_first_frame_offset_from_segment_start_90khz_subticks: Option<i64>,
    pub boundary_falls_on_video_frame_grid: Option<bool>,
    pub boundary_grid_error_90khz_subticks: Option<i64>,
    pub boundary_grid_index: Option<i64>,
    /// Incoming start on the MLP packet-count-derived timeline.
    pub mlp_incoming_segment_start_playlist_90khz_subticks: Option<i64>,
    pub mlp_start_minus_mpls_boundary_90khz_subticks: Option<i64>,
    pub mlp_boundary_falls_on_video_frame_grid: Option<bool>,
    pub mlp_boundary_grid_error_90khz_subticks: Option<i64>,
    pub frame_duration_90khz_subticks: Option<i64>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTimingReport {
    pub note: String,
    pub probe: String,
    pub play_items: Vec<VideoPlayItemDiagnostic>,
    pub boundaries: Vec<VideoBoundaryDiagnostic>,
}

fn rational(value: Option<&str>) -> Option<(i128, i128)> {
    let (n, d) = value?.split_once('/')?;
    let n = n.parse::<i128>().ok()?;
    let d = d.parse::<i128>().ok()?;
    (n > 0 && d > 0).then_some((n, d))
}
fn round_ratio(n: i128, d: i128) -> Option<i128> {
    if d <= 0 { return None; }
    Some(if n >= 0 { (n + d / 2) / d } else { -((-n + d / 2) / d) })
}
fn to_subticks(value: i128, time_base: (i128, i128)) -> Option<i64> {
    let n = value.checked_mul(time_base.0)?.checked_mul(SUBTICKS_PER_SECOND)?;
    i64::try_from(round_ratio(n, time_base.1)?).ok()
}
fn json_i128(value: Option<&Value>) -> Option<i128> {
    let v = value?;
    v.as_i64().map(i128::from)
        .or_else(|| v.as_u64().map(i128::from))
        .or_else(|| v.as_str().and_then(|s| s.parse::<i128>().ok()))
}
fn parse_pid_id(value: Option<&Value>) -> Option<u16> {
    let s = value?.as_str()?;
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok()
    } else { s.parse().ok() }
}
fn unwrap_near(value: i64, expected: i64) -> i64 {
    let wraps = round_ratio(i128::from(expected) - i128::from(value), PTS_WRAP_SUBTICKS).unwrap_or(0);
    i64::try_from(i128::from(value) + wraps * PTS_WRAP_SUBTICKS).unwrap_or(value)
}
fn parse_units(entries: Option<&Vec<Value>>, stream_index: u64, time_base: (i128, i128),
    fallback_duration: Option<i64>, frame: bool) -> Vec<TimedVideoUnit> {
    let mut units = entries.into_iter().flatten().filter_map(|entry| {
        if entry.get("stream_index").and_then(Value::as_u64) != Some(stream_index) { return None; }
        let (pts_value, pts_provenance) = if frame {
            if let Some(pts) = json_i128(entry.get("pts")) { (pts, "frame_pts") }
            else { (json_i128(entry.get("best_effort_timestamp"))?, "best_effort_timestamp") }
        } else { (json_i128(entry.get("pts"))?, "packet_pts") };
        let pts_subticks = to_subticks(pts_value, time_base)?;
        let duration_value = if frame { json_i128(entry.get("pkt_duration")) } else { json_i128(entry.get("duration")) };
        let duration_subticks = duration_value.and_then(|v| to_subticks(v, time_base))
            .filter(|v| *v > 0).or(fallback_duration).unwrap_or(0);
        Some(TimedVideoUnit { pts_subticks, duration_subticks, pts_provenance: pts_provenance.to_owned() })
    }).collect::<Vec<_>>();
    units.sort_by_key(|unit| unit.pts_subticks);
    units
}
fn parse_probe_json(value: &Value, expected_pid: u16) -> Result<ClipVideoProbe> {
    let streams = value.get("streams").and_then(Value::as_array).context("ffprobe JSON has no streams array")?;
    let matching = streams.iter().filter(|stream|
        stream.get("codec_type").and_then(Value::as_str) == Some("video")
            && parse_pid_id(stream.get("id")) == Some(expected_pid)).collect::<Vec<_>>();
    anyhow::ensure!(matching.len() == 1,
        "ffprobe found {} video streams matching MPLS primary-video PID 0x{expected_pid:04x}", matching.len());
    let stream = matching[0];
    let stream_index = stream.get("index").and_then(Value::as_u64).context("ffprobe video stream has no index")?;
    let time_base = rational(stream.get("time_base").and_then(Value::as_str))
        .context("ffprobe video stream has no usable time_base")?;
    let rate = rational(stream.get("r_frame_rate").and_then(Value::as_str))
        .or_else(|| rational(stream.get("avg_frame_rate").and_then(Value::as_str)));
    let frame_rate = stream.get("r_frame_rate").and_then(Value::as_str).filter(|v| *v != "0/0")
        .or_else(|| stream.get("avg_frame_rate").and_then(Value::as_str)).map(str::to_owned);
    let frame_duration_subticks = rate.and_then(|(num, den)|
        round_ratio(SUBTICKS_PER_SECOND.checked_mul(den)?, num)
            .and_then(|v| i64::try_from(v).ok()).filter(|v| *v > 0));
    let packet_entries = value.get("packets").and_then(Value::as_array);
    let frame_entries = value.get("frames").and_then(Value::as_array);
    let count_for_stream = |entries: Option<&Vec<Value>>| -> u64 {
        entries.into_iter().flatten()
            .filter(|entry| entry.get("stream_index").and_then(Value::as_u64) == Some(stream_index))
            .count() as u64
    };
    let packets = parse_units(packet_entries, stream_index, time_base, frame_duration_subticks, false);
    let frames = parse_units(frame_entries, stream_index, time_base, frame_duration_subticks, true);
    Ok(ClipVideoProbe {
        codec_name: stream.get("codec_name").and_then(Value::as_str).map(str::to_owned),
        pes_timestamps: Vec::new(),
        access_units: Vec::new(),
        frame_rate, frame_duration_subticks,
        whole_clip_packet_count: json_i128(stream.get("nb_read_packets")).and_then(|v| u64::try_from(v).ok())
            .or_else(|| Some(count_for_stream(packet_entries))),
        whole_clip_frame_count: json_i128(stream.get("nb_read_frames")).and_then(|v| u64::try_from(v).ok())
            .or_else(|| Some(count_for_stream(frame_entries))),
        ts_packet_count: None,
        pes_count: None,
        packets, frames,
    })
}
fn probe_clip(path: &Path, pid: u16, coding_type: u8) -> Result<ClipVideoProbe> {
    use crate::native_video::{access_units, VideoCodec};
    let codec = match coding_type {
        0x02 => VideoCodec::Mpeg2,
        0x1b => VideoCodec::Avc,
        0x24 => VideoCodec::Hevc,
        other => anyhow::bail!("unsupported MPLS primary-video coding_type 0x{other:02x}"),
    };
    let bytes = std::fs::read(path).with_context(|| format!("reading video clip {}", path.display()))?;
    let (es, demux) = crate::demux_pid(&bytes, pid, 0)
        .with_context(|| format!("native TS/PES demux of video PID 0x{pid:04x}"))?;
    let ranges = access_units(&es, codec);
    let packets = demux.pes_segments.iter().filter_map(|segment| {
        let pts = i64::try_from(i128::from(segment.unwrapped_pts_90khz?) * 1_568).ok()?;
        Some(TimedVideoUnit { pts_subticks: pts, duration_subticks: 0, pts_provenance: "PES_PTS".to_owned() })
    }).collect::<Vec<_>>();
    // PES PTS anchors only the first AU beginning in that PES.
    let mut frames = Vec::new();
    for segment in &demux.pes_segments {
        let Some(raw_pts) = segment.unwrapped_pts_90khz else { continue; };
        if ranges.iter().any(|unit| unit.start as u64 >= segment.elementary_start
            && (unit.start as u64) < segment.elementary_end) {
            if let Ok(pts_subticks) = i64::try_from(i128::from(raw_pts) * 1_568) {
                frames.push(TimedVideoUnit { pts_subticks, duration_subticks: 0,
                    pts_provenance: "PES_PTS_anchor_for_first_AU_in_PES".to_owned() });
            }
        }
    }
    frames.sort_by_key(|unit| unit.pts_subticks);
    Ok(ClipVideoProbe {
        codec_name: Some(match codec { VideoCodec::Avc => "h264", VideoCodec::Hevc => "hevc", VideoCodec::Mpeg2 => "mpeg2video" }.to_owned()),
        frame_rate: None, frame_duration_subticks: None,
        whole_clip_packet_count: None,
        whole_clip_frame_count: Some(ranges.len() as u64),
        ts_packet_count: Some((bytes.len() / demux.packet_size) as u64),
        pes_count: Some(demux.pes_packets),
        pes_timestamps: demux.pes_segments.iter().enumerate().map(|(index, segment)| VideoPesTimestamp {
            pes_index: index,
            elementary_start: segment.elementary_start,
            elementary_end: segment.elementary_end,
            pts_90khz: segment.pts_90khz,
            unwrapped_pts_90khz: segment.unwrapped_pts_90khz,
        }).collect(),
        access_units: ranges.iter().enumerate().map(|(au_index, range)| {
            let containing = demux.pes_segments.iter().enumerate().find(|(_, segment)|
                range.start as u64 >= segment.elementary_start && (range.start as u64) < segment.elementary_end);
            let anchor = containing.map(|(pes_index, segment)| {
                let first_au = ranges.iter().find(|candidate|
                    candidate.start as u64 >= segment.elementary_start && (candidate.start as u64) < segment.elementary_end);
                (pes_index, segment, first_au.map(|unit| unit.start) == Some(range.start))
            });
            VideoAccessUnitDiagnostic {
                access_unit_index: au_index,
                elementary_start: range.start as u64,
                elementary_end: range.end as u64,
                containing_pes_index: anchor.map(|v| v.0),
                containing_pes_pts_90khz: anchor.and_then(|v| v.1.pts_90khz),
                containing_pes_unwrapped_pts_90khz: anchor.and_then(|v| v.1.unwrapped_pts_90khz),
                is_pes_timestamp_anchor: anchor.map(|v| v.2).unwrap_or(false),
            }
        }).collect(),
        packets, frames,
    })
}
fn empty_item(item: &crate::DiscPlayItemReport, pid: Option<u16>, status: &str,
    detail: Option<String>, start: i64) -> VideoPlayItemDiagnostic {
    VideoPlayItemDiagnostic {
        play_item_index: item.index, clip_id: item.clip_id.clone(), video_pid: pid,
        mpls_in_time_45khz: item.in_time_45khz, mpls_out_time_45khz: item.out_time_45khz,
        status: status.to_owned(), detail, codec_name: None, frame_rate: None,
        frame_duration_90khz_subticks: None, whole_clip_video_packet_count: None,
        whole_clip_ts_packet_count: None, whole_clip_video_pes_count: None,
        whole_clip_decoded_frame_count: None, video_pes_timestamps: Vec::new(),
        video_access_units: Vec::new(),
        selected_video_packet_count: None, selected_timestamp_anchored_access_unit_count: None,
        selected_decoded_frame_count: None, first_frame_pts_90khz_subticks: None,
        last_frame_pts_90khz_subticks: None, first_frame_pts_provenance: None,
        last_frame_pts_provenance: None, last_frame_duration_90khz_subticks: None,
        segment_start_playlist_90khz_subticks: start, mlp_segment_duration_90khz_subticks: None,
        mlp_segment_start_playlist_90khz_subticks: None, mlp_segment_end_playlist_90khz_subticks: None,
        mlp_start_minus_mpls_start_90khz_subticks: None, first_frame_playlist_90khz_subticks: None,
        last_frame_end_playlist_90khz_subticks: None,
    }
}
fn select_range(units: &[TimedVideoUnit], input: i64, output: i64) -> Vec<TimedVideoUnit> {
    let mut selected = units.iter().filter_map(|unit| {
        let pts = unwrap_near(unit.pts_subticks, input);
        (pts >= input && pts < output).then_some(TimedVideoUnit {
            pts_subticks: pts, duration_subticks: unit.duration_subticks,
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
    let first_playlist = first.map(|f| start.saturating_add(f.pts_subticks.saturating_sub(input)));
    let last_end_playlist = last.filter(|f| f.duration_subticks > 0).map(|f|
        start.saturating_add(f.pts_subticks.saturating_sub(input)).saturating_add(f.duration_subticks));
    VideoPlayItemDiagnostic {
        play_item_index: item.index, clip_id: item.clip_id.clone(), video_pid: Some(pid),
        mpls_in_time_45khz: item.in_time_45khz, mpls_out_time_45khz: item.out_time_45khz,
        status: if frames.is_empty() { "no_pes_timestamp_anchors_in_playitem_range" } else { "pes_timestamp_anchors_only" }.to_owned(),
        detail: None, codec_name: probe.codec_name.clone(), frame_rate: probe.frame_rate.clone(),
        frame_duration_90khz_subticks: probe.frame_duration_subticks,
        whole_clip_video_packet_count: probe.whole_clip_packet_count,
        whole_clip_ts_packet_count: probe.ts_packet_count,
        whole_clip_video_pes_count: probe.pes_count,
        whole_clip_decoded_frame_count: probe.whole_clip_frame_count,
        video_pes_timestamps: probe.pes_timestamps.clone(),
        video_access_units: probe.access_units.clone(),
        selected_video_packet_count: Some(packets.len()),
        selected_timestamp_anchored_access_unit_count: Some(frames.len()),
        selected_decoded_frame_count: None,
        first_frame_pts_90khz_subticks: first.map(|f| f.pts_subticks),
        last_frame_pts_90khz_subticks: last.map(|f| f.pts_subticks),
        first_frame_pts_provenance: first.map(|f| f.pts_provenance.clone()),
        last_frame_pts_provenance: last.map(|f| f.pts_provenance.clone()),
        last_frame_duration_90khz_subticks: last.map(|f| f.duration_subticks),
        segment_start_playlist_90khz_subticks: start,
        mlp_segment_duration_90khz_subticks: None, mlp_segment_start_playlist_90khz_subticks: None,
        mlp_segment_end_playlist_90khz_subticks: None, mlp_start_minus_mpls_start_90khz_subticks: None,
        first_frame_playlist_90khz_subticks: first_playlist,
        last_frame_end_playlist_90khz_subticks: last_end_playlist,
    }
}
fn nearest_grid_error(offset: i64, duration: i64) -> Option<(i64, i64)> {
    if duration <= 0 { return None; }
    let remainder = offset.rem_euclid(duration);
    let error = if remainder > duration / 2 { remainder - duration } else { remainder };
    let index = (i128::from(offset) - i128::from(error)) / i128::from(duration);
    Some((error, i64::try_from(index).ok()?))
}
fn mlp_segment_duration(packet_count: Option<u64>, frame_duration: Option<i64>) -> Option<i64> {
    let (count, duration) = (packet_count?, frame_duration?);
    i64::try_from(i128::from(count).checked_mul(i128::from(duration))?).ok()
}

fn build_boundaries(items: &[VideoPlayItemDiagnostic]) -> Vec<VideoBoundaryDiagnostic> {
    let origin = items.iter().find_map(|item| item.first_frame_playlist_90khz_subticks);
    let grid_duration = items.iter().find_map(|item| item.frame_duration_90khz_subticks);
    items.windows(2).map(|pair| {
        let out = &pair[0]; let input = &pair[1];
        let delta = match (out.last_frame_end_playlist_90khz_subticks, input.first_frame_playlist_90khz_subticks) {
            (Some(end), Some(start)) => Some(start.saturating_sub(end)), _ => None,
        };
        let incoming_offset = input.first_frame_playlist_90khz_subticks
            .map(|first| first.saturating_sub(input.segment_start_playlist_90khz_subticks));
        let same_rate = out.frame_duration_90khz_subticks.is_some()
            && out.frame_duration_90khz_subticks == input.frame_duration_90khz_subticks
            && input.frame_duration_90khz_subticks == grid_duration;
        let grid = if same_rate {
            origin.zip(grid_duration).and_then(|(first, duration)|
                nearest_grid_error(input.segment_start_playlist_90khz_subticks.saturating_sub(first), duration))
        } else { None };
        let aligned = grid.map(|(error, _)| error.abs() <= GRID_TOLERANCE_SUBTICKS);
        VideoBoundaryDiagnostic {
            outgoing_play_item: out.play_item_index, incoming_play_item: input.play_item_index,
            outgoing_clip_id: out.clip_id.clone(), incoming_clip_id: input.clip_id.clone(),
            gap_overlap_90khz_subticks: delta,
            outgoing_last_frame_end_playlist_90khz_subticks: out.last_frame_end_playlist_90khz_subticks,
            incoming_first_frame_playlist_90khz_subticks: input.first_frame_playlist_90khz_subticks,
            incoming_first_frame_offset_from_segment_start_90khz_subticks: incoming_offset,
            boundary_falls_on_video_frame_grid: aligned,
            boundary_grid_error_90khz_subticks: grid.map(|v| v.0),
            boundary_grid_index: grid.map(|v| v.1),
            mlp_incoming_segment_start_playlist_90khz_subticks: input.mlp_segment_start_playlist_90khz_subticks,
            mlp_start_minus_mpls_boundary_90khz_subticks: input.mlp_start_minus_mpls_start_90khz_subticks,
            mlp_boundary_falls_on_video_frame_grid: input.mlp_segment_start_playlist_90khz_subticks
                .zip(grid_duration).filter(|_| same_rate)
                .and_then(|(start, duration)| nearest_grid_error(start, duration))
                .map(|(error, _)| error.abs() <= GRID_TOLERANCE_SUBTICKS),
            mlp_boundary_grid_error_90khz_subticks: input.mlp_segment_start_playlist_90khz_subticks
                .zip(grid_duration).filter(|_| same_rate)
                .and_then(|(start, duration)| nearest_grid_error(start, duration)).map(|v| v.0),
            frame_duration_90khz_subticks: if same_rate { grid_duration } else { None },
            status: if delta.is_some() && aligned.is_some() { "measured" } else { "incomplete_video_timing" }.to_owned(),
        }
    }).collect()
}

/// Probe failures are reported but do not abort audio reconstruction. Repeated clips are cached.
pub fn collect(items: &[crate::DiscPlayItemReport]) -> VideoTimingReport {
    let mut cache: HashMap<(String, u16, u8), std::result::Result<ClipVideoProbe, String>> = HashMap::new();
    let mut diagnostics = Vec::with_capacity(items.len());
    let mut playlist_start = 0i64;
    let mut mlp_start: Option<i64> = Some(0);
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
            let key = (item.stream_path.clone(), pid, coding_type);
            let result = cache.entry(key).or_insert_with(||
                probe_clip(Path::new(&item.stream_path), pid, coding_type).map_err(|error| format!("{error:#}"))
            ).clone();
            match result {
                Ok(probe) => diagnostic_for_item(item, pid, &probe, playlist_start),
                Err(error) => empty_item(item, Some(pid),
                    if error.contains("No such file") || error.contains("not found") { "video_source_unavailable" } else { "native_video_parse_failed" },
                    Some(error), playlist_start),
            }
        };
        let mut diagnostic = diagnostic;
        let mlp_duration = mlp_segment_duration(
            diagnostic.whole_clip_video_packet_count, diagnostic.frame_duration_90khz_subticks,
        );
        diagnostic.mlp_segment_duration_90khz_subticks = mlp_duration;
        diagnostic.mlp_segment_start_playlist_90khz_subticks = mlp_start;
        diagnostic.mlp_segment_end_playlist_90khz_subticks = mlp_start.zip(mlp_duration)
            .map(|(start, duration)| start.saturating_add(duration));
        diagnostic.mlp_start_minus_mpls_start_90khz_subticks = mlp_start
            .map(|start| start.saturating_sub(playlist_start));
        mlp_start = mlp_start.zip(mlp_duration)
            .map(|(start, duration)| start.saturating_add(duration));
        diagnostics.push(diagnostic);
        let duration = i128::from(item.out_time_45khz.saturating_sub(item.in_time_45khz)) * 2 * 1_568;
        playlist_start = playlist_start.saturating_add(i64::try_from(duration).unwrap_or(i64::MAX));
    }
    let boundaries = build_boundaries(&diagnostics);
    VideoTimingReport {
        note: "Native Rust TS/PES demux and codec access-unit boundary scan. whole_clip_video_packet_count reports PES count (not TS packets or decoded frames); whole_clip_decoded_frame_count reports parsed coded-picture access units. video_pes_timestamps contains every PES byte range and raw/unwrapped PTS; video_access_units contains every parsed coded-picture byte range and its containing PES mapping. A PES PTS anchors only the first AU beginning in that PES and is not an independently parsed picture timestamp; selected_timestamp_anchored_access_unit_count therefore counts PES-anchored pictures, while selected_decoded_frame_count remains unknown. Frame rate, picture duration, and frame-grid alignment remain unknown until codec picture-timing syntax is parsed. MPLS IN/OUT values are clip-local 45 kHz ticks; PTS values are in 1/1568 of a 90 kHz tick. Diagnostic only; audio selection is unchanged.".to_owned(),
        probe: "native Rust TS/PES demux + AVC/HEVC/MPEG-2 access-unit scanner".to_owned(),
        play_items: diagnostics, boundaries,
    }
}

pub fn write_boundaries_csv(report: &VideoTimingReport, path: &Path) -> Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writeln!(writer, "outgoing_play_item,incoming_play_item,outgoing_clip_id,incoming_clip_id,gap_overlap_90khz_subticks,outgoing_last_frame_end_playlist_90khz_subticks,incoming_first_frame_playlist_90khz_subticks,incoming_first_frame_offset_from_segment_start_90khz_subticks,boundary_falls_on_video_frame_grid,boundary_grid_error_90khz_subticks,boundary_grid_index,mlp_incoming_segment_start_playlist_90khz_subticks,mlp_start_minus_mpls_boundary_90khz_subticks,mlp_boundary_falls_on_video_frame_grid,mlp_boundary_grid_error_90khz_subticks,frame_duration_90khz_subticks,status")?;
    for b in &report.boundaries {
        writeln!(writer, "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            b.outgoing_play_item, b.incoming_play_item, b.outgoing_clip_id, b.incoming_clip_id,
            opt(b.gap_overlap_90khz_subticks), opt(b.outgoing_last_frame_end_playlist_90khz_subticks),
            opt(b.incoming_first_frame_playlist_90khz_subticks), opt(b.incoming_first_frame_offset_from_segment_start_90khz_subticks),
            opt(b.boundary_falls_on_video_frame_grid), opt(b.boundary_grid_error_90khz_subticks),
            opt(b.boundary_grid_index), opt(b.mlp_incoming_segment_start_playlist_90khz_subticks),
            opt(b.mlp_start_minus_mpls_boundary_90khz_subticks), opt(b.mlp_boundary_falls_on_video_frame_grid),
            opt(b.mlp_boundary_grid_error_90khz_subticks), opt(b.frame_duration_90khz_subticks), b.status)?;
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
    #[test]
    fn converts_23976_frame_period_to_exact_subticks() {
        assert_eq!(round_ratio(SUBTICKS_PER_SECOND * 1_001, 24_000), Some(5_885_880));
    }
    #[test]
    fn mlp_segment_duration_uses_full_clip_packet_count() {
        // 23.976 fps: 10,000 video packets correspond to 417.083333... seconds.
        let duration = mlp_segment_duration(Some(10_000), Some(5_885_880)).unwrap();
        assert_eq!(duration, 58_858_800_000);
        assert!((duration as f64 / (90_000.0 * 1_568.0) - 417.0833333333).abs() < 0.000001);
    }
    #[test]
    fn finds_signed_nearest_grid_error() {
        let period = 5_885_880i64;
        assert_eq!(nearest_grid_error(period * 10 + 100, period), Some((100, 10)));
        assert_eq!(nearest_grid_error(period * 10 - 100, period), Some((-100, 10)));
    }
    #[test]
    fn parses_video_pid_and_frame_counts() {
        let json: Value = serde_json::json!({
            "streams": [{"index":0,"id":"0x1011","codec_type":"video","codec_name":"h264",
                "r_frame_rate":"24000/1001","avg_frame_rate":"24000/1001","time_base":"1/90000",
                "nb_read_packets":"4","nb_read_frames":"4"}],
            "packets":[{"stream_index":0,"pts":9000,"duration":3754},{"stream_index":0,"pts":12754,"duration":3754}],
            "frames":[{"stream_index":0,"best_effort_timestamp":9000,"pkt_duration":3754},
                {"stream_index":0,"best_effort_timestamp":12754,"pkt_duration":3754}]
        });
        let probe = parse_probe_json(&json, 0x1011).unwrap();
        assert_eq!(probe.whole_clip_packet_count, Some(4));
        assert_eq!(probe.whole_clip_frame_count, Some(4));
        let input = 10_000 * 1_568;
        let selected = select_range(&probe.frames, input, 20_000 * 1_568);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].pts_subticks, 12_754 * 1_568);
    }
}
