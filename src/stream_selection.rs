//! Bounded, playlist-order boundary selection for live compressed frames.
//!
//! One frame per codec is retained: the latest frame from the current PlayItem.
//! When the next PlayItem's first frame arrives, the pair is evaluated and the
//! outgoing frame is either emitted or dropped. There is no PTS sort and no
//! same-PTS duplicate inference.

use anyhow::{ensure, Result};

use crate::{
    Ac3Candidate, FrameProvenance, TrueHdAccessUnit,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodec {
    TrueHd,
    Ac3,
}

/// Interleaved sample-major PCM used only for the boundary comparison. The
/// vector is compact frame evidence, not a retained decoder history.
#[derive(Debug, Clone, PartialEq)]
pub struct PcmFrame {
    pub sample_rate_hz: u32,
    pub channel_count: usize,
    pub samples: Vec<f64>,
}

impl PcmFrame {
    pub fn from_truehd(
        samples: &[[i32; 16]],
        sample_rate_hz: u32,
        channel_count: usize,
    ) -> Result<Self> {
        ensure!(channel_count > 0 && channel_count <= 16,
            "TrueHD PCM channel count must be in 1..=16");
        let mut output = Vec::with_capacity(samples.len() * channel_count);
        for sample in samples {
            output.extend(sample[..channel_count].iter().map(|value| *value as f64));
        }
        Ok(Self { sample_rate_hz, channel_count, samples: output })
    }

    pub fn from_planar_f32(
        channels: &[Vec<f32>],
        sample_rate_hz: u32,
    ) -> Result<Self> {
        ensure!(!channels.is_empty(), "PCM frame has no channels");
        let sample_count = channels[0].len();
        ensure!(sample_count > 0 && channels.iter().all(|channel| channel.len() == sample_count),
            "PCM channels must have equal, nonzero sample counts");
        let mut samples = Vec::with_capacity(sample_count * channels.len());
        for sample_index in 0..sample_count {
            for channel in channels {
                samples.push(channel[sample_index] as f64);
            }
        }
        Ok(Self { sample_rate_hz, channel_count: channels.len(), samples })
    }
}

#[derive(Debug, Clone)]
pub struct StreamFrame {
    pub codec: StreamCodec,
    pub play_item_index: usize,
    pub clip_id: String,
    /// Connection condition belonging to this frame's PlayItem.
    pub connection_condition: Option<u8>,
    pub source_offset: u64,
    pub pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: Option<i64>,
    /// TrueHD only. Unknown remains None and therefore cannot authorise a drop.
    pub major_sync: Option<bool>,
    pub pcm: Option<PcmFrame>,
    pub provenance: FrameProvenance,
    /// Copied only for the one pending boundary frame; emitted bytes are released.
    pub compressed_bytes: Vec<u8>,
}

impl StreamFrame {
    pub fn from_truehd(
        au: TrueHdAccessUnit<'_>,
        provenance: FrameProvenance,
        play_item_index: usize,
        clip_id: impl Into<String>,
        connection_condition: Option<u8>,
        pts_90khz_subticks: Option<i64>,
    ) -> Result<Self> {
        let pcm = match (au.pcm_samples, au.sample_rate_hz, au.channel_count) {
            (Some(samples), Some(rate), Some(channels)) =>
                Some(PcmFrame::from_truehd(samples, rate, channels)?),
            _ => None,
        };
        let duration = match (au.decoded_samples, au.sample_rate_hz) {
            (Some(samples), Some(rate)) =>
                Some(crate::frame_duration_90khz_subticks(samples as u32, rate)?),
            _ => None,
        };
        Ok(Self {
            codec: StreamCodec::TrueHd,
            play_item_index,
            clip_id: clip_id.into(),
            connection_condition,
            source_offset: provenance.elementary_start,
            pts_90khz_subticks,
            duration_90khz_subticks: duration,
            major_sync: Some(au.major_sync),
            pcm,
            provenance,
            compressed_bytes: au.bytes.to_vec(),
        })
    }

    pub fn from_ac3(
        candidate: &Ac3Candidate,
        bytes: &[u8],
        provenance: FrameProvenance,
        play_item_index: usize,
        clip_id: impl Into<String>,
        connection_condition: Option<u8>,
        pts_90khz_subticks: Option<i64>,
        pcm: Option<PcmFrame>,
    ) -> Result<Self> {
        ensure!(candidate.crc_valid(), "cannot queue an AC-3 frame without both valid CRC regions");
        ensure!(candidate.header.frame_size_bytes == bytes.len(),
            "AC-3 frame byte count does not match its parsed syncframe size");
        let duration = crate::frame_duration_90khz_subticks(
            candidate.header.samples_per_frame as u32,
            candidate.header.sample_rate_hz,
        )?;
        Ok(Self {
            codec: StreamCodec::Ac3,
            play_item_index,
            clip_id: clip_id.into(),
            connection_condition,
            source_offset: provenance.elementary_start,
            pts_90khz_subticks,
            duration_90khz_subticks: Some(duration),
            major_sync: None,
            pcm,
            provenance,
            compressed_bytes: bytes.to_vec(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDisposition {
    Kept,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSelectionDecision {
    pub codec: StreamCodec,
    pub play_item_index: usize,
    pub source_offset: u64,
    pub disposition: FrameDisposition,
    pub reason: &'static str,
}

fn pcm_duplicate_match(a: &PcmFrame, b: &PcmFrame) -> bool {
    if a.sample_rate_hz != b.sample_rate_hz
        || a.channel_count == 0
        || a.channel_count != b.channel_count
        || a.samples.is_empty()
        || a.samples.len() != b.samples.len()
        || a.samples.len() % a.channel_count != 0
    {
        return false;
    }
    let n = a.samples.len() as f64;
    let mean_a = a.samples.iter().sum::<f64>() / n;
    let mean_b = b.samples.iter().sum::<f64>() / n;
    let mut diff_sq = 0.0;
    let mut energy_a = 0.0;
    let mut covariance = 0.0;
    let mut variance_a = 0.0;
    let mut variance_b = 0.0;
    for (&left, &right) in a.samples.iter().zip(&b.samples) {
        let difference = left - right;
        let centred_a = left - mean_a;
        let centred_b = right - mean_b;
        diff_sq += difference * difference;
        energy_a += left * left;
        covariance += centred_a * centred_b;
        variance_a += centred_a * centred_a;
        variance_b += centred_b * centred_b;
    }
    if energy_a == 0.0 || variance_a == 0.0 || variance_b == 0.0 {
        return false;
    }
    let relative_rms = (diff_sq / n).sqrt() / (energy_a / n).sqrt();
    let correlation = covariance / (variance_a * variance_b).sqrt();
    relative_rms.is_finite() && correlation.is_finite()
        && relative_rms < 0.001 && correlation > 0.999
}

/// One-frame look-behind selector. Feed frames in existing PlayItem/frame order;
/// it never sorts by PTS. The emit callback receives selected compressed frames
/// in exactly that order.
pub struct BoundaryFrameQueue {
    codec: StreamCodec,
    current_play_item: Option<usize>,
    pending: Option<StreamFrame>,
    max_pending_frames: usize,
}

impl BoundaryFrameQueue {
    pub fn new(codec: StreamCodec) -> Self {
        Self { codec, current_play_item: None, pending: None, max_pending_frames: 0 }
    }

    pub fn pending_frame_count(&self) -> usize {
        usize::from(self.pending.is_some())
    }

    pub fn pending_payload_bytes(&self) -> usize {
        self.pending.as_ref().map(|frame| frame.compressed_bytes.len()).unwrap_or(0)
    }

    pub fn max_pending_frames_observed(&self) -> usize {
        self.max_pending_frames
    }

    /// Feed one completed frame. Any frame that is no longer a boundary
    /// candidate is emitted immediately. At a PlayItem transition, compare only
    /// the outgoing final frame with the incoming first frame.
    pub fn push<F>(
        &mut self,
        frame: StreamFrame,
        mut emit: F,
    ) -> Result<Vec<FrameSelectionDecision>>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        ensure!(frame.codec == self.codec, "frame codec does not match boundary queue");
        let mut decisions = Vec::new();

        match self.current_play_item {
            None => {
                self.current_play_item = Some(frame.play_item_index);
                self.pending = Some(frame);
            }
            Some(current) if frame.play_item_index == current => {
                if let Some(previous) = self.pending.take() {
                    decisions.push(decision(&previous, FrameDisposition::Kept, "not_the_outgoing_boundary_frame"));
                    emit(previous)?;
                }
                self.pending = Some(frame);
            }
            Some(current) => {
                let incoming_item = frame.play_item_index;
                ensure!(incoming_item > current,
                    "streamed PlayItem order moved backwards from {current} to {incoming_item}");
                let adjacent = incoming_item == current + 1;
                if let Some(outgoing) = self.pending.take() {
                    let boundary_condition = frame.connection_condition
                        .is_some_and(|condition| matches!(condition, 5 | 6));
                    let distinct_pts = outgoing.pts_90khz_subticks
                        .zip(frame.pts_90khz_subticks)
                        .is_some_and(|(out_pts, in_pts)| out_pts != in_pts);
                    let duplicate = adjacent && boundary_condition && distinct_pts
                        && outgoing.pcm.as_ref().zip(frame.pcm.as_ref())
                            .is_some_and(|(a, b)| pcm_duplicate_match(a, b));

                    let (drop_outgoing, drop_incoming, reason) = if !adjacent {
                        (false, false, "non_adjacent_playitem_boundary")
                    } else if !boundary_condition {
                        (false, false, "unsupported_or_unknown_connection_condition")
                    } else if !distinct_pts {
                        (false, false, "presentation_pts_not_distinct_or_unavailable")
                    } else if !duplicate {
                        (false, false, "pcm_duplicate_not_confirmed")
                    } else {
                        match self.codec {
                            StreamCodec::Ac3 => (true, false, "drop_outgoing_confirmed_pcm_duplicate"),
                            StreamCodec::TrueHd => match (outgoing.major_sync, frame.major_sync) {
                                (Some(false), _) => (true, false, "drop_outgoing_minor_sync_duplicate"),
                                (Some(true), Some(false)) => (false, true, "drop_incoming_minor_sync_duplicate"),
                                _ => (false, false, "retain_both_major_sync_or_unknown"),
                            },
                        }
                    };

                    if drop_outgoing {
                        decisions.push(decision(&outgoing, FrameDisposition::Dropped, reason));
                    } else {
                        decisions.push(decision(&outgoing, FrameDisposition::Kept, reason));
                        emit(outgoing)?;
                    }
                    if drop_incoming {
                        decisions.push(decision(&frame, FrameDisposition::Dropped, reason));
                    } else {
                        self.pending = Some(frame);
                    }
                } else {
                    self.pending = Some(frame);
                }
                self.current_play_item = Some(incoming_item);
            }
        }
        self.max_pending_frames = self.max_pending_frames.max(self.pending_frame_count());
        ensure!(self.pending_frame_count() <= 1, "boundary queue exceeded its one-frame bound");
        Ok(decisions)
    }

    /// Flush the final undecided frame at logical playlist EOF.
    pub fn finish<F>(&mut self, mut emit: F) -> Result<Option<FrameSelectionDecision>>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        if let Some(frame) = self.pending.take() {
            let result = decision(&frame, FrameDisposition::Kept, "logical_eof_no_incoming_boundary");
            emit(frame)?;
            Ok(Some(result))
        } else {
            Ok(None)
        }
    }
}

fn decision(
    frame: &StreamFrame,
    disposition: FrameDisposition,
    reason: &'static str,
) -> FrameSelectionDecision {
    FrameSelectionDecision {
        codec: frame.codec,
        play_item_index: frame.play_item_index,
        source_offset: frame.source_offset,
        disposition,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[f64]) -> PcmFrame {
        PcmFrame { sample_rate_hz: 48_000, channel_count: 1, samples: samples.to_vec() }
    }

    fn frame(
        codec: StreamCodec,
        item: usize,
        source_offset: u64,
        pts: i64,
        major_sync: Option<bool>,
        samples: &[f64],
    ) -> StreamFrame {
        StreamFrame {
            codec,
            play_item_index: item,
            clip_id: format!("clip-{item}"),
            connection_condition: Some(5),
            source_offset,
            pts_90khz_subticks: Some(pts),
            duration_90khz_subticks: Some(1),
            major_sync,
            pcm: Some(pcm(samples)),
            provenance: FrameProvenance {
                elementary_start: source_offset,
                elementary_end: source_offset + 4,
                ..FrameProvenance::default()
            },
            compressed_bytes: vec![source_offset as u8; 4],
        }
    }

    #[test]
    fn queue_retains_only_one_frame_and_emits_in_playlist_order() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 0, Some(false), &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        queue.push(frame(StreamCodec::TrueHd, 0, 4, 1, Some(false), &[3.0, 4.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(emitted, vec![0]);
        assert_eq!(queue.pending_frame_count(), 1);
        assert_eq!(queue.pending_payload_bytes(), 4);
        assert_eq!(queue.max_pending_frames_observed(), 1);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4]);
    }

    #[test]
    fn truehd_drops_outgoing_minor_copy_only_with_distinct_pts_and_pcm_match() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(false), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::TrueHd, 1, 4, 20, Some(true), &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert_eq!(decisions[0].reason, "drop_outgoing_minor_sync_duplicate");
        assert!(emitted.is_empty());
        assert_eq!(queue.pending_frame_count(), 1);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![4]);
    }

    #[test]
    fn truehd_keeps_outgoing_major_and_drops_incoming_minor_duplicate() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(true), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::TrueHd, 1, 4, 20, Some(false), &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].disposition, FrameDisposition::Dropped);
        assert_eq!(emitted, vec![0]);
        assert_eq!(queue.pending_frame_count(), 0);
    }

    #[test]
    fn unknown_major_sync_retains_both_matching_copies() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, None, &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::TrueHd, 1, 4, 20, Some(false), &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(queue.pending_frame_count(), 1);
        assert_eq!(emitted, vec![0]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4]);
    }

    #[test]
    fn same_pts_never_triggers_pcm_duplicate_removal() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(false), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::TrueHd, 1, 4, 10, Some(false), &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[0].reason, "presentation_pts_not_distinct_or_unavailable");
        assert_eq!(emitted, vec![0]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4]);
    }

    #[test]
    fn ac3_drops_outgoing_duplicate_without_major_sync_restriction() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::Ac3);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::Ac3, 0, 0, 10, None, &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::Ac3, 1, 4, 20, None, &[1.0, 2.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert_eq!(decisions[0].reason, "drop_outgoing_confirmed_pcm_duplicate");
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![4]);
    }

    #[test]
    fn pcm_mismatch_retains_both_frames() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::Ac3);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::Ac3, 0, 0, 10, None, &[1.0, 2.0]), |_| Ok(())).unwrap();
        let decisions = queue.push(frame(StreamCodec::Ac3, 1, 4, 20, None, &[8.0, 9.0]), |f| {
            emitted.push(f.source_offset); Ok(())
        }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[0].reason, "pcm_duplicate_not_confirmed");
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4]);
    }
}
