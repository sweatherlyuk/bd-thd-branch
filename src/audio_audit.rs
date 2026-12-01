//! Change-only audit of source audio frames and playlist outputs.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use crate::{PlayItemAudioTimeline, PlaylistFrameSelectionPlan};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAuditChange {
    pub codec: String,
    pub output_track: String,
    pub play_item: usize,
    pub clip_id: String,
    pub source_frame_index: usize,
    pub source_offset: u64,
    pub source_byte_len: usize,
    pub source_pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: Option<i64>,
    pub disposition: String,
    pub output_frame_index: Option<usize>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAuditReport {
    pub format_version: u32,
    pub policy: String,
    pub audio_layout: String,
    pub truehd_source_frames: usize,
    pub ac3_source_frames: usize,
    pub truehd_output_frames: usize,
    pub ac3_output_frames: usize,
    pub interleaved_output_frames: usize,
    pub truehd_initial_offset_90khz_subticks: i64,
    pub ac3_initial_offset_90khz_subticks: Option<i64>,
    pub interleaved_initial_offset_90khz_subticks: Option<i64>,
    pub changes: Vec<AudioAuditChange>,
    pub note: String,
}

#[derive(Debug, Clone, Copy)]
pub struct AuditSourceFrame {
    pub offset: u64,
    pub byte_len: usize,
    pub pts: Option<i64>,
    pub duration: Option<i64>,
}

fn collect_changes(
    codec: &str,
    output_track: &str,
    source: &[Vec<AuditSourceFrame>],
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
    _output_indices: &HashMap<(usize, usize), usize>,
) -> Vec<AudioAuditChange> {
    let mut changes = Vec::new();
    for (item_idx, source_frames) in source.iter().enumerate() {
        let timeline = &timelines[item_idx];
        let selection = &plan.play_items[item_idx];
        let timeline_by_offset: HashMap<u64, usize> = timeline.frames.iter().enumerate()
            .map(|(idx, frame)| (frame.source_offset, idx)).collect();
        let selected: HashSet<usize> = selection.selected_frame_indices.iter().copied().collect();
        for (source_idx, frame) in source_frames.iter().enumerate() {
            let (disposition, reason, output_frame_index) =
                if let Some(&timeline_idx) = timeline_by_offset.get(&frame.offset) {
                    if selected.contains(&timeline_idx) {
                        continue;
                    }
                    ("dropped".to_string(),
                     "excluded by the playlist branch-selection plan".to_string(), None)
                } else {
                    ("trimmed".to_string(),
                     "outside the retained PlayItem IN/OUT boundary window".to_string(), None)
                };
            changes.push(AudioAuditChange {
                codec: codec.to_string(), output_track: output_track.to_string(),
                play_item: item_idx + 1, clip_id: timeline.clip_id.clone(),
                source_frame_index: source_idx, source_offset: frame.offset, source_byte_len: frame.byte_len,
                source_pts_90khz_subticks: frame.pts,
                duration_90khz_subticks: frame.duration,
                disposition, output_frame_index, reason,
            });
        }
    }
    // Selected frames are intentionally omitted: this is a change-only report.
    changes
}

fn selected_output_count(plan: &PlaylistFrameSelectionPlan) -> usize {
    plan.play_items.iter().map(|p| p.selected_frame_indices.len()).sum()
}

fn interleaved_indices(
    truehd: &[PlayItemAudioTimeline], truehd_plan: &PlaylistFrameSelectionPlan,
    ac3: &[PlayItemAudioTimeline], ac3_plan: &PlaylistFrameSelectionPlan,
) -> (HashMap<(usize, usize), usize>, HashMap<(usize, usize), usize>) {
    let mut ordered: Vec<(i64, u8, usize, usize)> = Vec::new();
    for (item, (timeline, selection)) in truehd.iter().zip(&truehd_plan.play_items).enumerate() {
        for &idx in &selection.selected_frame_indices {
            ordered.push((timeline.frames[idx].pts_90khz_subticks, 0, item, idx));
        }
    }
    for (item, (timeline, selection)) in ac3.iter().zip(&ac3_plan.play_items).enumerate() {
        for &idx in &selection.selected_frame_indices {
            ordered.push((timeline.frames[idx].pts_90khz_subticks, 1, item, idx));
        }
    }
    ordered.sort_unstable();
    let mut thd = HashMap::new();
    let mut ac = HashMap::new();
    for (out_idx, (_, codec, item, frame_idx)) in ordered.into_iter().enumerate() {
        if codec == 0 { thd.insert((item, frame_idx), out_idx); }
        else { ac.insert((item, frame_idx), out_idx); }
    }
    (thd, ac)
}

pub fn build_audio_audit(
    layout: &str,
    truehd_source: &[Vec<AuditSourceFrame>],
    ac3_source: &[Vec<AuditSourceFrame>],
    truehd_timelines: &[PlayItemAudioTimeline],
    truehd_plan: &PlaylistFrameSelectionPlan,
    ac3_timelines: Option<&[PlayItemAudioTimeline]>,
    ac3_plan: Option<&PlaylistFrameSelectionPlan>,
    truehd_offset: i64,
    ac3_offset: Option<i64>,
    interleaved_offset: Option<i64>,
) -> AudioAuditReport {
    let mut changes = Vec::new();
    let thd_track = if layout == "interleaved" { "playlist.interleaved.thd" } else { "playlist.thd" };
    let (thd_indices, ac3_indices) = match (ac3_timelines, ac3_plan) {
        (Some(ac3_t), Some(ac3_p)) if layout != "separate" => interleaved_indices(truehd_timelines, truehd_plan, ac3_t, ac3_p),
        _ => (HashMap::new(), HashMap::new()),
    };
    changes.extend(collect_changes("TrueHD", thd_track, truehd_source, truehd_timelines, truehd_plan, &thd_indices));
    if let (Some(source), Some(timelines), Some(plan)) = (Some(ac3_source), ac3_timelines, ac3_plan) {
        let track = if layout == "interleaved" { "playlist.interleaved.thd" } else { "playlist.ac3" };
        changes.extend(collect_changes("AC3", track, source, timelines, plan, &ac3_indices));
    }
    if layout == "both" {
        let mut interleaved_changes = collect_changes("TrueHD", "playlist.interleaved.thd", truehd_source, truehd_timelines, truehd_plan, &thd_indices);
        if let (Some(timelines), Some(plan)) = (ac3_timelines, ac3_plan) {
            interleaved_changes.extend(collect_changes("AC3", "playlist.interleaved.thd", ac3_source, timelines, plan, &ac3_indices));
        }
        changes.extend(interleaved_changes);
    }
    changes.sort_by_key(|c| (c.play_item, c.codec.clone(), c.source_frame_index));
    AudioAuditReport {
        format_version: 1, policy: "changes-only".into(), audio_layout: layout.into(),
        truehd_source_frames: truehd_source.iter().map(Vec::len).sum(),
        ac3_source_frames: ac3_source.iter().map(Vec::len).sum(),
        truehd_output_frames: selected_output_count(truehd_plan),
        ac3_output_frames: ac3_plan.map(selected_output_count).unwrap_or(0),
        interleaved_output_frames: if layout == "interleaved" || layout == "both" {
            selected_output_count(truehd_plan) + ac3_plan.map(selected_output_count).unwrap_or(0)
        } else { 0 },
        truehd_initial_offset_90khz_subticks: truehd_offset,
        ac3_initial_offset_90khz_subticks: ac3_offset,
        interleaved_initial_offset_90khz_subticks: interleaved_offset,
        changes,
        note: "Only source frames omitted by PlayItem boundary trimming or branch selection are listed. Selected compressed frame bytes are copied unchanged. Raw elementary streams do not carry per-frame PTS; initial offsets are reported separately. MKV v2 external timecode sidecars are generated from reconstructed playlist frame timestamps; compressed payload bytes are not rewritten.".into(),
    }
}

pub fn write_changes_csv(report: &AudioAuditReport, path: &std::path::Path) -> anyhow::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    writeln!(file, "codec,output_track,play_item,clip_id,source_frame_index,source_offset,source_byte_len,source_pts_90khz_subticks,duration_90khz_subticks,disposition,output_frame_index,reason")?;
    for c in &report.changes {
        let fields = [
            c.codec.clone(), c.output_track.clone(), c.play_item.to_string(), c.clip_id.clone(),
            c.source_frame_index.to_string(), c.source_offset.to_string(), c.source_byte_len.to_string(),
            c.source_pts_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
            c.duration_90khz_subticks.map(|v| v.to_string()).unwrap_or_default(),
            c.disposition.clone(), c.output_frame_index.map(|v| v.to_string()).unwrap_or_default(),
            c.reason.clone(),
        ];
        let escaped = fields.iter().map(|v| format!("\"{}\"", v.replace('"', "\"\""))).collect::<Vec<_>>().join(",");
        writeln!(file, "{escaped}")?;
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlayItemFrameSelection, PlaylistAudioFrame};

    #[test]
    fn reports_only_trimmed_and_branch_dropped_source_frames() {
        let timeline = PlayItemAudioTimeline {
            clip_id: "00001".into(), play_item_index: Some(1), connection_condition: Some(5),
            source_path: None, in_time_45khz: 0, out_time_45khz: 100,
            frames: vec![
                PlaylistAudioFrame { source_offset: 10, byte_len: 4, pts_90khz_subticks: 100, duration_90khz_subticks: 10 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
                PlaylistAudioFrame { source_offset: 20, byte_len: 4, pts_90khz_subticks: 110, duration_90khz_subticks: 10 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
            ],
        };
        let plan = PlaylistFrameSelectionPlan {
            play_items: vec![PlayItemFrameSelection { clip_id: "00001".into(), play_item_index: Some(1),
                selected_frame_indices: vec![0], dropped_frame_indices: vec![1] }],
            connections: vec![], total_excess_before_90khz_subticks: 0, total_excess_after_90khz_subticks: 0,
        };
        let source = vec![vec![
            AuditSourceFrame { offset: 10, byte_len: 4, pts: Some(100), duration: Some(10) },
            AuditSourceFrame { offset: 20, byte_len: 4, pts: Some(110), duration: Some(10) },
            AuditSourceFrame { offset: 30, byte_len: 4, pts: Some(120), duration: Some(10) },
        ]];
        let report = build_audio_audit("separate", &source, &[], &[timeline], &plan, None, None, 0, None, None);
        assert_eq!(report.changes.len(), 2);
        assert_eq!(report.changes[0].disposition, "dropped");
        assert_eq!(report.changes[0].source_frame_index, 1);
        assert_eq!(report.changes[1].disposition, "trimmed");
        assert_eq!(report.changes[1].source_frame_index, 2);
    }
}
