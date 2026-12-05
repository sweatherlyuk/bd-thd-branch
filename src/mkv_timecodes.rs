//! Playlist-relative timestamp mapping used when ordering frames for interleaved output.
use anyhow::{ensure, Context, Result};
use crate::{PlayItemAudioTimeline, PTS_SUBTICKS_PER_TICK};

/// Map a frame PTS into the concatenated playlist timeline.
pub(crate) fn playlist_pts(
    timelines: &[PlayItemAudioTimeline],
    item_index: usize,
    frame_index: usize,
) -> Result<i64> {
    let timeline = timelines
        .get(item_index)
        .context("timeline PlayItem index out of range")?;
    let frame = timeline
        .frame_at(frame_index)
        .context("selected frame index out of range")?;
    let in_pts = i128::from(timeline.in_time_45khz)
        * 2
        * i128::from(PTS_SUBTICKS_PER_TICK);
    let mut base = 0i128;
    for previous in timelines.iter().take(item_index) {
        ensure!(
            previous.out_time_45khz > previous.in_time_45khz,
            "invalid playlist PlayItem duration"
        );
        base += i128::from(previous.out_time_45khz - previous.in_time_45khz)
            * 2
            * i128::from(PTS_SUBTICKS_PER_TICK);
    }
    let value = base + i128::from(frame.pts_90khz_subticks) - in_pts;
    i64::try_from(value).context("playlist mapped PTS exceeds signed 64-bit range")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlaylistAudioFrame;

    fn timeline(item: usize, in_45k: u64, out_45k: u64, pts: i64) -> PlayItemAudioTimeline {
        PlayItemAudioTimeline {
            clip_id: format!("clip{item}"),
            play_item_index: Some(item),
            connection_condition: Some(5),
            source_path: None,
            in_time_45khz: in_45k,
            out_time_45khz: out_45k,
            frame_count: 1,
            frames: vec![PlaylistAudioFrame {
                source_offset: 0,
                byte_len: 4,
                pts_90khz_subticks: pts,
                duration_90khz_subticks: 100,
                containing_pes_pts_90khz: None,
                containing_pes_unwrapped_pts_90khz: None,
                pts_provenance: None,
                pts_anchor_pes_index: None,
                pts_anchor_elementary_offset: None,
                pts_anchor_unwrapped_90khz: None,
                pts_anchor_frame_delta: None,
            }],
        }
    }

    #[test]
    fn playlist_mapping_offsets_later_playitems_by_playlist_duration() {
        let first = timeline(1, 100, 200, 100 * 2 * 1568);
        let second = timeline(2, 50, 100, 50 * 2 * 1568);
        let first_pts = playlist_pts(&[first.clone(), second.clone()], 0, 0).unwrap();
        let second_pts = playlist_pts(&[first, second], 1, 0).unwrap();
        assert_eq!(first_pts, 0);
        assert_eq!(second_pts, 100 * 2 * 1568);
    }
}
