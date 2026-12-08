//! Compact per-PlayItem audio summaries and AV seam diagnostics.
//!
//! Audio times are mapped from clip-local PTS onto the cumulative MPLS playlist
//! timeline. Video picture timing uses direct per-picture PES PTS anchors and adjacent-picture PTS deltas; field-picture structures remain unsupported.

use serde::{Deserialize, Serialize};

use crate::{branch_plan::{PlayItemAudioTimeline, PlayItemFrameSelection, PlaylistFrameSelectionPlan}, playlist_build::BuiltPlayItemReport, video_timing::VideoTimingReport};

const SUBTICKS_PER_90KHZ_TICK: i128 = 1_568;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPlayItemSummary {
    pub codec: String,
    pub play_item_index: usize,
    pub clip_id: String,
    pub audio_pid: Option<u16>,
    pub mpls_in_time_45khz: u64,
    pub mpls_out_time_45khz: u64,
    /// Access units eligible after playlist-global MPLS interval trimming, before duplicate selection.
    pub playlist_eligible_access_unit_count: usize,
    /// Access units remaining after the selected duplicate-matching strategy.
    pub post_duplicate_access_unit_count: usize,
    /// Access units excluded by the selected duplicate-matching strategy.
    pub duplicate_removed_access_unit_count: usize,
    pub first_selected_au_pts_clip_90khz_subticks: Option<i64>,
    pub first_selected_au_start_playlist_90khz_subticks: Option<i64>,
    pub last_selected_au_pts_clip_90khz_subticks: Option<i64>,
    pub last_selected_au_end_playlist_90khz_subticks: Option<i64>,
    pub first_au_pts_clip_90khz_subticks: Option<i64>,
    pub first_au_duration_90khz_subticks: Option<i64>,
    pub first_au_start_playlist_90khz_subticks: Option<i64>,
    pub first_au_pts_provenance: Option<String>,
    pub last_au_pts_clip_90khz_subticks: Option<i64>,
    pub last_au_duration_90khz_subticks: Option<i64>,
    pub last_au_end_playlist_90khz_subticks: Option<i64>,
    pub last_au_pts_provenance: Option<String>,
    pub first_au_crosses_segment_start: Option<bool>,
    pub last_au_crosses_segment_end: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioBoundaryTrack {
    pub status: String,
    pub outgoing_last_au_start_playlist_90khz_subticks: Option<i64>,
    pub outgoing_last_au_duration_90khz_subticks: Option<i64>,
    pub outgoing_last_au_end_playlist_90khz_subticks: Option<i64>,
    pub incoming_first_au_start_playlist_90khz_subticks: Option<i64>,
    pub incoming_first_au_duration_90khz_subticks: Option<i64>,
    pub incoming_first_au_end_playlist_90khz_subticks: Option<i64>,
    /// Incoming AU start minus outgoing AU end: positive is a gap, negative an overlap.
    pub gap_overlap_90khz_subticks: Option<i64>,
    pub outgoing_au_end_minus_mpls_boundary_90khz_subticks: Option<i64>,
    pub incoming_au_start_minus_mpls_boundary_90khz_subticks: Option<i64>,
    pub outgoing_last_au_pts_provenance: Option<String>,
    pub incoming_first_au_pts_provenance: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvBoundaryDiagnostic {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub playlist_boundary_90khz_subticks: i64,
    pub video: serde_json::Value,
    pub truehd: AudioBoundaryTrack,
    pub ac3: Option<AudioBoundaryTrack>,
    pub audio_video_alignment: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvTimingReport {
    pub note: String,
    pub timebase: String,
    pub audio_play_items: Vec<AudioPlayItemSummary>,
    pub boundaries: Vec<AvBoundaryDiagnostic>,
}

fn access_unit_counts(timeline_count: usize, selection: Option<&PlayItemFrameSelection>) -> (usize, usize, usize) {
    let duplicate_removed = selection.map_or(0, |plan| plan.dropped_frame_indices.len());
    let post_duplicate = timeline_count.saturating_sub(duplicate_removed);
    (timeline_count, post_duplicate, duplicate_removed)
}

fn playlist_pts(pts: i64, in_time_45khz: u64, segment_start: i64) -> Option<i64> {
    let in_subticks = i128::from(in_time_45khz) * 2 * SUBTICKS_PER_90KHZ_TICK;
    i64::try_from(i128::from(segment_start) + i128::from(pts) - in_subticks).ok()
}

fn summarize_audio(codec: &str, timelines: &[PlayItemAudioTimeline], plan: &PlaylistFrameSelectionPlan,
    items: &[BuiltPlayItemReport], video: &VideoTimingReport) -> Vec<AudioPlayItemSummary> {
    timelines.iter().enumerate().map(|(i, timeline)| {
        let selection = plan.play_items.get(i);
        let selected = selection.map(|p| p.selected_frame_indices.as_slice()).unwrap_or(&[]);
        let first = timeline.frame_at(0);
        let last = timeline.frame_at(timeline.frame_count.saturating_sub(1));
        let first_selected = selected.first().and_then(|index| timeline.frame_at(*index));
        let last_selected = selected.last().and_then(|index| timeline.frame_at(*index));
        let segment_start = video.play_items.get(i).map(|v| v.segment_start_playlist_90khz_subticks).unwrap_or(0);
        let in_pts = i128::from(timeline.in_time_45khz) * 2 * SUBTICKS_PER_90KHZ_TICK;
        let out_pts = i128::from(timeline.out_time_45khz) * 2 * SUBTICKS_PER_90KHZ_TICK;
        let (playlist_eligible_count, post_duplicate_count, duplicate_removed_count) =
            access_unit_counts(timeline.frame_count, selection);
        AudioPlayItemSummary {
            codec: codec.to_owned(),
            play_item_index: timeline.play_item_index.unwrap_or(i + 1),
            clip_id: timeline.clip_id.clone(),
            audio_pid: items.get(i).map(|item| item.pid),
            mpls_in_time_45khz: timeline.in_time_45khz,
            mpls_out_time_45khz: timeline.out_time_45khz,
            playlist_eligible_access_unit_count: playlist_eligible_count,
            post_duplicate_access_unit_count: post_duplicate_count,
            duplicate_removed_access_unit_count: duplicate_removed_count,
            first_selected_au_pts_clip_90khz_subticks: first_selected.map(|f| f.pts_90khz_subticks),
            first_selected_au_start_playlist_90khz_subticks: first_selected.and_then(|f| playlist_pts(f.pts_90khz_subticks, timeline.in_time_45khz, segment_start)),
            last_selected_au_pts_clip_90khz_subticks: last_selected.map(|f| f.pts_90khz_subticks),
            last_selected_au_end_playlist_90khz_subticks: last_selected.and_then(|f| playlist_pts(f.pts_90khz_subticks, timeline.in_time_45khz, segment_start))
                .and_then(|start| last_selected.and_then(|f| start.checked_add(f.duration_90khz_subticks))),
            first_au_pts_clip_90khz_subticks: first.map(|f| f.pts_90khz_subticks),
            first_au_duration_90khz_subticks: first.map(|f| f.duration_90khz_subticks),
            first_au_start_playlist_90khz_subticks: first.and_then(|f| playlist_pts(f.pts_90khz_subticks, timeline.in_time_45khz, segment_start)),
            first_au_pts_provenance: first.and_then(|f| f.pts_provenance.clone()),
            last_au_pts_clip_90khz_subticks: last.map(|f| f.pts_90khz_subticks),
            last_au_duration_90khz_subticks: last.map(|f| f.duration_90khz_subticks),
            last_au_end_playlist_90khz_subticks: last.and_then(|f| playlist_pts(f.pts_90khz_subticks, timeline.in_time_45khz, segment_start))
                .and_then(|start| last.and_then(|f| start.checked_add(f.duration_90khz_subticks))),
            last_au_pts_provenance: last.and_then(|f| f.pts_provenance.clone()),
            first_au_crosses_segment_start: first.map(|f| i128::from(f.pts_90khz_subticks) < in_pts
                && i128::from(f.pts_90khz_subticks) + i128::from(f.duration_90khz_subticks) > in_pts),
            last_au_crosses_segment_end: last.map(|f| i128::from(f.pts_90khz_subticks) < out_pts
                && i128::from(f.pts_90khz_subticks) + i128::from(f.duration_90khz_subticks) > out_pts),
        }
    }).collect()
}

fn boundary_track(timelines: &[PlayItemAudioTimeline], plan: &PlaylistFrameSelectionPlan,
    outgoing_index: usize, incoming_index: usize, outgoing_start: i64, incoming_start: i64) -> AudioBoundaryTrack {
    let outgoing = timelines.get(outgoing_index).and_then(|t| {
        let selection = plan.play_items.get(outgoing_index)?;
        let index = *selection.selected_frame_indices.last()?;
        t.frame_at(index).map(|f| (t, f))
    });
    let incoming = timelines.get(incoming_index).and_then(|t| {
        let selection = plan.play_items.get(incoming_index)?;
        let index = *selection.selected_frame_indices.first()?;
        t.frame_at(index).map(|f| (t, f))
    });
    let out_start = outgoing.and_then(|(t,f)| playlist_pts(f.pts_90khz_subticks, t.in_time_45khz, outgoing_start));
    let out_end = out_start.zip(outgoing.map(|(_,f)| f.duration_90khz_subticks)).and_then(|(s,d)| s.checked_add(d));
    let in_start = incoming.and_then(|(t,f)| playlist_pts(f.pts_90khz_subticks, t.in_time_45khz, incoming_start));
    let in_end = in_start.zip(incoming.map(|(_,f)| f.duration_90khz_subticks)).and_then(|(s,d)| s.checked_add(d));
    let delta = in_start.zip(out_end).map(|(s,e)| s.saturating_sub(e));
    let status = match delta { Some(0) => "continuous", Some(v) if v > 0 => "gap", Some(_) => "overlap", None => "indeterminate" }.to_owned();
    AudioBoundaryTrack {
        status,
        outgoing_last_au_start_playlist_90khz_subticks: out_start,
        outgoing_last_au_duration_90khz_subticks: outgoing.map(|(_,f)| f.duration_90khz_subticks),
        outgoing_last_au_end_playlist_90khz_subticks: out_end,
        incoming_first_au_start_playlist_90khz_subticks: in_start,
        incoming_first_au_duration_90khz_subticks: incoming.map(|(_,f)| f.duration_90khz_subticks),
        incoming_first_au_end_playlist_90khz_subticks: in_end,
        gap_overlap_90khz_subticks: delta,
        outgoing_au_end_minus_mpls_boundary_90khz_subticks: out_end.map(|v| v.saturating_sub(incoming_start)),
        incoming_au_start_minus_mpls_boundary_90khz_subticks: in_start.map(|v| v.saturating_sub(incoming_start)),
        outgoing_last_au_pts_provenance: outgoing.and_then(|(_,f)| f.pts_provenance.clone()),
        incoming_first_au_pts_provenance: incoming.and_then(|(_,f)| f.pts_provenance.clone()),
    }
}

pub fn build(video: &VideoTimingReport, items: &[BuiltPlayItemReport],
    truehd: &[PlayItemAudioTimeline], truehd_plan: &PlaylistFrameSelectionPlan,
    ac3: Option<&[PlayItemAudioTimeline]>, ac3_plan: Option<&PlaylistFrameSelectionPlan>) -> AvTimingReport {
    let truehd_summaries = summarize_audio("TrueHD", truehd, truehd_plan, items, video);
    let ac3_summaries = ac3.zip(ac3_plan).map(|(t,p)| summarize_audio("AC-3", t, p, items, video)).unwrap_or_default();
    let mut summaries = truehd_summaries;
    summaries.extend(ac3_summaries);
    let boundaries = video.play_items.windows(2).enumerate().map(|(i,pair)| {
        let out = &pair[0]; let inc = &pair[1];
        let boundary = inc.segment_start_playlist_90khz_subticks;
        let thd = boundary_track(truehd, truehd_plan, i, i+1,
            out.segment_start_playlist_90khz_subticks, inc.segment_start_playlist_90khz_subticks);
        let ac3_track = ac3.zip(ac3_plan).map(|(t,p)| boundary_track(t,p,i,i+1,
            out.segment_start_playlist_90khz_subticks, inc.segment_start_playlist_90khz_subticks));
        let video_measurable = out.picture_timing_complete && inc.picture_timing_complete
            && out.last_picture_end_playlist_90khz_subticks.is_some()
            && inc.first_picture_start_playlist_90khz_subticks.is_some();
        let truehd_av_edges_available = thd.outgoing_last_au_end_playlist_90khz_subticks.is_some()
            && thd.incoming_first_au_start_playlist_90khz_subticks.is_some();
        let ac3_av_edges_available = ac3_track.as_ref().map(|track|
            track.outgoing_last_au_end_playlist_90khz_subticks.is_some()
                && track.incoming_first_au_start_playlist_90khz_subticks.is_some()).unwrap_or(true);
        let av_alignment_status = if !video_measurable { "indeterminate_video_picture_timing_incomplete" }
            else if truehd_av_edges_available && ac3_av_edges_available { "measured_offsets" }
            else { "partial_audio_edge_data" };
        let outgoing_segment_end = i64::try_from(
            i128::from(out.mpls_out_time_45khz.saturating_sub(out.mpls_in_time_45khz))
                * 2 * SUBTICKS_PER_90KHZ_TICK
        ).ok().map(|duration| out.segment_start_playlist_90khz_subticks.saturating_add(duration));
        let natural_picture_interval_gap_overlap = out.last_picture_natural_end_playlist_90khz_subticks
            .zip(inc.first_picture_start_playlist_90khz_subticks)
            .map(|(natural_end, incoming_start)| incoming_start.saturating_sub(natural_end));
        let playlist_boundary_gap = outgoing_segment_end
            .zip(inc.first_picture_start_playlist_90khz_subticks)
            .map(|(segment_end, incoming_start)| incoming_start.saturating_sub(segment_end));
        let video_value = serde_json::json!({
            "status": if video_measurable { "measurable" } else { "indeterminate_picture_pts_or_picture_structure_incomplete" },
            "continuity": if video_measurable {
                out.last_picture_end_playlist_90khz_subticks.zip(inc.first_picture_start_playlist_90khz_subticks)
                    .map(|(end,start)| if start == end { "continuous" } else if start > end { "gap" } else { "overlap" })
            } else { None },
            "natural_picture_interval_gap_overlap_90khz_subticks": natural_picture_interval_gap_overlap,
            "playlist_boundary_gap_90khz_subticks": playlist_boundary_gap,
            "outgoing_last_picture_natural_end_playlist_90khz_subticks": out.last_picture_natural_end_playlist_90khz_subticks,
            "outgoing_last_picture_effective_duration_90khz_subticks": out.last_picture_effective_duration_90khz_subticks,
            "outgoing_last_picture_effective_end_provenance": out.last_picture_effective_end_provenance,
            "outgoing_last_picture_pts_clip_90khz_subticks": out.last_picture_pts_clip_90khz_subticks,
            "incoming_first_picture_pts_clip_90khz_subticks": inc.first_picture_pts_clip_90khz_subticks,
            "outgoing_last_pes_pts_anchor_clip_90khz_subticks": out.last_picture_pts_clip_90khz_subticks,
            "incoming_first_pes_pts_anchor_clip_90khz_subticks": inc.first_picture_pts_clip_90khz_subticks,
            "outgoing_picture_timing_complete": out.picture_timing_complete,
            "incoming_picture_timing_complete": inc.picture_timing_complete,
            "outgoing_picture_timing_status": out.picture_timing_status,
            "incoming_picture_timing_status": inc.picture_timing_status,
            "outgoing_frame_rate": out.frame_rate,
            "incoming_frame_rate": inc.frame_rate,
            "outgoing_median_picture_interval_90khz_subticks": out.median_picture_interval_90khz_subticks,
            "incoming_median_picture_interval_90khz_subticks": inc.median_picture_interval_90khz_subticks,
            "outgoing_picture_duration_provenance": out.frame_timing_provenance,
            "incoming_picture_duration_provenance": inc.frame_timing_provenance,
            "outgoing_last_picture_end_playlist_90khz_subticks": out.last_picture_end_playlist_90khz_subticks,
            "incoming_first_picture_start_playlist_90khz_subticks": inc.first_picture_start_playlist_90khz_subticks,
            "picture_pts_and_adjacent_duration_available": video_measurable
        });
        let av_value = serde_json::json!({
            "status": av_alignment_status,
            "truehd_edge_offsets_available": truehd_av_edges_available,
            "ac3_edge_offsets_available": ac3_av_edges_available,
            "interpretation": "Audio AU edges are compared with the effective selected video picture edges. The outgoing final-picture edge uses its inferred natural duration when stable source cadence is established, clipped at MPLS OUT; otherwise the selected interval endpoint is used when available. A non-zero offset is not automatically an error because audio AU durations and picture durations differ.",
            "truehd_outgoing_au_end_minus_video_outgoing_picture_end_90khz_subticks":
                thd.outgoing_last_au_end_playlist_90khz_subticks.zip(out.last_picture_end_playlist_90khz_subticks)
                    .map(|(audio,video)| audio.saturating_sub(video)),
            "truehd_incoming_au_start_minus_video_incoming_picture_start_90khz_subticks":
                thd.incoming_first_au_start_playlist_90khz_subticks.zip(inc.first_picture_start_playlist_90khz_subticks)
                    .map(|(audio,video)| audio.saturating_sub(video)),
            "ac3_outgoing_au_end_minus_video_outgoing_picture_end_90khz_subticks":
                ac3_track.as_ref().and_then(|v| v.outgoing_last_au_end_playlist_90khz_subticks)
                    .zip(out.last_picture_end_playlist_90khz_subticks).map(|(audio,video)| audio.saturating_sub(video)),
            "ac3_incoming_au_start_minus_video_incoming_picture_start_90khz_subticks":
                ac3_track.as_ref().and_then(|v| v.incoming_first_au_start_playlist_90khz_subticks)
                    .zip(inc.first_picture_start_playlist_90khz_subticks).map(|(audio,video)| audio.saturating_sub(video))
        });
        AvBoundaryDiagnostic {
            outgoing_play_item: out.play_item_index, incoming_play_item: inc.play_item_index,
            outgoing_clip_id: out.clip_id.clone(), incoming_clip_id: inc.clip_id.clone(),
            playlist_boundary_90khz_subticks: boundary,
            video: video_value, truehd: thd, ac3: ac3_track, audio_video_alignment: av_value,
        }
    }).collect();
    AvTimingReport {
        note: "Compact per-PlayItem audio edge summaries and one record per adjacent PlayItem boundary. Audio PTS values are mapped from clip-local timestamps onto the cumulative MPLS playlist timeline. Video picture PTS is taken from a PES PTS only when that PES anchors a single coded picture; picture duration is derived from the next picture PTS in presentation order. Video boundary verdicts remain indeterminate if picture structure is unconfirmed, a picture lacks an individual timestamp, or PTS values are duplicated/non-increasing. Audio AU edge offsets are measured relative to actual video picture edges when available; non-zero offsets are not automatically errors because AU and picture durations differ.".to_owned(),
        timebase: "1/1568 of a 90 kHz tick (audio/video playlist times); MPLS IN/OUT in 45 kHz ticks".to_owned(),
        audio_play_items: summaries, boundaries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_clip_pts_to_cumulative_playlist_time() {
        assert_eq!(playlist_pts(250 * 1_568, 100, 10_000 * 1_568), Some(10_050 * 1_568));
    }

    #[test]
    fn audio_timing_counts_separate_playlist_eligibility_from_duplicate_removal() {
        let selection = PlayItemFrameSelection {
            clip_id: "00001".to_owned(),
            play_item_index: Some(1),
            selected_frame_indices: (0..8).collect(),
            dropped_frame_indices: vec![8, 9],
        };
        let (eligible, post_duplicate, removed) = access_unit_counts(10, Some(&selection));
        assert_eq!((eligible, post_duplicate, removed), (10, 8, 2));
        assert_eq!(eligible, post_duplicate + removed);
    }

    #[test]
    fn audio_timing_counts_all_playlist_eligible_units_when_no_selection_is_available() {
        assert_eq!(access_unit_counts(10, None), (10, 10, 0));
    }
}
