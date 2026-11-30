//! Assemble a per-codec playlist candidate from selected frame byte ranges.
//!
//! The caller supplies one timeline array and its branch-selection plan. The
//! source elementary files are read from each timeline's source_path. This module
//! copies original frame bytes unchanged; it does not repair TrueHD restart headers.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs};

use crate::{PlayItemAudioTimeline, PlaylistFrameSelectionPlan};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssembledTrackReport {
    pub play_item_count: usize,
    pub selected_frame_count: usize,
    pub output_bytes: usize,
    /// First selected audio frame PTS minus the first PlayItem IN_TIME, in 1/1568th 90 kHz ticks.
    pub initial_offset_90khz_subticks: i64,
    pub per_play_item_frame_counts: Vec<usize>,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct AssembledTrack {
    pub bytes: Vec<u8>,
    pub report: AssembledTrackReport,
}

/// Copy selected original frame ranges in playlist order into one elementary stream.
///
/// Each timeline must refer to its original combined PID .es file, and its frame
/// byte ranges must identify only the requested codec (TrueHD AUs or AC-3 frames).
/// The same function is used for the TrueHD and AC-3 timeline arrays separately.
pub fn assemble_selected_track(
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<AssembledTrack> {
    ensure!(!timelines.is_empty(), "no PlayItem timelines supplied");
    ensure!(
        timelines.len() == plan.play_items.len(),
        "timeline count {} does not match plan count {}",
        timelines.len(),
        plan.play_items.len()
    );

    let first_selected_index = *plan.play_items[0].selected_frame_indices.first()
        .context("branch plan selected no first frame for the first PlayItem")?;
    let first_frame = timelines[0].frames.get(first_selected_index)
        .context("first selected frame index is out of range")?;
    let first_in_pts = i128::from(timelines[0].in_time_45khz) * 2
        * i128::from(crate::PTS_SUBTICKS_PER_TICK);
    let initial_offset_90khz_subticks = i64::try_from(
        i128::from(first_frame.pts_90khz_subticks) - first_in_pts
    ).context("initial audio/video offset exceeds signed 64-bit range")?;

    let mut output = Vec::new();
    let mut selected_frame_count = 0usize;
    let mut per_play_item_frame_counts = Vec::with_capacity(timelines.len());

    for (item_index, (timeline, selection)) in timelines.iter().zip(&plan.play_items).enumerate() {
        ensure!(
            timeline.clip_id == selection.clip_id && timeline.play_item_index == selection.play_item_index,
            "timeline/plan clip mismatch at PlayItem {}: {} != {}",
            item_index + 1,
            timeline.clip_id,
            selection.clip_id
        );
        let source_path = timeline.source_path.as_ref()
            .with_context(|| format!("PlayItem {} has no source_path", item_index + 1))?;
        let source = fs::read(source_path)
            .with_context(|| format!("reading source elementary payload {}", source_path.display()))?;

        let mut seen = HashSet::new();
        let mut previous_end = 0u64;
        let mut item_count = 0usize;
        for &frame_index in &selection.selected_frame_indices {
            ensure!(seen.insert(frame_index), "duplicate selected frame index in PlayItem {}", item_index + 1);
            let frame = timeline.frames.get(frame_index)
                .with_context(|| format!("selected frame {} is out of range for PlayItem {}", frame_index, item_index + 1))?;
            let start = frame.source_offset;
            let end = start.checked_add(frame.byte_len as u64)
                .context("source frame byte range overflow")?;
            ensure!(start >= previous_end, "selected frame byte ranges overlap or are out of order in PlayItem {}", item_index + 1);
            ensure!(end <= source.len() as u64, "selected frame exceeds source file for PlayItem {}", item_index + 1);
            output.extend_from_slice(&source[start as usize..end as usize]);
            previous_end = end;
            item_count += 1;
        }
        ensure!(item_count > 0, "branch plan selected no frames for PlayItem {}", item_index + 1);
        selected_frame_count += item_count;
        per_play_item_frame_counts.push(item_count);
    }

    ensure!(!output.is_empty(), "assembled elementary stream is empty");
    Ok(AssembledTrack {
        report: AssembledTrackReport {
            play_item_count: timelines.len(),
            selected_frame_count,
            output_bytes: output.len(),
            initial_offset_90khz_subticks,
            per_play_item_frame_counts,
            note: "frame bytes copied unchanged in playlist order; no TrueHD restart-header/lossless-check repair or player validation performed".to_string(),
        },
        bytes: output,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemFrameSelection};
    use tempfile::tempdir;

    #[test]
    fn assembles_selected_frame_ranges_in_playlist_order() {
        let dir = tempdir().unwrap();
        let a_path = dir.path().join("a.es");
        let b_path = dir.path().join("b.es");
        fs::write(&a_path, [0, 1, 2, 3, 4, 5]).unwrap();
        fs::write(&b_path, [6, 7, 8, 9, 10, 11]).unwrap();

        let timeline = |clip: &str, path: &std::path::Path| PlayItemAudioTimeline {
            clip_id: clip.to_string(),
            play_item_index: None,
            connection_condition: Some(5),
            source_path: Some(path.to_path_buf()),
            in_time_45khz: 0,
            out_time_45khz: 1,
            frames: vec![
                PlaylistAudioFrame { source_offset: 0, byte_len: 2, pts_90khz_subticks: 0, duration_90khz_subticks: 1 },
                PlaylistAudioFrame { source_offset: 2, byte_len: 2, pts_90khz_subticks: 1, duration_90khz_subticks: 1 },
                PlaylistAudioFrame { source_offset: 4, byte_len: 2, pts_90khz_subticks: 2, duration_90khz_subticks: 1 },
            ],
        };
        let timelines = vec![timeline("a", &a_path), timeline("b", &b_path)];
        let plan = PlaylistFrameSelectionPlan {
            play_items: vec![
                PlayItemFrameSelection { clip_id: "a".into(), play_item_index: None, selected_frame_indices: vec![0, 2], dropped_frame_indices: vec![1] },
                PlayItemFrameSelection { clip_id: "b".into(), play_item_index: None, selected_frame_indices: vec![1, 2], dropped_frame_indices: vec![0] },
            ],
            connections: Vec::new(),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        };
        let assembled = assemble_selected_track(&timelines, &plan).unwrap();
        assert_eq!(assembled.bytes, vec![0, 1, 4, 5, 8, 9, 10, 11]);
        assert_eq!(assembled.report.selected_frame_count, 4);
        assert_eq!(assembled.report.initial_offset_90khz_subticks, 0);
    }
}
