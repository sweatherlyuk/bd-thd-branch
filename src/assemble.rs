//! Assemble a per-codec playlist candidate from selected frame byte ranges.
//!
//! The caller supplies one timeline array and its branch-selection plan. The
//! source elementary files are read from each timeline's source_path. This module
//! copies original frame bytes unchanged; the playlist builder performs targeted
//! TrueHD integrity repair after assembly when its audit finds mismatches.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, io::{Read, Seek, SeekFrom, Write}};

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

/// Stream selected original frame ranges to a writer in bounded chunks.
/// The callback sees the exact same bytes in output order and can incrementally
/// validate them without retaining the assembled playlist in memory.
pub fn assemble_selected_track_to_writer<W, F>(
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
    writer: &mut W,
    mut on_chunk: F,
) -> Result<AssembledTrackReport>
where
    W: Write,
    F: FnMut(&[u8]) -> Result<()>,
{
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

    let mut output_bytes = 0u64;
    let mut selected_frame_count = 0usize;
    let mut per_play_item_frame_counts = Vec::with_capacity(timelines.len());
    let mut buffer = [0u8; 64 * 1024];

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
        let mut source = fs::File::open(source_path)
            .with_context(|| format!("opening source elementary payload {}", source_path.display()))?;
        let source_len = source.metadata()
            .with_context(|| format!("reading metadata for {}", source_path.display()))?.len();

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
            ensure!(end <= source_len, "selected frame exceeds source file for PlayItem {}", item_index + 1);

            // Selected ranges are source-ordered. Avoid a syscall per AU when
            // the next selected range immediately follows the previous one.
            if start != previous_end {
                source.seek(SeekFrom::Start(start))
                    .with_context(|| format!("seeking to byte {start} in {}", source_path.display()))?;
            }
            let mut remaining = frame.byte_len as u64;
            while remaining > 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                source.read_exact(&mut buffer[..count])
                    .with_context(|| format!("reading selected frame bytes from {}", source_path.display()))?;
                writer.write_all(&buffer[..count])
                    .context("writing assembled elementary-stream bytes")?;
                on_chunk(&buffer[..count])?;
                output_bytes = output_bytes.checked_add(count as u64)
                    .context("assembled output byte count overflow")?;
                remaining -= count as u64;
            }
            previous_end = end;
            item_count += 1;
        }
        ensure!(item_count > 0, "branch plan selected no frames for PlayItem {}", item_index + 1);
        selected_frame_count += item_count;
        per_play_item_frame_counts.push(item_count);
    }

    ensure!(output_bytes > 0, "assembled elementary stream is empty");
    Ok(AssembledTrackReport {
        play_item_count: timelines.len(),
        selected_frame_count,
        output_bytes: usize::try_from(output_bytes).context("assembled output exceeds addressable report size")?,
        initial_offset_90khz_subticks,
        per_play_item_frame_counts,
        note: "low-level byte assembly copies selected frame bytes unchanged in playlist order and performs no repair itself; the playlist builder runs the targeted TrueHD integrity audit/repair pass after assembly".to_string(),
    })
}

/// Compatibility wrapper for callers that explicitly need an in-memory result.
pub fn assemble_selected_track(
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<AssembledTrack> {
    let mut bytes = Vec::new();
    let report = assemble_selected_track_to_writer(timelines, plan, &mut bytes, |_| Ok(()))?;
    Ok(AssembledTrack { bytes, report })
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
            frame_count: 1,
            frames: vec![
                PlaylistAudioFrame { source_offset: 0, byte_len: 2, pts_90khz_subticks: 0, duration_90khz_subticks: 1 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
                PlaylistAudioFrame { source_offset: 2, byte_len: 2, pts_90khz_subticks: 1, duration_90khz_subticks: 1 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
                PlaylistAudioFrame { source_offset: 4, byte_len: 2, pts_90khz_subticks: 2, duration_90khz_subticks: 1 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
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
        let mut streamed = Vec::new();
        let streamed_report = assemble_selected_track_to_writer(
            &timelines, &plan, &mut streamed, |_| Ok(()),
        ).unwrap();
        assert_eq!(streamed, assembled.bytes);
        assert_eq!(streamed_report, assembled.report);
        assert_eq!(assembled.bytes, vec![0, 1, 4, 5, 8, 9, 10, 11]);
        assert_eq!(assembled.report.selected_frame_count, 4);
        assert_eq!(assembled.report.initial_offset_90khz_subticks, 0);
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterleavedTrackReport {
    pub play_item_count: usize,
    pub selected_truehd_frame_count: usize,
    pub selected_ac3_frame_count: usize,
    pub output_bytes: usize,
    /// First emitted frame PTS minus the first PlayItem IN_TIME, in 1/1568th 90 kHz ticks.
    pub initial_offset_90khz_subticks: i64,
    pub ordering: String,
}

#[derive(Debug, Clone)]
pub struct AssembledInterleavedTrack {
    pub bytes: Vec<u8>,
    pub report: InterleavedTrackReport,
}

struct InterleavedFrame {
    pts: i64,
    play_item_index: usize,
    source_index: usize,
    source_offset: u64,
    byte_len: usize,
    codec_order: u8,
}

/// Stream a timestamp-ordered merge of selected TrueHD AUs and AC-3 core frames.
/// Only compact frame descriptors are retained while sorting; compressed frame
/// payloads are read from their source files after ordering is known.
pub fn assemble_interleaved_track_to_writer<W, F>(
    truehd_timelines: &[PlayItemAudioTimeline],
    truehd_plan: &PlaylistFrameSelectionPlan,
    ac3_timelines: &[PlayItemAudioTimeline],
    ac3_plan: &PlaylistFrameSelectionPlan,
    writer: &mut W,
    mut on_chunk: F,
) -> Result<InterleavedTrackReport>
where
    W: Write,
    F: FnMut(&[u8]) -> Result<()>,
{
    ensure!(!truehd_timelines.is_empty(), "no TrueHD PlayItem timelines supplied");
    ensure!(truehd_timelines.len() == ac3_timelines.len(),
        "TrueHD and AC-3 timeline counts differ");
    ensure!(truehd_timelines.len() == truehd_plan.play_items.len()
        && ac3_timelines.len() == ac3_plan.play_items.len(),
        "timeline and selection-plan counts do not match");

    let first_truehd_index = *truehd_plan.play_items[0].selected_frame_indices.first()
        .context("TrueHD plan selected no first frame for the first PlayItem")?;
    let first_ac3_index = *ac3_plan.play_items[0].selected_frame_indices.first()
        .context("AC-3 plan selected no first frame for the first PlayItem")?;
    let first_pts = crate::mkv_timecodes::playlist_pts(truehd_timelines, 0, first_truehd_index)?
        .min(crate::mkv_timecodes::playlist_pts(ac3_timelines, 0, first_ac3_index)?);
    // playlist_pts() is already relative to the first PlayItem IN point.
    let initial_offset = first_pts;

    let mut frames = Vec::new();
    let mut truehd_count = 0usize;
    let mut ac3_count = 0usize;

    for item_index in 0..truehd_timelines.len() {
        let truehd_timeline = &truehd_timelines[item_index];
        let ac3_timeline = &ac3_timelines[item_index];
        let truehd_selection = &truehd_plan.play_items[item_index];
        let ac3_selection = &ac3_plan.play_items[item_index];

        ensure!(truehd_timeline.clip_id == ac3_timeline.clip_id
            && truehd_timeline.play_item_index == ac3_timeline.play_item_index,
            "TrueHD/AC-3 timeline mismatch at PlayItem {}", item_index + 1);
        ensure!(truehd_selection.clip_id == truehd_timeline.clip_id
            && ac3_selection.clip_id == ac3_timeline.clip_id
            && truehd_selection.play_item_index == truehd_timeline.play_item_index
            && ac3_selection.play_item_index == ac3_timeline.play_item_index,
            "timeline/plan clip mismatch at PlayItem {}", item_index + 1);
        let truehd_path = truehd_timeline.source_path.as_ref()
            .with_context(|| format!("TrueHD PlayItem {} has no source_path", item_index + 1))?;
        let ac3_path = ac3_timeline.source_path.as_ref()
            .with_context(|| format!("AC-3 PlayItem {} has no source_path", item_index + 1))?;
        ensure!(truehd_path == ac3_path,
            "TrueHD and AC-3 PlayItem {} do not reference the same combined source payload",
            item_index + 1);
        let source_len = fs::metadata(truehd_path)
            .with_context(|| format!("reading metadata for {}", truehd_path.display()))?.len();
        let playlist_index = truehd_timeline.play_item_index.unwrap_or(item_index + 1);

        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (codec_order, timeline, selection) in [
            (0u8, truehd_timeline, truehd_selection),
            (1u8, ac3_timeline, ac3_selection),
        ] {
            let mut seen = HashSet::new();
            for &frame_index in &selection.selected_frame_indices {
                ensure!(seen.insert(frame_index),
                    "duplicate selected frame index in PlayItem {}", item_index + 1);
                let frame = timeline.frames.get(frame_index)
                    .with_context(|| format!("selected frame {} is out of range for PlayItem {}",
                        frame_index, item_index + 1))?;
                let start = frame.source_offset;
                let end = start.checked_add(frame.byte_len as u64)
                    .context("interleaved source frame range overflow")?;
                ensure!(end <= source_len,
                    "selected frame exceeds source file for PlayItem {}", item_index + 1);
                ranges.push((start, end));
                frames.push(InterleavedFrame {
                    pts: crate::mkv_timecodes::playlist_pts(if codec_order == 0 { truehd_timelines } else { ac3_timelines }, item_index, frame_index)?,
                    play_item_index: playlist_index,
                    source_index: item_index,
                    source_offset: start,
                    byte_len: frame.byte_len,
                    codec_order,
                });
                if codec_order == 0 { truehd_count += 1; } else { ac3_count += 1; }
            }
        }
        ranges.sort_unstable_by_key(|range| range.0);
        for pair in ranges.windows(2) {
            ensure!(pair[0].1 <= pair[1].0,
                "selected TrueHD/AC-3 frame byte ranges overlap in PlayItem {}", item_index + 1);
        }
    }

    ensure!(truehd_count > 0, "interleaved output contains no selected TrueHD access units");
    ensure!(ac3_count > 0, "interleaved output requires selected AC-3 core frames");
    frames.sort_by_key(|frame| (frame.pts, frame.play_item_index, frame.source_offset, frame.codec_order));

    let mut source_files: Vec<Option<fs::File>> =
        std::iter::repeat_with(|| None).take(truehd_timelines.len()).collect();
    let mut output_bytes = 0u64;
    let mut source_positions = vec![0u64; truehd_timelines.len()];
    let mut buffer = [0u8; 64 * 1024];
    for frame in &frames {
        let timeline = &truehd_timelines[frame.source_index];
        let path = timeline.source_path.as_ref().context("missing interleaved source path")?;
        if source_files[frame.source_index].is_none() {
            source_files[frame.source_index] = Some(fs::File::open(path)
                .with_context(|| format!("opening interleaved source {}", path.display()))?);
        }
        let source = source_files[frame.source_index]
            .as_mut()
            .expect("source file was just opened");
        if source_positions[frame.source_index] != frame.source_offset {
            source.seek(SeekFrom::Start(frame.source_offset))
                .with_context(|| format!("seeking to byte {} in {}", frame.source_offset, path.display()))?;
        }
        let mut remaining = frame.byte_len as u64;
        while remaining > 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..count])
                .with_context(|| format!("reading selected frame from {}", path.display()))?;
            writer.write_all(&buffer[..count]).context("writing interleaved stream")?;
            on_chunk(&buffer[..count])?;
            output_bytes = output_bytes.checked_add(count as u64)
                .context("interleaved output byte count overflow")?;
            remaining -= count as u64;
        }
        source_positions[frame.source_index] = frame.source_offset + frame.byte_len as u64;
    }
    ensure!(output_bytes > 0, "assembled interleaved elementary stream is empty");

    Ok(InterleavedTrackReport {
        play_item_count: truehd_timelines.len(),
        selected_truehd_frame_count: truehd_count,
        selected_ac3_frame_count: ac3_count,
        output_bytes: usize::try_from(output_bytes).context("interleaved output exceeds addressable report size")?,
        initial_offset_90khz_subticks: initial_offset,
        ordering: "frames sorted by reconstructed playlist-mapped PTS; equal-PTS frames within a PlayItem retain source .es byte order; payloads streamed from source ranges".to_string(),
    })
}

/// Compatibility wrapper for callers that explicitly need an in-memory result.
pub fn assemble_interleaved_track(
    truehd_timelines: &[PlayItemAudioTimeline],
    truehd_plan: &PlaylistFrameSelectionPlan,
    ac3_timelines: &[PlayItemAudioTimeline],
    ac3_plan: &PlaylistFrameSelectionPlan,
) -> Result<AssembledInterleavedTrack> {
    let mut bytes = Vec::new();
    let report = assemble_interleaved_track_to_writer(
        truehd_timelines, truehd_plan, ac3_timelines, ac3_plan, &mut bytes, |_| Ok(()),
    )?;
    Ok(AssembledInterleavedTrack { bytes, report })
}

#[cfg(test)]
mod interleaved_tests {
    use super::*;
    use crate::{PlaylistAudioFrame, PlayItemFrameSelection};
    use tempfile::tempdir;

    #[test]
    fn interleaves_selected_truehd_and_ac3_frames_by_pts_and_source_order() {
        let dir = tempdir().unwrap();
        let source_path = dir.path().join("mixed.es");
        fs::write(&source_path, [1, 2, 3, 4, 5, 6]).unwrap();
        let timeline = |frames: Vec<PlaylistAudioFrame>| PlayItemAudioTimeline {
            clip_id: "clip".into(),
            play_item_index: Some(1),
            connection_condition: Some(5),
            source_path: Some(source_path.clone()),
            in_time_45khz: 0,
            out_time_45khz: 1,
            frame_count: frames.len(),
            frames,
        };
        let truehd = vec![timeline(vec![
            PlaylistAudioFrame { source_offset: 0, byte_len: 2, pts_90khz_subticks: 0, duration_90khz_subticks: 2 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
            PlaylistAudioFrame { source_offset: 4, byte_len: 2, pts_90khz_subticks: 2, duration_90khz_subticks: 2 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
        ])];
        let ac3 = vec![timeline(vec![
            PlaylistAudioFrame { source_offset: 2, byte_len: 2, pts_90khz_subticks: 0, duration_90khz_subticks: 4 ,
                    containing_pes_pts_90khz: None,
                    containing_pes_unwrapped_pts_90khz: None,
                    pts_provenance: None,
                    pts_anchor_pes_index: None,
                    pts_anchor_elementary_offset: None,
                    pts_anchor_unwrapped_90khz: None,
                    pts_anchor_frame_delta: None,},
        ])];
        let plan = |indices: Vec<usize>| PlaylistFrameSelectionPlan {
            play_items: vec![PlayItemFrameSelection {
                clip_id: "clip".into(),
                play_item_index: Some(1),
                selected_frame_indices: indices,
                dropped_frame_indices: Vec::new(),
            }],
            connections: Vec::new(),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        };
        let merged = assemble_interleaved_track(&truehd, &plan(vec![0, 1]), &ac3, &plan(vec![0])).unwrap();
        assert_eq!(merged.bytes, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(merged.report.selected_truehd_frame_count, 2);
        assert_eq!(merged.report.selected_ac3_frame_count, 1);
    }

    #[test]
    fn interleaved_sync_offset_is_relative_to_first_playitem_in_time() {
        let dir = tempdir().unwrap();
        let source_path = dir.path().join("mixed.es");
        fs::write(&source_path, [1, 2, 3, 4]).unwrap();
        let in_pts = 200 * crate::PTS_SUBTICKS_PER_TICK;
        let timeline = |frame: PlaylistAudioFrame| PlayItemAudioTimeline {
            clip_id: "clip".into(),
            play_item_index: Some(1),
            connection_condition: Some(5),
            source_path: Some(source_path.clone()),
            in_time_45khz: 100,
            out_time_45khz: 101,
            frame_count: 1,
            frames: vec![frame],
        };
        let truehd = vec![timeline(PlaylistAudioFrame {
            source_offset: 0, byte_len: 2,
            pts_90khz_subticks: in_pts + 3, duration_90khz_subticks: 2,
            containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
            pts_provenance: None, pts_anchor_pes_index: None,
            pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
            pts_anchor_frame_delta: None,
        })];
        let ac3 = vec![timeline(PlaylistAudioFrame {
            source_offset: 2, byte_len: 2,
            pts_90khz_subticks: in_pts + 5, duration_90khz_subticks: 2,
            containing_pes_pts_90khz: None, containing_pes_unwrapped_pts_90khz: None,
            pts_provenance: None, pts_anchor_pes_index: None,
            pts_anchor_elementary_offset: None, pts_anchor_unwrapped_90khz: None,
            pts_anchor_frame_delta: None,
        })];
        let plan = |indices: Vec<usize>| PlaylistFrameSelectionPlan {
            play_items: vec![PlayItemFrameSelection {
                clip_id: "clip".into(), play_item_index: Some(1),
                selected_frame_indices: indices, dropped_frame_indices: Vec::new(),
            }],
            connections: Vec::new(),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        };
        let merged = assemble_interleaved_track(&truehd, &plan(vec![0]), &ac3, &plan(vec![0])).unwrap();
        assert_eq!(merged.report.initial_offset_90khz_subticks, 3);
    }
}
