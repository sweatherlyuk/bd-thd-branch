//! Matroska v2 external timestamp sidecars for selected playlist output frames.
use anyhow::{ensure, Context, Result};
use std::{fs::File, io::{BufWriter, Write}, path::Path};
use crate::{PlayItemAudioTimeline, PlaylistFrameSelectionPlan, PTS_SUBTICKS_PER_TICK};

const SUBTICKS_PER_MS: i64 = 90 * PTS_SUBTICKS_PER_TICK as i64;

#[derive(Debug, Clone, Copy)]
pub struct SelectedTimestamp {
    pub play_item: usize,
    pub frame_index: usize,
    pub codec_order: u8,
    pub source_offset: u64,
    pub pts_playlist_subticks: i64,
}

pub(crate) fn playlist_pts(timelines: &[PlayItemAudioTimeline], item_index: usize, frame_index: usize) -> Result<i64> {
    let timeline = timelines.get(item_index).context("timeline PlayItem index out of range")?;
    let frame = timeline.frames.get(frame_index).context("selected frame index out of range")?;
    let in_pts = i128::from(timeline.in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
    let mut base = 0i128;
    for previous in timelines.iter().take(item_index) {
        ensure!(previous.out_time_45khz > previous.in_time_45khz, "invalid playlist PlayItem duration");
        base += i128::from(previous.out_time_45khz - previous.in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
    }
    let value = base + i128::from(frame.pts_90khz_subticks) - in_pts;
    i64::try_from(value).context("playlist mapped PTS exceeds signed 64-bit range")
}

pub fn selected_timestamps(timelines: &[PlayItemAudioTimeline], plan: &PlaylistFrameSelectionPlan) -> Result<Vec<SelectedTimestamp>> {
    ensure!(timelines.len() == plan.play_items.len(), "timeline/selection counts differ");
    let mut result = Vec::new();
    for (item_index, (timeline, selection)) in timelines.iter().zip(&plan.play_items).enumerate() {
        ensure!(timeline.clip_id == selection.clip_id, "timeline and plan PlayItem mismatch");
        for &frame_index in &selection.selected_frame_indices {
            result.push(SelectedTimestamp { play_item: item_index, frame_index, codec_order: 0,
                source_offset: timelines[item_index].frames[frame_index].source_offset,
                pts_playlist_subticks: playlist_pts(timelines, item_index, frame_index)? });
        }
    }
    ensure!(result.windows(2).all(|w| w[0].pts_playlist_subticks <= w[1].pts_playlist_subticks),
        "selected output timestamps are not monotonic in playlist order");
    Ok(result)
}

pub fn interleaved_timestamps(
    truehd: &[PlayItemAudioTimeline], truehd_plan: &PlaylistFrameSelectionPlan,
    ac3: &[PlayItemAudioTimeline], ac3_plan: &PlaylistFrameSelectionPlan,
) -> Result<Vec<SelectedTimestamp>> {
    ensure!(truehd.len() == ac3.len(), "TrueHD and AC-3 PlayItem counts differ");
    ensure!(truehd_plan.play_items.len() == truehd.len() && ac3_plan.play_items.len() == ac3.len(),
        "timeline/selection counts differ");
    let mut all = Vec::new();
    for (item, selection) in truehd_plan.play_items.iter().enumerate() {
        for &frame_index in &selection.selected_frame_indices {
            all.push(SelectedTimestamp { play_item: item, frame_index, codec_order: 0,
                source_offset: truehd[item].frames[frame_index].source_offset,
                pts_playlist_subticks: playlist_pts(truehd, item, frame_index)? });
        }
    }
    for (item, selection) in ac3_plan.play_items.iter().enumerate() {
        for &frame_index in &selection.selected_frame_indices {
            all.push(SelectedTimestamp { play_item: item, frame_index, codec_order: 1,
                source_offset: ac3[item].frames[frame_index].source_offset,
                pts_playlist_subticks: playlist_pts(ac3, item, frame_index)? });
        }
    }
    all.sort_by_key(|t| (t.pts_playlist_subticks, t.play_item, t.source_offset, t.codec_order));
    Ok(all)
}

pub fn write_mkv_v2_timecodes(timestamps: &[SelectedTimestamp], path: &Path) -> Result<()> {
    ensure!(!timestamps.is_empty(), "cannot write timestamp sidecar for empty output");
    let first = timestamps[0].pts_playlist_subticks;
    let mut ms_values = Vec::with_capacity(timestamps.len());
    for entry in timestamps {
        let relative = i128::from(entry.pts_playlist_subticks) - i128::from(first);
        let rounded = (relative + i128::from(SUBTICKS_PER_MS / 2)) / i128::from(SUBTICKS_PER_MS);
        ms_values.push(i64::try_from(rounded).context("timestamp exceeds signed 64-bit millisecond range")?);
    }
    ensure!(ms_values.windows(2).all(|w| w[0] <= w[1]), "rounded MKV v2 timecodes are not sorted");
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "# timestamp format v2")?;
    for value in ms_values { writeln!(writer, "{value}")?; }
    writer.flush().with_context(|| format!("flushing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemFrameSelection};
    use tempfile::tempdir;

    fn timeline(item: usize, in_45k: u64, out_45k: u64, pts: [i64; 2]) -> PlayItemAudioTimeline {
        PlayItemAudioTimeline { clip_id: format!("clip{item}"), play_item_index: Some(item), connection_condition: Some(5),
            source_path: None, in_time_45khz: in_45k, out_time_45khz: out_45k,
            frames: pts.into_iter().enumerate().map(|(idx, p)| PlaylistAudioFrame { source_offset: idx as u64 * 4, byte_len: 4,
                pts_90khz_subticks: p, duration_90khz_subticks: 100,
                containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
                pts_provenance: None, pts_anchor_pes_index: None,
                pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
                pts_anchor_frame_delta: None }).collect() }
    }
    fn plan_items(items: Vec<PlayItemFrameSelection>) -> PlaylistFrameSelectionPlan {
        PlaylistFrameSelectionPlan { play_items: items, connections: vec![], total_excess_before_90khz_subticks: 0, total_excess_after_90khz_subticks: 0 }
    }

    #[test]
    fn writes_mkv_v2_header_and_normalizes_first_timestamp() {
        let timelines = vec![timeline(1, 100, 200, [100 * 2 * 1568, 100 * 2 * 1568 + 1000])];
        let plan = plan_items(vec![PlayItemFrameSelection { clip_id: "clip1".into(), play_item_index: Some(1), selected_frame_indices: vec![0,1], dropped_frame_indices: vec![] }]);
        let selected = selected_timestamps(&timelines, &plan).unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("tc.txt");
        write_mkv_v2_timecodes(&selected, &path).unwrap();
        let output = std::fs::read_to_string(path).unwrap();
        assert!(output.starts_with("# timestamp format v2\n0\n"));
        assert_eq!(output.lines().count(), 3);
    }

    #[test]
    fn interleaved_timecodes_follow_timestamp_and_source_byte_order() {
        let thd = timeline(1, 0, 100, [0, 1000]);
        let mut ac3 = timeline(1, 0, 100, [0, 500]);
        ac3.frames[0].source_offset = 2;
        ac3.frames[1].source_offset = 8;
        let thd_plan = plan_items(vec![PlayItemFrameSelection { clip_id: "clip1".into(), play_item_index: Some(1),
            selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![] }]);
        let ac3_plan = plan_items(vec![PlayItemFrameSelection { clip_id: "clip1".into(), play_item_index: Some(1),
            selected_frame_indices: vec![0, 1], dropped_frame_indices: vec![] }]);
        let combined = interleaved_timestamps(&[thd], &thd_plan, &[ac3], &ac3_plan).unwrap();
        assert_eq!(combined.iter().map(|t| (t.pts_playlist_subticks, t.source_offset, t.codec_order)).collect::<Vec<_>>(),
            vec![(0, 0, 0), (0, 2, 1), (500, 8, 1), (1000, 4, 0)]);
    }

    #[test]
    fn playlist_mapping_offsets_later_playitems_by_playlist_duration() {
        let first = timeline(1, 100, 200, [100 * 2 * 1568, 100 * 2 * 1568 + 1000]);
        let second = timeline(2, 50, 100, [50 * 2 * 1568, 50 * 2 * 1568 + 1000]);
        let plan = plan_items(vec![
            PlayItemFrameSelection { clip_id: "clip1".into(), play_item_index: Some(1), selected_frame_indices: vec![0,1], dropped_frame_indices: vec![] },
            PlayItemFrameSelection { clip_id: "clip2".into(), play_item_index: Some(2), selected_frame_indices: vec![0,1], dropped_frame_indices: vec![] },
        ]);
        let values = selected_timestamps(&[first, second], &plan).unwrap();
        assert!(values[2].pts_playlist_subticks > values[1].pts_playlist_subticks);
    }
}
