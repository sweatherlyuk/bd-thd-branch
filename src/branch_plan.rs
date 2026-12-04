//! Playlist-wide frame-selection planner for one codec.
//!
//! Input frame timelines must already have exact frame PTS values and be mapped
//! to the selected PlayItem time ranges. This planner applies the per-connection
//! selection rules and carries accumulated excess across the entire playlist.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::branch::{select_connection_frames, AudioFrameTiming, ConnectionSelection};
use crate::audio_split::{Ac3Candidate, TrueHdRange};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistAudioFrame {
    pub source_offset: u64,
    pub byte_len: usize,
    pub pts_90khz_subticks: i64,
    pub duration_90khz_subticks: i64,
    #[serde(default)]
    pub containing_pes_pts_90khz: Option<u64>,
    #[serde(default)]
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    #[serde(default)]
    pub pts_provenance: Option<String>,
    #[serde(default)]
    pub pts_anchor_pes_index: Option<usize>,
    #[serde(default)]
    pub pts_anchor_elementary_offset: Option<u64>,
    #[serde(default)]
    pub pts_anchor_unwrapped_90khz: Option<i64>,
    #[serde(default)]
    pub pts_anchor_frame_delta: Option<i64>,
}

impl PlaylistAudioFrame {
    fn timing(&self) -> AudioFrameTiming {
        AudioFrameTiming {
            pts_90khz_subticks: self.pts_90khz_subticks,
            duration_90khz_subticks: self.duration_90khz_subticks,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayItemAudioTimeline {
    pub clip_id: String,
    #[serde(default)]
    pub play_item_index: Option<usize>,
    #[serde(default)]
    pub connection_condition: Option<u8>,
    #[serde(default)]
    pub source_path: Option<PathBuf>,
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
    /// Total trimmed frames. Diagnostic timelines may retain only boundary frames.
    #[serde(default)]
    pub frame_count: usize,
    /// Frames in presentation order, or bounded first/last-two context in diagnostics.
    pub frames: Vec<PlaylistAudioFrame>,
}

impl PlayItemAudioTimeline {
    /// Resolve a presentation-order frame index from either a full timeline or
    /// the diagnostic first/last-two boundary window.
    pub fn frame_at(&self, index: usize) -> Option<&PlaylistAudioFrame> {
        if self.frame_count == self.frames.len() {
            return self.frames.get(index);
        }
        if index >= self.frame_count {
            return None;
        }
        if index < 2 {
            return self.frames.get(index);
        }
        let tail_start = self.frame_count.saturating_sub(2);
        if index < tail_start {
            return None;
        }
        let retained_tail_start = self.frame_count.min(2);
        self.frames.get(retained_tail_start + index - tail_start)
    }

    /// Map a retained boundary frame's source offset back to its original
    /// presentation-order index without retaining the intervening frames.
    pub fn frame_index_for_source_offset(&self, source_offset: usize) -> Option<usize> {
        let retained = self.frames.iter().position(|frame|
            usize::try_from(frame.source_offset).ok() == Some(source_offset)
        )?;
        if self.frame_count == self.frames.len() {
            Some(retained)
        } else if retained < 2 {
            Some(retained)
        } else {
            self.frame_count.checked_sub(self.frames.len() - retained)
        }
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionPlanEntry {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub connection_condition: u8,
    pub selection: Option<ConnectionSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayItemFrameSelection {
    pub clip_id: String,
    pub play_item_index: Option<usize>,
    pub selected_frame_indices: Vec<usize>,
    pub dropped_frame_indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistFrameSelectionPlan {
    pub play_items: Vec<PlayItemFrameSelection>,
    pub connections: Vec<ConnectionPlanEntry>,
    pub total_excess_before_90khz_subticks: i64,
    pub total_excess_after_90khz_subticks: i64,
}

fn validate_contiguous_timeline(frames: &[PlaylistAudioFrame]) -> Result<()> {
    for (index, pair) in frames.windows(2).enumerate() {
        let expected = i128::from(pair[0].pts_90khz_subticks)
            + i128::from(pair[0].duration_90khz_subticks);
        let actual = i128::from(pair[1].pts_90khz_subticks);
        let delta = actual - expected;
        ensure!(
            delta.abs() <= i128::from(crate::PTS_SUBTICKS_PER_TICK),
            "frame timeline discontinuity between frames {} and {}: delta {} sub-ticks",
            index,
            index + 1,
            delta
        );
    }
    Ok(())
}

/// Build a playlist timeline from split TrueHD AU metadata. Every frame must have
/// an anchored/propagated PTS and a decoded duration; missing timing fails closed.
pub fn truehd_timeline_from_frames(
    clip_id: impl Into<String>,
    in_time_45khz: u64,
    out_time_45khz: u64,
    frames: &[TrueHdRange],
) -> Result<PlayItemAudioTimeline> {
    let frames = frames.iter().map(|frame| {
        Ok(PlaylistAudioFrame {
            source_offset: frame.offset as u64,
            byte_len: frame.length,
            pts_90khz_subticks: frame.pts_90khz_subticks
                .context("TrueHD AU has no exact/propagated PTS")?,
            duration_90khz_subticks: frame.duration_90khz_subticks
                .context("TrueHD AU has no decoded duration")?,
            containing_pes_pts_90khz: frame.containing_pes_pts_90khz,
            containing_pes_unwrapped_pts_90khz: frame.containing_pes_unwrapped_pts_90khz,
            pts_provenance: frame.pts_provenance.clone(),
            pts_anchor_pes_index: frame.pts_anchor_pes_index,
            pts_anchor_elementary_offset: frame.pts_anchor_elementary_offset,
            pts_anchor_unwrapped_90khz: frame.pts_anchor_unwrapped_90khz,
            pts_anchor_frame_delta: frame.pts_anchor_frame_delta,
        })
    }).collect::<Result<Vec<_>>>()?;
    validate_contiguous_timeline(&frames)?;
    let frame_count = frames.len();
    Ok(PlayItemAudioTimeline {
        clip_id: clip_id.into(),
        play_item_index: None,
        connection_condition: None,
        source_path: None,
        in_time_45khz,
        out_time_45khz,
        frame_count,
        frames,
    })
}

/// Build a playlist timeline from compact TrueHD metadata. Full parser/restart diagnostics
/// are deliberately not required for playlist selection or assembly.
pub fn truehd_timeline_from_compact_frames(
    clip_id: impl Into<String>,
    in_time_45khz: u64,
    out_time_45khz: u64,
    frames: &[crate::audio_split::TrueHdTimelineFrame],
) -> Result<PlayItemAudioTimeline> {
    let frames = frames.iter().map(|frame| {
        Ok(PlaylistAudioFrame {
            source_offset: frame.offset as u64,
            byte_len: frame.length,
            pts_90khz_subticks: frame.pts_90khz_subticks
                .context("TrueHD AU has no exact/propagated PTS")?,
            duration_90khz_subticks: frame.duration_90khz_subticks
                .context("TrueHD AU has no decoded duration")?,
            containing_pes_pts_90khz: frame.containing_pes_pts_90khz,
            containing_pes_unwrapped_pts_90khz: frame.containing_pes_unwrapped_pts_90khz,
            pts_provenance: frame.pts_provenance.clone(),
            pts_anchor_pes_index: frame.pts_anchor_pes_index,
            pts_anchor_elementary_offset: frame.pts_anchor_elementary_offset,
            pts_anchor_unwrapped_90khz: frame.pts_anchor_unwrapped_90khz,
            pts_anchor_frame_delta: frame.pts_anchor_frame_delta,
        })
    }).collect::<Result<Vec<_>>>()?;
    // This constructor is also used with a bounded first/last-two diagnostic
    // window, whose omitted middle frames are intentionally not contiguous here.
    let frame_count = frames.len();
    Ok(PlayItemAudioTimeline {
        clip_id: clip_id.into(),
        play_item_index: None,
        connection_condition: None,
        source_path: None,
        in_time_45khz,
        out_time_45khz,
        frame_count,
        frames,
    })
}

/// Build a playlist timeline from split AC-3 core-frame metadata. Every frame must
/// have an anchored/propagated PTS and a header-derived duration.
pub fn ac3_timeline_from_frames(
    clip_id: impl Into<String>,
    in_time_45khz: u64,
    out_time_45khz: u64,
    frames: &[Ac3Candidate],
) -> Result<PlayItemAudioTimeline> {
    let frames = frames.iter().map(|frame| {
        Ok(PlaylistAudioFrame {
            source_offset: frame.offset as u64,
            byte_len: frame.header.frame_size_bytes,
            pts_90khz_subticks: frame.pts_90khz_subticks
                .context("AC-3 frame has no exact/propagated PTS")?,
            duration_90khz_subticks: frame.duration_90khz_subticks
                .context("AC-3 frame has no header-derived duration")?,
            containing_pes_pts_90khz: frame.containing_pes_pts_90khz,
            containing_pes_unwrapped_pts_90khz: frame.containing_pes_unwrapped_pts_90khz,
            pts_provenance: None,
            pts_anchor_pes_index: None,
            pts_anchor_elementary_offset: None,
            pts_anchor_unwrapped_90khz: None,
            pts_anchor_frame_delta: None,
        })
    }).collect::<Result<Vec<_>>>()?;
    // Diagnostic AC-3 timelines may contain only boundary context.
    let frame_count = frames.len();
    Ok(PlayItemAudioTimeline {
        clip_id: clip_id.into(),
        play_item_index: None,
        connection_condition: None,
        source_path: None,
        in_time_45khz,
        out_time_45khz,
        frame_count,
        frames,
    })
}

/// Trim a full-clip frame timeline to one PlayItem interval while retaining the
/// nearest frame at/before IN and the last frame at/before OUT for splice decisions.
/// PTS and durations must already be exact/propagated; frames are expected in PTS order.
pub fn trim_playitem_timeline(timeline: &PlayItemAudioTimeline) -> Result<PlayItemAudioTimeline> {
    ensure!(!timeline.frames.is_empty(), "PlayItem timeline has no frames");
    ensure!(timeline.out_time_45khz > timeline.in_time_45khz, "invalid PlayItem IN/OUT range");
    ensure!(timeline.frames.windows(2).all(|pair|
        pair[0].pts_90khz_subticks <= pair[1].pts_90khz_subticks
    ), "frame PTS values are not monotonic within the clip");

    let in_pts = i128::from(timeline.in_time_45khz) * 2
        * i128::from(crate::PTS_SUBTICKS_PER_TICK);
    let out_pts = i128::from(timeline.out_time_45khz) * 2
        * i128::from(crate::PTS_SUBTICKS_PER_TICK);

    let start = timeline.frames.iter().rposition(|frame|
        i128::from(frame.pts_90khz_subticks) <= in_pts
    ).unwrap_or(0);
    let end = timeline.frames.iter().rposition(|frame|
        i128::from(frame.pts_90khz_subticks) <= out_pts
    ).unwrap_or(0);
    ensure!(end >= start, "no audio frames span the PlayItem time range");

    let overlaps_interval = timeline.frames.iter().any(|frame| {
        let frame_start = i128::from(frame.pts_90khz_subticks);
        let frame_end = frame_start + i128::from(frame.duration_90khz_subticks);
        frame_start < out_pts && frame_end > in_pts
    });
    ensure!(overlaps_interval, "no audio frame overlaps the PlayItem IN/OUT interval");
    let frames = timeline.frames[start..=end].to_vec();
    ensure!(frames.len() >= 2, "PlayItem boundary window contains fewer than two frames");
    let frame_count = frames.len();
    Ok(PlayItemAudioTimeline {
        clip_id: timeline.clip_id.clone(),
        play_item_index: timeline.play_item_index,
        connection_condition: timeline.connection_condition,
        source_path: timeline.source_path.clone(),
        in_time_45khz: timeline.in_time_45khz,
        out_time_45khz: timeline.out_time_45khz,
        frame_count,
        frames,
    })
}

/// Apply the accumulated-excess connection rules to one codec across a playlist.
///
/// Call this independently for TrueHD and AC-3 so each codec has its own running
/// excess value. Frames must be exact, presentation-ordered, and trimmed/mapped
/// to the PlayItem interval before calling. At least two frames are required per
/// PlayItem; four are required for interior PlayItems to avoid overlapping boundary
/// pairs at both ends.
pub fn plan_playlist_frames(
    play_items: &[PlayItemAudioTimeline],
    initial_total_excess_90khz_subticks: i64,
) -> Result<PlaylistFrameSelectionPlan> {
    ensure!(!play_items.is_empty(), "playlist contains no audio PlayItems");
    for (index, item) in play_items.iter().enumerate() {
        ensure!(item.frames.len() >= 2, "PlayItem {} has fewer than two frames", index + 1);
        if index > 0 && index + 1 < play_items.len() {
            ensure!(item.frames.len() >= 4, "interior PlayItem {} needs at least four boundary frames", index + 1);
        }
        ensure!(item.out_time_45khz > item.in_time_45khz, "PlayItem {} has invalid time range", index + 1);
        validate_contiguous_timeline(&item.frames)
            .with_context(|| format!("validating frame timing for PlayItem {}", index + 1))?;
    }

    let mut selected: Vec<Vec<bool>> = play_items
        .iter()
        .map(|item| vec![true; item.frames.len()])
        .collect();
    let mut connections = Vec::with_capacity(play_items.len().saturating_sub(1));
    let mut total_excess = initial_total_excess_90khz_subticks;

    for index in 0..play_items.len().saturating_sub(1) {
        let outgoing = &play_items[index];
        let incoming = &play_items[index + 1];
        let outgoing_last = outgoing.frames.last().expect("validated nonempty frames").timing();
        let incoming_first = incoming.frames.first().expect("validated nonempty frames").timing();
        let connection_condition = incoming.connection_condition
            .context("incoming PlayItem has no connection_condition metadata")?;
        let selection = match connection_condition {
            // CC=5 guarantees seamless video/PG/IG, but not audio: apply the audio splice rules.
            5 => {
                let decision = select_connection_frames(
                    outgoing.out_time_45khz,
                    outgoing_last,
                    incoming.in_time_45khz,
                    incoming_first,
                    total_excess,
                )?;
                let outgoing_last_index = outgoing.frames.len() - 1;
                selected[index][outgoing_last_index] = decision.process_outgoing_last;
                selected[index + 1][0] = decision.process_incoming_first;
                selected[index][outgoing_last_index - 1] = decision.process_outgoing_previous;
                selected[index + 1][1] = decision.process_incoming_next;
                total_excess = decision.total_excess_after_90khz_subticks;
                Some(decision)
            }
            // CC=6 guarantees logically continuous audio and video: preserve the original frames.
            6 => None,
            1 => anyhow::bail!(
                "PlayItem {} has a non-seamless connection (condition 1); refusing to flatten it into a continuous elementary track",
                index + 2
            ),
            other => anyhow::bail!(
                "PlayItem {} has unsupported connection condition {}",
                index + 2,
                other
            ),
        };
        connections.push(ConnectionPlanEntry {
            outgoing_play_item: index + 1,
            incoming_play_item: index + 2,
            connection_condition,
            selection,
        });
    }

    let play_item_selections = play_items
        .iter()
        .zip(selected)
        .map(|(item, flags)| {
            let selected_frame_indices = flags.iter().enumerate()
                .filter_map(|(index, keep)| keep.then_some(index)).collect();
            let dropped_frame_indices = flags.iter().enumerate()
                .filter_map(|(index, keep)| (!keep).then_some(index)).collect();
            PlayItemFrameSelection {
                clip_id: item.clip_id.clone(),
                play_item_index: item.play_item_index,
                selected_frame_indices,
                dropped_frame_indices,
            }
        })
        .collect();

    Ok(PlaylistFrameSelectionPlan {
        play_items: play_item_selections,
        connections,
        total_excess_before_90khz_subticks: initial_total_excess_90khz_subticks,
        total_excess_after_90khz_subticks: total_excess,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::PTS_SUBTICKS_PER_TICK;

    fn timeline(clip: &str, in_time: u64, out_time: u64, first_pts: i64, frame_count: usize) -> PlayItemAudioTimeline {
        let d = 75 * PTS_SUBTICKS_PER_TICK;
        PlayItemAudioTimeline {
            clip_id: clip.to_string(),
            play_item_index: None,
            connection_condition: Some(5),
            source_path: None,
            in_time_45khz: in_time,
            out_time_45khz: out_time,
            frame_count,
            frames: (0..frame_count).map(|index| PlaylistAudioFrame {
                source_offset: (index * 84) as u64,
                byte_len: 84,
                pts_90khz_subticks: (first_pts + index as i64 * 75) * PTS_SUBTICKS_PER_TICK,
                duration_90khz_subticks: d,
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

    #[test]
    fn builds_timeline_only_when_frame_pts_and_duration_are_known() {
        let frame = TrueHdRange {
            offset: 12,
            length: 84,
            major_sync: true,
            input_timing_16: None,
            restart_output_timings: Vec::new(),
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            containing_pes_pts_90khz: Some(90_000),
            containing_pes_unwrapped_pts_90khz: Some(90_000),
            decoded_samples: Some(40),
            sample_rate_hz: Some(48_000),
            presentation_sample_start: Some(0),
            pts_90khz_subticks: Some(90_000 * PTS_SUBTICKS_PER_TICK),
            duration_90khz_subticks: Some(75 * PTS_SUBTICKS_PER_TICK),
            pts_provenance: Some("pes_payload_start".into()),
            pts_anchor_pes_index: Some(0),
            pts_anchor_elementary_offset: Some(0),
            pts_anchor_unwrapped_90khz: Some(90_000),
            pts_anchor_frame_delta: Some(0),
            pcm_first_sample: None,
            pcm_last_sample: None,
            pcm_head_local_peak_abs_delta: None,
            pcm_head_local_sum_squares: None,
            pcm_head_local_delta_count: 0,
            pcm_tail_local_peak_abs_delta: None,
            pcm_tail_local_sum_squares: None,
            pcm_tail_local_delta_count: 0,
            pcm_channel_count: None,
        };
        let timeline = truehd_timeline_from_frames("00001", 100, 200, &[frame.clone()]).unwrap();
        assert_eq!(timeline.frames.len(), 1);
        assert_eq!(timeline.frames[0].source_offset, 12);
        let mut unanchored = frame;
        unanchored.pts_90khz_subticks = None;
        assert!(truehd_timeline_from_frames("00001", 100, 200, &[unanchored]).is_err());
    }

    #[test]
    fn trims_to_boundary_frames_around_playitem_interval() {
        let full = timeline("00001", 1_000, 2_000, 1_500, 40);
        let trimmed = trim_playitem_timeline(&full).unwrap();
        assert_eq!(trimmed.frames.first().unwrap().pts_90khz_subticks,
            1_950 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(trimmed.frames.last().unwrap().pts_90khz_subticks,
            3_975 * PTS_SUBTICKS_PER_TICK);
    }

    #[test]
    fn plans_two_item_connection_and_preserves_order() {
        let a = timeline("00001", 900, 1_000, 1_690, 5);
        let b = timeline("00002", 1_000, 1_976, 1_992, 27);
        let plan = plan_playlist_frames(&[a, b], 0).unwrap();
        assert_eq!(plan.connections.len(), 1);
        assert_eq!(plan.play_items[0].dropped_frame_indices, Vec::<usize>::new());
        assert_eq!(plan.play_items[1].dropped_frame_indices, Vec::<usize>::new());
    }

    #[test]
    fn carries_excess_across_multiple_connections() {
        let a = timeline("00001", 900, 1_000, 1_690, 5);
        let b = timeline("00002", 1_000, 1_976, 1_992, 27);
        let c = timeline("00003", 1_976, 2_076, 3_944, 5);
        let plan = plan_playlist_frames(&[a, b, c], 0).unwrap();
        assert_eq!(plan.connections.len(), 2);
        assert_eq!(plan.play_items[2].dropped_frame_indices, vec![0]);
        assert_eq!(plan.total_excess_after_90khz_subticks, 138 * PTS_SUBTICKS_PER_TICK);
    }

    #[test]
    fn preserves_frames_at_seamless_concatenated_condition_six() {
        let a = timeline("00001", 900, 1_000, 1_690, 5);
        let mut b = timeline("00002", 1_000, 1_976, 1_992, 27);
        b.connection_condition = Some(6);
        let plan = plan_playlist_frames(&[a, b], 0).unwrap();
        assert!(plan.connections[0].selection.is_none());
        assert_eq!(plan.play_items[0].dropped_frame_indices, Vec::<usize>::new());
        assert_eq!(plan.play_items[1].dropped_frame_indices, Vec::<usize>::new());
        assert_eq!(plan.total_excess_after_90khz_subticks, 0);
    }

    #[test]
    fn refuses_nonseamless_condition_one() {
        let a = timeline("00001", 900, 1_000, 1_690, 5);
        let mut b = timeline("00002", 1_000, 1_976, 1_992, 27);
        b.connection_condition = Some(1);
        assert!(plan_playlist_frames(&[a, b], 0).is_err());
    }

    #[test]
    fn rejects_short_interior_play_item() {
        let a = timeline("00001", 900, 1_000, 1_690, 5);
        let mut b = timeline("00002", 1_000, 1_976, 1_992, 27);
        b.frames.truncate(2);
        let c = timeline("00003", 1_976, 2_076, 3_944, 5);
        assert!(plan_playlist_frames(&[a, b, c], 0).is_err());
    }
}
