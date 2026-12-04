//! Bounded playlist-window trimming and codec-specific PCM boundary selection.
//!
//! This is the bridge between live frame callbacks and final per-codec writers.
//! It deliberately owns only one IN-window candidate, one OUT-window candidate,
//! and the boundary queue's one undecided frame. It does not retain a playlist
//! timeline or compressed frame store.

use anyhow::{ensure, Context, Result};
use std::io::Write;

use crate::{
    Ac3Candidate, FrameDisposition, FrameProvenance, FrameSelectionDecision,
    PesFrameAnchor, PhysicalSourceSpan, PlayItemTiming, PlaylistPtsMapper,
    StreamCodec, StreamFrame, TrueHdAccessUnit,
};

#[derive(Debug, Clone)]
pub struct StreamPlaylistItem {
    pub timing: PlayItemTiming,
    pub clip_id: String,
    /// MPLS connection condition associated with this PlayItem.
    pub connection_condition: Option<u8>,
}

struct WindowState {
    play_item_index: usize,
    start_candidate: Option<StreamFrame>,
    started: bool,
    last_eligible: Option<StreamFrame>,
    ended: bool,
    eligible_count: usize,
    previous_pts: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistStreamWriterReport {
    pub selected_frame_count: usize,
    pub dropped_frame_count: usize,
    pub output_bytes: u64,
    pub max_pending_frames: usize,
    pub max_pending_payload_bytes: usize,
    pub pcm_decode_failure_count: usize,
}

/// A single-codec streaming playlist writer.
///
/// Frames arrive from the live mixed-stream processor in elementary-stream
/// order. Exact PES-start timestamps are mapped independently for this codec,
/// then the same frame-window convention as trim_playitem_timeline is applied:
/// retain the last frame at/before IN through the last frame at/before OUT.
/// Frames outside that window are still parsed/decoded, but are not emitted.
///
/// The writer then applies the bounded adjacent-PlayItem PCM selector and writes
/// accepted compressed bytes directly to the supplied writer. No frame timeline
/// or playlist-wide payload collection is constructed.
pub struct PlaylistStreamWriter<W: Write> {
    codec: StreamCodec,
    items: Vec<StreamPlaylistItem>,
    mapper: PlaylistPtsMapper,
    writer: W,
    window: Option<WindowState>,
    queue: crate::BoundaryFrameQueue,
    report: PlaylistStreamWriterReport,
    finished: bool,
}

impl<W: Write> PlaylistStreamWriter<W> {
    pub fn new(codec: StreamCodec, items: Vec<StreamPlaylistItem>, writer: W) -> Result<Self> {
        ensure!(!items.is_empty(), "streaming playlist writer needs at least one PlayItem");
        for pair in items.windows(2) {
            ensure!(pair[0].timing.play_item_index < pair[1].timing.play_item_index,
                "streaming PlayItems must be in strictly increasing playlist order");
        }
        let timings = items.iter().map(|item| item.timing).collect();
        Ok(Self {
            codec,
            mapper: PlaylistPtsMapper::new(timings)?,
            items,
            writer,
            window: None,
            queue: crate::BoundaryFrameQueue::new(codec),
            report: PlaylistStreamWriterReport::default(),
            finished: false,
        })
    }

    /// Callback suitable for demux_segmented_pid_to_mixed_processors_with_provenance.
    pub fn push_truehd_au(
        &mut self,
        au: TrueHdAccessUnit<'_>,
        provenance: FrameProvenance,
    ) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot feed frames after playlist writer EOF");
        ensure!(self.codec == StreamCodec::TrueHd, "TrueHD AU sent to a non-TrueHD playlist writer");
        let (item, play_item_index) = self.item_for_provenance(&provenance)?;
        let mut frame = StreamFrame::from_truehd(
            au, provenance, play_item_index, item.clip_id.clone(),
            item.connection_condition, None,
        )?;
        frame.assign_playlist_pts(&mut self.mapper)?;
        self.push_mapped_frame(frame)
    }

    /// Callback suitable for demux_segmented_pid_to_mixed_processors_with_provenance.
    pub fn push_ac3_frame(
        &mut self,
        candidate: &Ac3Candidate,
        bytes: &[u8],
        provenance: FrameProvenance,
    ) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot feed frames after playlist writer EOF");
        ensure!(self.codec == StreamCodec::Ac3, "AC-3 frame sent to a non-AC-3 playlist writer");
        let (item, play_item_index) = self.item_for_provenance(&provenance)?;
        let mut frame = StreamFrame::from_ac3_with_native_pcm(
            candidate, bytes, provenance, play_item_index, item.clip_id.clone(),
            item.connection_condition, None,
        )?;
        frame.assign_playlist_pts(&mut self.mapper)?;
        self.push_mapped_frame(frame)
    }

    /// Lower-level entry point for tests and callers that have already built a
    /// StreamFrame. Playlist PTS is still recalculated from its provenance.
    pub fn push_frame(&mut self, mut frame: StreamFrame) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot feed frames after playlist writer EOF");
        ensure!(frame.codec == self.codec, "frame codec does not match playlist writer");
        let (item, play_item_index) = self.item_for_provenance(&frame.provenance)?;
        ensure!(frame.play_item_index == play_item_index && frame.clip_id == item.clip_id,
            "frame identity does not match its physical source provenance");
        frame.connection_condition = item.connection_condition;
        frame.assign_playlist_pts(&mut self.mapper)?;
        self.push_mapped_frame(frame)
    }

    fn item_for_provenance<'a>(
        &'a self,
        provenance: &FrameProvenance,
    ) -> Result<(&'a StreamPlaylistItem, usize)> {
        let source = provenance.physical_sources.first()
            .context("streamed frame has no physical source provenance")?;
        let play_item_index = source.play_item_index
            .context("streamed frame source has no PlayItem identity")?;
        let item = self.items.iter().find(|item|
            item.timing.play_item_index == play_item_index
        ).context("streamed frame belongs to a PlayItem outside this playlist")?;
        ensure!(source.clip_id.as_deref() == Some(item.clip_id.as_str()),
            "streamed frame clip identity does not match its PlayItem");
        Ok((item, play_item_index))
    }

    fn push_mapped_frame(&mut self, frame: StreamFrame) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot feed frames after playlist writer EOF");
        let pts = frame.pts_90khz_subticks
            .context("streamed frame has no trustworthy playlist PTS; refusing to trim by guess")?;
        if frame.pcm_decode_error.is_some() {
            self.report.pcm_decode_failure_count =
                self.report.pcm_decode_failure_count.saturating_add(1);
        }

        let item = self.items.iter().find(|item|
            item.timing.play_item_index == frame.play_item_index
        ).context("streamed frame PlayItem is absent from playlist metadata")?;
        let (in_pts, out_pts) = self.playlist_window(item)?;

        let mut decisions = Vec::new();
        if self.window.as_ref().is_some_and(|window|
            frame.play_item_index != window.play_item_index
        ) {
            decisions.extend(self.finish_window()?);
        }

        if self.window.is_none() {
            self.window = Some(WindowState {
                play_item_index: frame.play_item_index,
                start_candidate: None,
                started: false,
                last_eligible: None,
                ended: false,
                eligible_count: 0,
                previous_pts: None,
            });
        }

        let window = self.window.as_mut().expect("window was initialized");
        ensure!(frame.play_item_index == window.play_item_index,
            "streamed PlayItem order changed without finalising the previous window");
        if let Some(previous) = window.previous_pts {
            ensure!(pts >= previous,
                "non-monotonic streamed PTS in PlayItem {}: {} follows {}",
                frame.play_item_index, pts, previous);
        }
        window.previous_pts = Some(pts);

        if !window.ended {
            if !window.started {
                if pts <= in_pts {
                    window.start_candidate = Some(frame);
                } else {
                    window.started = true;
                    if let Some(candidate) = window.start_candidate.take() {
                        window.eligible_count += 1;
                        window.last_eligible = Some(candidate);
                    }
                    self.accept_window_frame(frame, out_pts, &mut decisions)?;
                }
            } else {
                self.accept_window_frame(frame, out_pts, &mut decisions)?;
            }
        }

        self.update_pending_high_water();
        Ok(decisions)
    }

    fn accept_window_frame(
        &mut self,
        frame: StreamFrame,
        out_pts: i64,
        decisions: &mut Vec<FrameSelectionDecision>,
    ) -> Result<()> {
        let pts = frame.pts_90khz_subticks.expect("mapped PTS checked by caller");
        if pts <= out_pts {
            let previous = self.window.as_mut()
                .expect("window exists")
                .last_eligible.take();
            if let Some(previous) = previous {
                decisions.extend(self.queue_frame(previous)?);
            }
            let window = self.window.as_mut().expect("window exists");
            window.last_eligible = Some(frame);
            window.eligible_count += 1;
        } else {
            let last = self.window.as_mut()
                .expect("window exists")
                .last_eligible.take();
            if let Some(last) = last {
                decisions.extend(self.queue_frame(last)?);
            }
            self.window.as_mut().expect("window exists").ended = true;
        }
        Ok(())
    }

    fn finish_window(&mut self) -> Result<Vec<FrameSelectionDecision>> {
        let Some(mut window) = self.window.take() else { return Ok(Vec::new()); };
        if !window.started {
            if let Some(candidate) = window.start_candidate.take() {
                window.last_eligible = Some(candidate);
                window.eligible_count += 1;
            }
        }
        ensure!(window.eligible_count >= 2,
            "PlayItem {} has only {} frame(s) in its streamed IN/OUT window; at least two are required",
            window.play_item_index, window.eligible_count);
        let mut decisions = Vec::new();
        if let Some(last) = window.last_eligible.take() {
            decisions.extend(self.queue_frame(last)?);
        }
        Ok(decisions)
    }

    fn queue_frame(&mut self, frame: StreamFrame) -> Result<Vec<FrameSelectionDecision>> {
        let writer = &mut self.writer;
        let report = &mut self.report;
        let decisions = self.queue.push(frame, |selected| {
            writer.write_all(&selected.compressed_bytes)
                .context("writing selected streamed playlist frame")?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.output_bytes = report.output_bytes
                .checked_add(selected.compressed_bytes.len() as u64)
                .context("streamed playlist output byte count overflow")?;
            Ok(())
        })?;
        self.report.dropped_frame_count = self.report.dropped_frame_count
            .saturating_add(decisions.iter().filter(|decision|
                decision.disposition == FrameDisposition::Dropped
            ).count());
        Ok(decisions)
    }

    fn playlist_window(&self, item: &StreamPlaylistItem) -> Result<(i64, i64)> {
        let position = self.items.iter().position(|candidate|
            candidate.timing.play_item_index == item.timing.play_item_index
        ).context("PlayItem is absent from streaming playlist")?;
        let scale = i128::from(crate::PTS_SUBTICKS_PER_TICK);
        let base: i128 = self.items[..position].iter().map(|previous|
            i128::from(previous.timing.out_time_45khz - previous.timing.in_time_45khz)
                * 2 * scale
        ).sum();
        let start = base;
        let end = base + i128::from(item.timing.out_time_45khz - item.timing.in_time_45khz)
            * 2 * scale;
        Ok((
            i64::try_from(start).context("playlist IN window exceeds signed PTS range")?,
            i64::try_from(end).context("playlist OUT window exceeds signed PTS range")?,
        ))
    }

    fn update_pending_high_water(&mut self) {
        let window_frames = self.window.as_ref().map_or(0, |window|
            usize::from(window.start_candidate.is_some())
                + usize::from(window.last_eligible.is_some())
        );
        let window_bytes = self.window.as_ref().map_or(0, |window|
            window.start_candidate.as_ref().map_or(0, |frame| frame.compressed_bytes.len())
                + window.last_eligible.as_ref().map_or(0, |frame| frame.compressed_bytes.len())
        );
        self.report.max_pending_frames = self.report.max_pending_frames.max(
            window_frames + self.queue.pending_frame_count()
        );
        self.report.max_pending_payload_bytes = self.report.max_pending_payload_bytes.max(
            window_bytes + self.queue.pending_payload_bytes()
        );
    }

    pub fn finish(&mut self) -> Result<PlaylistStreamWriterReport> {
        ensure!(!self.finished, "playlist stream writer was already finalised");
        self.finished = true;
        self.finish_window()?;
        let writer = &mut self.writer;
        let report = &mut self.report;
        let final_decision = self.queue.finish(|selected| {
            writer.write_all(&selected.compressed_bytes)
                .context("writing final streamed playlist frame")?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.output_bytes = report.output_bytes
                .checked_add(selected.compressed_bytes.len() as u64)
                .context("final streamed playlist output byte count overflow")?;
            Ok(())
        })?;
        if final_decision.is_some_and(|decision|
            decision.disposition == FrameDisposition::Dropped
        ) {
            self.report.dropped_frame_count = self.report.dropped_frame_count.saturating_add(1);
        }
        self.update_pending_high_water();
        Ok(self.report.clone())
    }

    pub fn report(&self) -> &PlaylistStreamWriterReport {
        &self.report
    }

    pub fn into_inner(self) -> Result<W> {
        ensure!(self.finished, "finish playlist stream writer before retrieving output");
        ensure!(self.queue.pending_frame_count() == 0,
            "playlist stream writer still has an undecided boundary frame");
        Ok(self.writer)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn frame(item: usize, index: usize, raw_pts: i64) -> StreamFrame {
        let clip_id = format!("clip-{item}");
        let offset = (item as u64) * 10_000 + (index as u64) * 2;
        let bytes = vec![item as u8, index as u8];
        let end = offset + bytes.len() as u64;
        StreamFrame {
            codec: StreamCodec::TrueHd,
            play_item_index: item,
            clip_id: clip_id.clone(),
            connection_condition: Some(5),
            source_offset: offset,
            pts_90khz_subticks: None,
            duration_90khz_subticks: Some(20 * crate::PTS_SUBTICKS_PER_TICK),
            major_sync: Some(true),
            pcm: None,
            pcm_decode_error: None,
            provenance: FrameProvenance {
                elementary_start: offset,
                elementary_end: end,
                pes_anchors: vec![PesFrameAnchor {
                    index: index as u64,
                    elementary_start: offset,
                    pts_90khz: Some(raw_pts as u64),
                    pts_unwrapped_90khz: Some(raw_pts),
                }],
                physical_sources: vec![PhysicalSourceSpan {
                    elementary_start: offset,
                    elementary_end: end,
                    segment_index: item - 1,
                    path: format!("{item:05}.m2ts"),
                    play_item_index: Some(item),
                    clip_id: Some(clip_id),
                    source_byte_start: offset,
                    source_byte_end: end,
                }],
            },
            compressed_bytes: bytes,
        }
    }

    fn playlist_items() -> Vec<StreamPlaylistItem> {
        vec![
            StreamPlaylistItem {
                timing: PlayItemTiming {
                    play_item_index: 1,
                    in_time_45khz: 0,
                    out_time_45khz: 100,
                },
                clip_id: "clip-1".into(),
                connection_condition: Some(5),
            },
            StreamPlaylistItem {
                timing: PlayItemTiming {
                    play_item_index: 2,
                    in_time_45khz: 0,
                    out_time_45khz: 100,
                },
                clip_id: "clip-2".into(),
                connection_condition: Some(5),
            },
        ]
    }

    #[test]
    fn trims_each_playitem_online_and_writes_selected_frames_in_playlist_order() {
        let mut writer = PlaylistStreamWriter::new(
            StreamCodec::TrueHd, playlist_items(), Vec::new(),
        ).unwrap();

        for item in 1..=2 {
            for index in 0..=11 {
                writer.push_frame(frame(item, index, index as i64 * 20)).unwrap();
            }
        }
        let report = writer.finish().unwrap();
        let output = writer.into_inner().unwrap();

        assert_eq!(report.selected_frame_count, 22);
        assert_eq!(report.dropped_frame_count, 0);
        assert_eq!(output.len(), 44);
        assert_eq!(report.max_pending_frames, 2);
        assert!(report.max_pending_payload_bytes <= 4);
        assert_eq!(
            output.chunks_exact(2).map(|bytes| (bytes[0], bytes[1])).collect::<Vec<_>>(),
            (1u8..=2).flat_map(|item| (0u8..=10).map(move |index| (item, index))).collect::<Vec<_>>()
        );
    }

    #[test]
    fn refuses_to_guess_when_a_frame_has_no_exact_or_propagated_playlist_pts() {
        let mut writer = PlaylistStreamWriter::new(
            StreamCodec::TrueHd, playlist_items(), Vec::new(),
        ).unwrap();
        let mut unknown = frame(1, 0, 0);
        unknown.provenance.pes_anchors.clear();
        assert!(writer.push_frame(unknown).is_err());
    }

    #[test]
    fn rejects_non_monotonic_pts_within_a_playitem() {
        let mut writer = PlaylistStreamWriter::new(
            StreamCodec::TrueHd, playlist_items(), Vec::new(),
        ).unwrap();
        writer.push_frame(frame(1, 0, 20)).unwrap();
        assert!(writer.push_frame(frame(1, 1, 10)).is_err());
    }
}
