//! Bounded, playlist-order boundary selection for live compressed frames.
//! TrueHD duplicate-time decisions are evaluated at eligible PlayItem joins.
//! This selector preserves original AU payloads unchanged.
//! Selection remains streaming and bounded.
//! Diagnostics reuse this selector rather than reimplementing its decisions.
//!
//! One frame per codec is retained: the latest frame from the current PlayItem.
//! When the next PlayItem's first frame arrives, the pair is evaluated and the
//! outgoing frame is either emitted or dropped. PTS is diagnostic/timeline
//! metadata only; it is not a prerequisite for PCM-confirmed boundary removal.

use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, io::Write};

use crate::{
    Ac3Candidate, FrameProvenance, TrueHdAccessUnit,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamCodec {
    TrueHd,
    Ac3,
}

/// Boundary-matching algorithm selected for both processing and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FrameMatchingStrategy {
    Pcm,
    OutputTiming,
    /// Extract every MPLS-eligible frame without duplicate detection or removal.
    None,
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
    /// TrueHD AU input clock copied from the parsed syntax; absent for AC-3.
    pub truehd_filtered_offset: Option<usize>,
    pub truehd_initial_timestamp_prefix: bool,
    pub truehd_input_timing_16: Option<u16>,
    pub truehd_restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub truehd_restart_lossless_checks: Vec<crate::truehd_stream::TrueHdRestartLosslessCheck>,
    /// Outgoing AU's stored check bytes, attached to the incoming branch AU for diagnostics.
    pub truehd_boundary_outgoing_lossless_checks: Vec<crate::truehd_stream::TrueHdRestartLosslessCheck>,
    /// Effective 16-bit output clock; minor-sync values are inferred from the
    /// preceding major-sync restart clock and decoded sample count.
    pub truehd_effective_output_timing_16: Option<u16>,
    pub parser_branch_advance_samples: Option<usize>,
    pub parser_branch_valid: Option<bool>,
    pub parser_branch_failed_conditions: Vec<String>,
    /// Native truehd decoder duplicate-time flag; None means no valid decode result.
    pub truehd_decoder_duplicate: Option<bool>,
    pub ac3_header: Option<crate::audio_split::Ac3FrameHeader>,
    pub ac3_frame_complete: Option<bool>,
    pub ac3_crc1_valid: Option<bool>,
    pub ac3_crc2_valid: Option<bool>,
    pub major_sync: Option<bool>,
    pub pcm: Option<PcmFrame>,
    pub pcm_decode_error: Option<String>,
    pub provenance: FrameProvenance,
    /// Copied only for the one pending boundary frame; emitted bytes are released.
    pub compressed_bytes: Vec<u8>,
}

fn validate_frame_provenance(provenance: &FrameProvenance, byte_len: usize, play_item_index: usize) -> Result<()> {
    ensure!(
        provenance.elementary_end.checked_sub(provenance.elementary_start) == Some(byte_len as u64),
        "frame provenance byte range does not match compressed payload length"
    );
    if let Some(source_item) = provenance.physical_sources.first()
        .and_then(|span| span.play_item_index)
    {
        ensure!(source_item == play_item_index,
            "frame PlayItem identity does not match its first physical source span");
    }
    if !provenance.physical_sources.is_empty() {
        let mut covered_until = provenance.elementary_start;
        for span in &provenance.physical_sources {
            ensure!(span.elementary_start == covered_until,
                "physical frame provenance has a gap or overlap at byte {covered_until}");
            ensure!(span.elementary_end > span.elementary_start
                && span.source_byte_end.checked_sub(span.source_byte_start)
                    == Some(span.elementary_end - span.elementary_start),
                "physical frame provenance has an invalid byte range");
            covered_until = span.elementary_end;
        }
        ensure!(covered_until == provenance.elementary_end,
            "physical frame provenance does not cover the complete compressed frame");
    }
    Ok(())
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
        Self::from_truehd_with_pcm(
            au, provenance, play_item_index, clip_id, connection_condition,
            pts_90khz_subticks, true,
        )
    }

    /// Build a frame without materialising PCM comparison data. Used by
    /// strategies that do not perform PCM duplicate matching.
    pub fn from_truehd_without_pcm(
        au: TrueHdAccessUnit<'_>,
        provenance: FrameProvenance,
        play_item_index: usize,
        clip_id: impl Into<String>,
        connection_condition: Option<u8>,
        pts_90khz_subticks: Option<i64>,
    ) -> Result<Self> {
        Self::from_truehd_with_pcm(
            au, provenance, play_item_index, clip_id, connection_condition,
            pts_90khz_subticks, false,
        )
    }

    fn from_truehd_with_pcm(
        au: TrueHdAccessUnit<'_>,
        provenance: FrameProvenance,
        play_item_index: usize,
        clip_id: impl Into<String>,
        connection_condition: Option<u8>,
        pts_90khz_subticks: Option<i64>,
        include_pcm: bool,
    ) -> Result<Self> {
        validate_frame_provenance(&provenance, au.bytes.len(), play_item_index)?;
        let pcm = if include_pcm {
            match (au.pcm_samples, au.sample_rate_hz, au.channel_count) {
                (Some(samples), Some(rate), Some(channels)) =>
                    Some(PcmFrame::from_truehd(samples, rate, channels)?),
                _ => None,
            }
        } else {
            None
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
            truehd_filtered_offset: Some(au.offset),
            truehd_initial_timestamp_prefix: au.initial_timestamp_prefix,
            truehd_input_timing_16: au.input_timing_16,
            truehd_restart_output_timings: au.restart_output_timings,
            truehd_restart_lossless_checks: au.restart_lossless_checks,
            truehd_boundary_outgoing_lossless_checks: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: au.parser_branch_advance_samples,
            parser_branch_valid: au.parser_branch_valid,
            parser_branch_failed_conditions: au.parser_branch_failed_conditions,
            truehd_decoder_duplicate: au.decoder_duplicate,
            ac3_header: None,
            ac3_frame_complete: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
            major_sync: Some(au.major_sync),
            pcm,
            pcm_decode_error: None,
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
        validate_frame_provenance(&provenance, bytes.len(), play_item_index)?;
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
            truehd_filtered_offset: None,
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: None,
            truehd_restart_output_timings: Vec::new(),
            truehd_restart_lossless_checks: Vec::new(),
            truehd_boundary_outgoing_lossless_checks: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            ac3_header: Some(candidate.header),
            ac3_frame_complete: Some(candidate.complete),
            ac3_crc1_valid: candidate.crc1_valid,
            ac3_crc2_valid: candidate.crc2_valid,
            major_sync: None,
            pcm,
            pcm_decode_error: None,
            provenance,
            compressed_bytes: bytes.to_vec(),
        })
    }

    /// Decode this CRC-valid frame with a fresh decoder, matching the existing
    /// boundary-analysis semantics. Decode failures remain diagnostic evidence
    /// and disable duplicate removal for this frame rather than aborting output.
    pub fn from_ac3_with_native_pcm(
        candidate: &Ac3Candidate,
        bytes: &[u8],
        provenance: FrameProvenance,
        play_item_index: usize,
        clip_id: impl Into<String>,
        connection_condition: Option<u8>,
        pts_90khz_subticks: Option<i64>,
    ) -> Result<Self> {
        let (pcm, decode_error) = match filmcraft_ac3::Decoder::new().decode(bytes) {
            Ok(decoded) => match PcmFrame::from_planar_f32(
                &decoded.channels, candidate.header.sample_rate_hz,
            ) {
                Ok(pcm) => (Some(pcm), None),
                Err(error) => (None, Some(error.to_string())),
            },
            Err(error) => (None, Some(error.to_string())),
        };
        let mut frame = Self::from_ac3(
            candidate, bytes, provenance, play_item_index, clip_id,
            connection_condition, pts_90khz_subticks, pcm,
        )?;
        frame.pcm_decode_error = decode_error;
        Ok(frame)
    }
}

/// MPLS timing information for one PlayItem. Indices use the same identity
/// carried by SegmentedSource/FrameProvenance (normally one-based MPLS indices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayItemTiming {
    pub play_item_index: usize,
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
}

/// Converts exact clip-local PES PTS anchors into concatenated playlist time and
/// propagates frame durations only while the timing chain remains trustworthy.
pub struct PlaylistPtsMapper {
    timings: Vec<PlayItemTiming>,
    playlist_bases: Vec<i128>,
    positions: HashMap<usize, usize>,
    next_playlist_pts: Option<i64>,
    last_play_item: Option<usize>,
}

impl PlaylistPtsMapper {
    pub fn new(timings: Vec<PlayItemTiming>) -> Result<Self> {
        ensure!(!timings.is_empty(), "playlist PTS mapper needs at least one PlayItem");
        let mut playlist_bases = Vec::with_capacity(timings.len());
        let mut positions = HashMap::with_capacity(timings.len());
        let mut base = 0i128;
        let mut previous_index = None;
        let scale = i128::from(crate::PTS_SUBTICKS_PER_TICK);
        for timing in &timings {
            ensure!(timing.out_time_45khz > timing.in_time_45khz,
                "PlayItem {} has a non-positive IN/OUT duration", timing.play_item_index);
            if let Some(previous) = previous_index {
                ensure!(timing.play_item_index > previous,
                    "playlist timing PlayItem indices must be strictly increasing");
            }
            positions.insert(timing.play_item_index, playlist_bases.len());
            playlist_bases.push(base);
            base += i128::from(timing.out_time_45khz - timing.in_time_45khz) * 2 * scale;
            previous_index = Some(timing.play_item_index);
        }
        Ok(Self {
            timings,
            playlist_bases,
            positions,
            next_playlist_pts: None,
            last_play_item: None,
        })
    }

    pub fn map_frame(
        &mut self,
        play_item_index: usize,
        duration_90khz_subticks: Option<i64>,
        provenance: &FrameProvenance,
    ) -> Result<Option<i64>> {
        self.map_frame_with_initial_prefix(
            play_item_index, duration_90khz_subticks, provenance, false,
        )
    }

    pub fn map_frame_with_initial_prefix(
        &mut self,
        play_item_index: usize,
        duration_90khz_subticks: Option<i64>,
        provenance: &FrameProvenance,
        initial_timestamp_prefix: bool,
    ) -> Result<Option<i64>> {
        let position = *self.positions.get(&play_item_index)
            .context("frame references a PlayItem absent from the playlist timing map")?;
        if let Some(previous) = self.last_play_item {
            ensure!(play_item_index >= previous,
                "playlist PTS mapping moved backwards from PlayItem {previous} to {play_item_index}");
            if play_item_index > previous + 1 {
                self.next_playlist_pts = None;
            }
        }

        let timing = self.timings[position];
        let scale = i128::from(crate::PTS_SUBTICKS_PER_TICK);
        let prefix_anchor = initial_timestamp_prefix.then(|| {
            provenance.initial_timestamp_prefix_anchor.as_ref()
                .and_then(|anchor| anchor.pts_unwrapped_90khz)
        }).flatten();
        let exact_anchor = prefix_anchor.or_else(|| provenance.exact_pes_start_anchor()
            .and_then(|anchor| anchor.pts_unwrapped_90khz));
        let mapped = if let Some(clip_pts_90khz) = exact_anchor {
            let clip_pts = i128::from(clip_pts_90khz) * scale;
            let in_pts = i128::from(timing.in_time_45khz) * 2 * scale;
            let playlist_pts = self.playlist_bases[position] + clip_pts - in_pts;
            Some(i64::try_from(playlist_pts)
                .context("exact PES anchor mapped outside playlist PTS range")?)
        } else {
            self.next_playlist_pts
        };

        self.next_playlist_pts = match (mapped, duration_90khz_subticks) {
            (Some(pts), Some(duration)) => {
                ensure!(duration > 0, "frame duration must be positive for PTS propagation");
                Some(pts.checked_add(duration)
                    .context("propagated playlist PTS overflow")?)
            }
            _ => None,
        };
        self.last_play_item = Some(play_item_index);
        Ok(mapped)
    }

    pub fn reset(&mut self) {
        self.next_playlist_pts = None;
        self.last_play_item = None;
    }
}

impl StreamFrame {
    /// Assign playlist-relative PTS from an exact PES-start anchor or the
    /// immediately preceding frame's known duration. Missing evidence remains
    /// None and therefore cannot trigger boundary duplicate removal.
    pub fn assign_playlist_pts(&mut self, mapper: &mut PlaylistPtsMapper) -> Result<()> {
        self.pts_90khz_subticks = mapper.map_frame_with_initial_prefix(
            self.play_item_index,
            self.duration_90khz_subticks,
            &self.provenance,
            self.truehd_initial_timestamp_prefix,
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameDisposition {
    Kept,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FrameSelectionDecision {
    pub codec: StreamCodec,
    pub play_item_index: usize,
    pub source_offset: u64,
    pub clip_id: String,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub physical_sources: Vec<crate::stream_processor::PhysicalSourceSpan>,
    pub disposition: FrameDisposition,
    /// TrueHD sync classification retained for diagnostics; absent for AC-3.
    pub major_sync: Option<bool>,
    /// Native TrueHD decoder duplicate-time flag; absent for AC-3 or failed decode.
    pub truehd_decoder_duplicate: Option<bool>,
    /// Raw timing evidence copied from the AU; it does not drive this decision.
    pub truehd_input_timing_16: Option<u16>,
    pub truehd_restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub truehd_restart_lossless_checks: Vec<crate::truehd_stream::TrueHdRestartLosslessCheck>,
    pub boundary_outgoing_restart_lossless_checks: Vec<crate::truehd_stream::TrueHdRestartLosslessCheck>,
    pub truehd_effective_output_timing_16: Option<u16>,
    pub duration_90khz_subticks: Option<i64>,
    /// True on the outgoing-side record, allowing one count per boundary.
    pub boundary_outgoing: bool,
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

/// Bounded playlist-order selector. TrueHD matching retains the outgoing
/// boundary AU and first incoming AU until the second incoming AU is available.
pub struct BoundaryFrameQueue {
    codec: StreamCodec,
    strategy: FrameMatchingStrategy,
    reverse_truehd_duplicate_drop: bool,
    current_play_item: Option<usize>,
    pending: Option<StreamFrame>,
    pending_truehd_boundary: Option<(Option<StreamFrame>, StreamFrame)>,
    max_pending_frames: usize,
    max_pending_payload_bytes: usize,
}

impl BoundaryFrameQueue {
    pub fn new(codec: StreamCodec) -> Self {
        Self::new_with_strategy(codec, FrameMatchingStrategy::Pcm)
    }

    pub fn new_with_strategy(codec: StreamCodec, strategy: FrameMatchingStrategy) -> Self {
        Self::new_with_strategy_and_reverse_drop(codec, strategy, false)
    }

    pub fn new_with_strategy_and_reverse_drop(
        codec: StreamCodec,
        strategy: FrameMatchingStrategy,
        reverse_truehd_duplicate_drop: bool,
    ) -> Self {
        Self {
            codec, strategy, reverse_truehd_duplicate_drop, current_play_item: None, pending: None,
            pending_truehd_boundary: None,
            max_pending_frames: 0, max_pending_payload_bytes: 0,
        }
    }

    pub fn pending_frame_count(&self) -> usize {
        self.pending.as_ref().map_or(0, |_| 1)
            + self.pending_truehd_boundary.as_ref().map_or(0, |_| 2)
    }

    pub fn pending_payload_bytes(&self) -> usize {
        self.pending.as_ref().map_or(0, |f| f.compressed_bytes.len())
            + self.pending_truehd_boundary.as_ref().map_or(0, |(outgoing, incoming)| {
                outgoing.as_ref().map_or(0, |f| f.compressed_bytes.len())
                    + incoming.compressed_bytes.len()
            })
    }

    pub fn max_pending_frames_observed(&self) -> usize {
        self.max_pending_frames
    }

    pub fn max_pending_payload_bytes_observed(&self) -> usize {
        self.max_pending_payload_bytes
    }

    fn record_pending_bound(&mut self) -> Result<()> {
        self.max_pending_frames = self.max_pending_frames.max(self.pending_frame_count());
        self.max_pending_payload_bytes = self.max_pending_payload_bytes.max(self.pending_payload_bytes());
        ensure!(self.pending_frame_count() <= 3,
            "boundary selector exceeded its three-AU lookahead bound");
        Ok(())
    }

    fn resolve_truehd_boundary<F>(
        &mut self,
        incoming_next: Option<&StreamFrame>,
        emit: &mut F,
        decisions: &mut Vec<FrameSelectionDecision>,
    ) -> Result<()>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        let Some((outgoing, mut incoming)) = self.pending_truehd_boundary.take() else {
            return Ok(());
        };
        let eligible = outgoing.as_ref().is_some_and(|outgoing| {
            incoming.play_item_index == outgoing.play_item_index + 1
                && incoming.connection_condition == Some(5)
        });
        let result = truehd_drop_decision(
            self.strategy, outgoing.as_ref(), &incoming, incoming_next, eligible,
            self.reverse_truehd_duplicate_drop,
        );
        if let Some(outgoing_frame) = outgoing.as_ref() {
            incoming.truehd_boundary_outgoing_lossless_checks =
                outgoing_frame.truehd_restart_lossless_checks.clone();
        }

        if let Some(outgoing) = outgoing {
            let mut selection = decision(
                &outgoing,
                if result.target == DropTarget::Outgoing { FrameDisposition::Dropped } else { FrameDisposition::Kept },
                result.reason,
            );
            selection.boundary_outgoing = true;
            if selection.disposition == FrameDisposition::Kept {
                emit(outgoing)?;
            }
            decisions.push(selection);
        }

        let incoming_dropped = result.target == DropTarget::Incoming;
        let incoming_selection = decision(
            &incoming,
            if incoming_dropped { FrameDisposition::Dropped } else { FrameDisposition::Kept },
            result.reason,
        );
        if !incoming_dropped {
            if incoming_next.is_none() {
                // If this PlayItem contains only one AU, it can still be the
                // outgoing AU at the following join.
                self.pending = Some(incoming);
            } else {
                emit(incoming)?;
            }
        }
        decisions.push(incoming_selection);
        Ok(())
    }

    /// Feed one completed AU in PlayItem order. TrueHD boundary decisions wait
    /// for one AU of lookahead in the incoming PlayItem; AC-3 decisions are made
    /// as soon as their evidence is available.
    pub fn push<F>(
        &mut self,
        frame: StreamFrame,
        mut emit: F,
    ) -> Result<Vec<FrameSelectionDecision>>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        ensure!(frame.codec == self.codec, "frame codec does not match boundary queue");

        if self.strategy == FrameMatchingStrategy::None {
            if let Some(current) = self.current_play_item {
                ensure!(frame.play_item_index >= current,
                    "streamed PlayItem order moved backwards from {current} to {}",
                    frame.play_item_index);
            }
            self.current_play_item = Some(frame.play_item_index);
            let selection = decision(&frame, FrameDisposition::Kept, "duplicate_matching_disabled");
            emit(frame)?;
            return Ok(vec![selection]);
        }

        let mut decisions = Vec::new();

        // Resolve the previous join when the next AU arrives. If it is the
        // second AU of the incoming PlayItem, its major-sync flag is the n+1
        // evidence required by the PCM policy. If a new PlayItem starts first,
        // the missing n+1 evidence is treated as "not major-sync".
        if let Some((_, incoming)) = self.pending_truehd_boundary.as_ref() {
            if frame.play_item_index == incoming.play_item_index {
                self.max_pending_frames = self.max_pending_frames.max(self.pending_frame_count() + 1);
                self.max_pending_payload_bytes = self.max_pending_payload_bytes.max(
                    self.pending_payload_bytes().saturating_add(frame.compressed_bytes.len())
                );
                ensure!(self.pending_frame_count() + 1 <= 3,
                    "TrueHD PCM selector exceeded its three-AU boundary lookahead");
                self.resolve_truehd_boundary(Some(&frame), &mut emit, &mut decisions)?;
                self.pending = Some(frame);
                self.record_pending_bound()?;
                return Ok(decisions);
            }
            ensure!(frame.play_item_index > incoming.play_item_index,
                "streamed PlayItem order moved backwards from {} to {}",
                incoming.play_item_index, frame.play_item_index);
            self.resolve_truehd_boundary(None, &mut emit, &mut decisions)?;
        }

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
                let eligible = adjacent && frame.connection_condition == Some(5);
                let outgoing = self.pending.take();

                if self.codec == StreamCodec::TrueHd
                    && eligible
                    && outgoing.is_some()
                {
                    self.pending_truehd_boundary = Some((outgoing, frame));
                    self.current_play_item = Some(incoming_item);
                    self.record_pending_bound()?;
                    return Ok(decisions);
                }

                let result = match self.codec {
                    StreamCodec::TrueHd => truehd_drop_decision(
                        self.strategy, outgoing.as_ref(), &frame, None, eligible,
                        self.reverse_truehd_duplicate_drop,
                    ),
                    StreamCodec::Ac3 => ac3_drop_decision(
                        self.strategy, outgoing.as_ref(), &frame, eligible,
                    ),
                };

                if let Some(outgoing) = outgoing {
                    let mut outgoing_selection = decision(
                        &outgoing,
                        if result.target == DropTarget::Outgoing { FrameDisposition::Dropped } else { FrameDisposition::Kept },
                        result.reason,
                    );
                    outgoing_selection.boundary_outgoing = true;
                    if outgoing_selection.disposition == FrameDisposition::Kept {
                        emit(outgoing)?;
                    }
                    decisions.push(outgoing_selection);
                }

                let incoming_dropped = result.target == DropTarget::Incoming;
                let incoming_selection = decision(
                    &frame,
                    if incoming_dropped { FrameDisposition::Dropped } else { FrameDisposition::Kept },
                    result.reason,
                );
                if !incoming_dropped {
                    self.pending = Some(frame);
                }
                decisions.push(incoming_selection);
                self.current_play_item = Some(incoming_item);
            }
        }
        self.record_pending_bound()?;
        Ok(decisions)
    }

    /// Flush all undecided AUs at logical playlist EOF.
    pub fn finish_decisions<F>(&mut self, mut emit: F) -> Result<Vec<FrameSelectionDecision>>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        let mut decisions = Vec::new();
        let boundary_was_resolved = self.pending_truehd_boundary.is_some();
        if boundary_was_resolved {
            self.resolve_truehd_boundary(None, &mut emit, &mut decisions)?;
        }
        if let Some(frame) = self.pending.take() {
            if !boundary_was_resolved {
                decisions.push(decision(&frame, FrameDisposition::Kept, "logical_eof_no_incoming_boundary"));
            }
            emit(frame)?;
        }
        Ok(decisions)
    }

    /// Compatibility helper returning the final decision, if any. Writers that
    /// maintain drop counts should use finish_decisions to collect every record.
    pub fn finish<F>(&mut self, emit: F) -> Result<Option<FrameSelectionDecision>>
    where
        F: FnMut(StreamFrame) -> Result<()>,
    {
        Ok(self.finish_decisions(emit)?.pop())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamSelectionReport {
    pub selected_frame_count: usize,
    pub dropped_frame_count: usize,
    pub output_bytes: u64,
    pub max_pending_frames: usize,
    pub pcm_decode_failure_count: usize,
}

/// Connects the bounded boundary queue directly to a writer. Selected
/// compressed bytes are written unchanged as soon as the next frame proves
/// that they are no longer a boundary candidate.
pub struct StreamSelectionWriter<W: Write> {
    queue: BoundaryFrameQueue,
    writer: W,
    report: StreamSelectionReport,
    finished: bool,
}

impl<W: Write> StreamSelectionWriter<W> {
    pub fn new(codec: StreamCodec, writer: W) -> Self {
        Self::new_with_strategy(codec, writer, FrameMatchingStrategy::Pcm)
    }

    pub fn new_with_strategy(codec: StreamCodec, writer: W, strategy: FrameMatchingStrategy) -> Self {
        Self::new_with_strategy_and_reverse_drop(codec, writer, strategy, false)
    }

    pub fn new_with_strategy_and_reverse_drop(
        codec: StreamCodec,
        writer: W,
        strategy: FrameMatchingStrategy,
        reverse_truehd_duplicate_drop: bool,
    ) -> Self {
        Self {
            queue: BoundaryFrameQueue::new_with_strategy_and_reverse_drop(
                codec, strategy, reverse_truehd_duplicate_drop,
            ),
            writer,
            report: StreamSelectionReport::default(),
            finished: false,
        }
    }

    pub fn push_frame(&mut self, frame: StreamFrame) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot add frames after selection writer EOF");
        if frame.pcm_decode_error.is_some() {
            self.report.pcm_decode_failure_count =
                self.report.pcm_decode_failure_count.saturating_add(1);
        }
        let writer = &mut self.writer;
        let report = &mut self.report;
        let decisions = self.queue.push(frame, |frame| {
            writer.write_all(&frame.compressed_bytes)
                .context("writing selected streamed compressed frame")?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.output_bytes = report.output_bytes
                .checked_add(frame.compressed_bytes.len() as u64)
                .context("streamed selected output byte count overflow")?;
            Ok(())
        })?;
        for decision in &decisions {
            if decision.disposition == FrameDisposition::Dropped {
                self.report.dropped_frame_count = self.report.dropped_frame_count.saturating_add(1);
            }
        }
        self.report.max_pending_frames = self.report.max_pending_frames
            .max(self.queue.max_pending_frames_observed());
        Ok(decisions)
    }

    pub fn finish(&mut self) -> Result<StreamSelectionReport> {
        ensure!(!self.finished, "selection writer was already finalised");
        self.finished = true;
        let writer = &mut self.writer;
        let report = &mut self.report;
        let final_decisions = self.queue.finish_decisions(|frame| {
            writer.write_all(&frame.compressed_bytes)
                .context("writing final selected streamed frame")?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.output_bytes = report.output_bytes
                .checked_add(frame.compressed_bytes.len() as u64)
                .context("streamed selected output byte count overflow")?;
            Ok(())
        })?;
        self.report.dropped_frame_count = self.report.dropped_frame_count.saturating_add(
            final_decisions.iter().filter(|d| d.disposition == FrameDisposition::Dropped).count()
        );
        self.report.max_pending_frames = self.report.max_pending_frames
            .max(self.queue.max_pending_frames_observed());
        Ok(self.report.clone())
    }

    pub fn report(&self) -> &StreamSelectionReport {
        &self.report
    }

    pub fn into_inner(self) -> Result<W> {
        ensure!(self.finished, "finish the selection writer before retrieving its output");
        ensure!(self.queue.pending_frame_count() == 0,
            "selection writer still has an undecided pending frame");
        Ok(self.writer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropTarget { None, Outgoing, Incoming }

#[derive(Debug, Clone, Copy)]
struct DropDecision {
    target: DropTarget,
    reason: &'static str,
}

/// The sole TrueHD removal policy for both matching strategies. Duplicate
/// detection is strategy-specific: OutputTiming uses the decoder duplicate-time
/// flag; PCM uses decoded-sample equality. Once a duplicate is confirmed, the
/// outgoing/incoming sync-state pair determines which side is removed.
fn truehd_drop_decision(
    strategy: FrameMatchingStrategy,
    outgoing: Option<&StreamFrame>,
    incoming: &StreamFrame,
    _incoming_next: Option<&StreamFrame>,
    eligible_boundary: bool,
    reverse_drop: bool,
) -> DropDecision {
    if !eligible_boundary {
        return DropDecision {
            target: DropTarget::None,
            reason: match strategy {
                FrameMatchingStrategy::OutputTiming => "output_timing_not_eligible_boundary",
                FrameMatchingStrategy::Pcm => "unsupported_or_non_adjacent_boundary",
                FrameMatchingStrategy::None => "duplicate_matching_disabled",
            },
        };
    }
    if outgoing.is_none() {
        return DropDecision { target: DropTarget::None, reason: "no_outgoing_boundary_frame" };
    }

    let duplicate = match strategy {
        FrameMatchingStrategy::OutputTiming => match incoming.truehd_decoder_duplicate {
            Some(value) => value,
            None => return DropDecision {
                target: DropTarget::None,
                reason: "decoder_flag_unavailable_retained",
            },
        },
        FrameMatchingStrategy::Pcm => outgoing
            .and_then(|outgoing| outgoing.pcm.as_ref())
            .zip(incoming.pcm.as_ref())
            .is_some_and(|(a, b)| pcm_duplicate_match(a, b)),
        FrameMatchingStrategy::None => false,
    };

    if !duplicate {
        return DropDecision {
            target: DropTarget::None,
            reason: match strategy {
                FrameMatchingStrategy::OutputTiming => "decoder_flag_false",
                FrameMatchingStrategy::Pcm => "pcm_duplicate_not_confirmed",
                FrameMatchingStrategy::None => "duplicate_matching_disabled",
            },
        };
    }

    // Default: incoming major-sync AU is retained; incoming minor-sync AU is dropped.
    // Reversed: outgoing major-sync AU is retained; outgoing minor-sync AU is dropped.
    let default_target = match incoming.major_sync {
        Some(true) => DropTarget::Outgoing,
        Some(false) => DropTarget::Incoming,
        None => DropTarget::None,
    };
    let reversed_target = match outgoing.and_then(|frame| frame.major_sync) {
        Some(true) => DropTarget::Incoming,
        Some(false) => DropTarget::Outgoing,
        None => DropTarget::None,
    };
    let target = if reverse_drop { reversed_target } else { default_target };
    let reason = match (target, strategy, reverse_drop) {
        (DropTarget::Outgoing, FrameMatchingStrategy::OutputTiming, false) =>
            "dropped_outgoing_duplicate_before_incoming_major_sync",
        (DropTarget::Incoming, FrameMatchingStrategy::OutputTiming, false) =>
            "dropped_incoming_minor_sync_duplicate",
        (DropTarget::Outgoing, FrameMatchingStrategy::Pcm, false) =>
            "dropped_outgoing_pcm_duplicate_before_incoming_major_sync",
        (DropTarget::Incoming, FrameMatchingStrategy::Pcm, false) =>
            "dropped_incoming_minor_sync_pcm_duplicate",
        (DropTarget::Outgoing, FrameMatchingStrategy::OutputTiming, true) =>
            "dropped_outgoing_duplicate_by_outgoing_minor_sync",
        (DropTarget::Incoming, FrameMatchingStrategy::OutputTiming, true) =>
            "dropped_incoming_duplicate_by_outgoing_major_sync",
        (DropTarget::Outgoing, FrameMatchingStrategy::Pcm, true) =>
            "dropped_outgoing_pcm_duplicate_by_outgoing_minor_sync",
        (DropTarget::Incoming, FrameMatchingStrategy::Pcm, true) =>
            "dropped_incoming_pcm_duplicate_by_outgoing_major_sync",
        (DropTarget::None, _, _) => "duplicate_sync_state_unknown_retained",
        _ => "duplicate_sync_state_unknown_retained",
    };
    DropDecision { target, reason }
}

/// The sole AC-3 removal policy. A confirmed PCM duplicate always removes the
/// outgoing AU; AC-3 has no TrueHD sync-state exception.
fn ac3_drop_decision(
    strategy: FrameMatchingStrategy,
    outgoing: Option<&StreamFrame>,
    incoming: &StreamFrame,
    eligible_boundary: bool,
) -> DropDecision {
    if strategy != FrameMatchingStrategy::Pcm || !eligible_boundary {
        return DropDecision { target: DropTarget::None, reason: "ac3_boundary_not_eligible_for_pcm_matching" };
    }
    let Some(outgoing) = outgoing else {
        return DropDecision { target: DropTarget::None, reason: "no_outgoing_boundary_frame" };
    };
    let duplicate = outgoing.pcm.as_ref().zip(incoming.pcm.as_ref())
        .is_some_and(|(a, b)| pcm_duplicate_match(a, b));
    if duplicate {
        DropDecision { target: DropTarget::Outgoing, reason: "dropped_outgoing_pcm_duplicate" }
    } else {
        DropDecision { target: DropTarget::None, reason: "pcm_duplicate_not_confirmed" }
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
        clip_id: frame.clip_id.clone(),
        elementary_start: frame.provenance.elementary_start,
        elementary_end: frame.provenance.elementary_end,
        physical_sources: frame.provenance.physical_sources.clone(),
        disposition,
        major_sync: frame.major_sync,
        truehd_decoder_duplicate: frame.truehd_decoder_duplicate,
        truehd_input_timing_16: frame.truehd_input_timing_16,
        truehd_restart_output_timings: frame.truehd_restart_output_timings.clone(),
        truehd_restart_lossless_checks: frame.truehd_restart_lossless_checks.clone(),
        boundary_outgoing_restart_lossless_checks: frame.truehd_boundary_outgoing_lossless_checks.clone(),
        truehd_effective_output_timing_16: frame.truehd_effective_output_timing_16,
        duration_90khz_subticks: frame.duration_90khz_subticks,
        boundary_outgoing: false,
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
            truehd_filtered_offset: None,
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: None,
            truehd_restart_output_timings: Vec::new(),
            truehd_restart_lossless_checks: Vec::new(),
            truehd_boundary_outgoing_lossless_checks: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            ac3_header: None,
            ac3_frame_complete: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
            major_sync,
            pcm: Some(pcm(samples)),
            pcm_decode_error: None,
            provenance: FrameProvenance {
                elementary_start: source_offset,
                elementary_end: source_offset + 4,
                ..FrameProvenance::default()
            },
            compressed_bytes: vec![source_offset as u8; 4],
        }
    }

    fn anchored_provenance(source_start: u64, pts: i64) -> FrameProvenance {
        FrameProvenance {
            elementary_start: source_start,
            elementary_end: source_start + 4,
            pes_anchors: vec![crate::PesFrameAnchor {
                index: source_start,
                elementary_start: source_start,
                pts_90khz: Some(pts as u64),
                pts_unwrapped_90khz: Some(pts),
            }],
            initial_timestamp_prefix_anchor: None,
            physical_sources: Vec::new(),
        }
    }

    #[test]
    fn none_strategy_emits_every_frame_immediately_without_duplicate_analysis() {
        for codec in [StreamCodec::TrueHd, StreamCodec::Ac3] {
            let mut queue = BoundaryFrameQueue::new_with_strategy(
                codec, FrameMatchingStrategy::None,
            );
            let mut emitted = Vec::new();
            for (item, offset) in [(0, 0), (0, 4), (1, 8), (1, 12)] {
                let mut candidate = frame(codec, item, offset, offset as i64, Some(false), &[1.0, 2.0]);
                candidate.truehd_decoder_duplicate = Some(true);
                let decisions = queue.push(candidate, |frame| {
                    emitted.push(frame.source_offset);
                    Ok(())
                }).unwrap();
                assert_eq!(decisions.len(), 1);
                assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
                assert_eq!(decisions[0].reason, "duplicate_matching_disabled");
                assert_eq!(queue.pending_frame_count(), 0);
            }
            assert_eq!(queue.finish(|frame| {
                emitted.push(frame.source_offset);
                Ok(())
            }).unwrap(), None);
            assert_eq!(emitted, vec![0, 4, 8, 12]);
            assert_eq!(queue.max_pending_frames_observed(), 0);
        }
    }

    #[test]
    fn planar_ac3_pcm_is_converted_to_interleaved_sample_major_values() {
        let pcm = PcmFrame::from_planar_f32(
            &[vec![1.0, 2.0], vec![10.0, 20.0]],
            48_000,
        ).unwrap();
        assert_eq!(pcm.channel_count, 2);
        assert_eq!(pcm.samples, vec![1.0, 10.0, 2.0, 20.0]);
    }

    #[test]
    fn playlist_pts_mapper_uses_exact_pes_anchor_then_propagates_duration() {
        let mut mapper = PlaylistPtsMapper::new(vec![
            PlayItemTiming { play_item_index: 1, in_time_45khz: 100, out_time_45khz: 200 },
            PlayItemTiming { play_item_index: 2, in_time_45khz: 50, out_time_45khz: 100 },
        ]).unwrap();
        let first = mapper.map_frame(1, Some(100), &anchored_provenance(0, 200)).unwrap();
        let second = mapper.map_frame(1, Some(100), &FrameProvenance {
            elementary_start: 4, elementary_end: 8, ..FrameProvenance::default()
        }).unwrap();
        assert_eq!(first, Some(0));
        assert_eq!(second, Some(100));
    }

    #[test]
    fn playlist_pts_mapper_maps_later_playitem_into_concatenated_timeline() {
        let mut mapper = PlaylistPtsMapper::new(vec![
            PlayItemTiming { play_item_index: 1, in_time_45khz: 100, out_time_45khz: 200 },
            PlayItemTiming { play_item_index: 2, in_time_45khz: 50, out_time_45khz: 100 },
        ]).unwrap();
        let first = mapper.map_frame(1, Some(100), &anchored_provenance(0, 200)).unwrap();
        let second = mapper.map_frame(2, Some(100), &anchored_provenance(4, 100)).unwrap();
        assert_eq!(first, Some(0));
        assert_eq!(second, Some(100 * 2 * crate::PTS_SUBTICKS_PER_TICK as i64));
    }

    #[test]
    fn playlist_pts_mapper_uses_each_playitems_initial_timestamp_prefix_anchor() {
        let timings = vec![
            PlayItemTiming { play_item_index: 1, in_time_45khz: 100, out_time_45khz: 200 },
            PlayItemTiming { play_item_index: 2, in_time_45khz: 50, out_time_45khz: 100 },
        ];
        let provenance = FrameProvenance {
            elementary_start: 1_016,
            elementary_end: 1_020,
            pes_anchors: vec![crate::PesFrameAnchor {
                index: 3,
                elementary_start: 1_016,
                pts_90khz: Some(200),
                pts_unwrapped_90khz: Some(200),
            }],
            initial_timestamp_prefix_anchor: Some(crate::PesFrameAnchor {
                index: 2,
                elementary_start: 900,
                pts_90khz: Some(110),
                pts_unwrapped_90khz: Some(110),
            }),
            physical_sources: Vec::new(),
        };
        let mut mapper = PlaylistPtsMapper::new(timings.clone()).unwrap();
        assert_eq!(
            mapper.map_frame_with_initial_prefix(2, Some(100), &provenance, true).unwrap(),
            Some(210 * crate::PTS_SUBTICKS_PER_TICK as i64),
        );
        let mut unmarked = PlaylistPtsMapper::new(timings).unwrap();
        assert_eq!(
            unmarked.map_frame(2, Some(100), &provenance).unwrap(),
            Some(300 * crate::PTS_SUBTICKS_PER_TICK as i64),
        );
    }

    #[test]
    fn playlist_pts_mapper_does_not_guess_without_anchor_or_continuous_clock() {
        let mut mapper = PlaylistPtsMapper::new(vec![
            PlayItemTiming { play_item_index: 1, in_time_45khz: 100, out_time_45khz: 200 },
            PlayItemTiming { play_item_index: 2, in_time_45khz: 50, out_time_45khz: 100 },
            PlayItemTiming { play_item_index: 3, in_time_45khz: 0, out_time_45khz: 100 },
        ]).unwrap();
        let no_anchor = FrameProvenance {
            elementary_start: 0, elementary_end: 4, ..FrameProvenance::default()
        };
        assert_eq!(mapper.map_frame(1, Some(100), &no_anchor).unwrap(), None);
        assert_eq!(mapper.map_frame(2, Some(100), &no_anchor).unwrap(), None);
        assert_eq!(mapper.map_frame(3, Some(100), &no_anchor).unwrap(), None);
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
    fn truehd_pcm_duplicate_resolution_defaults_to_incoming_sync_state() {
        for outgoing_major in [false, true] {
            for incoming_major in [false, true] {
                let outgoing = frame(
                    StreamCodec::TrueHd, 0, 0, 0, Some(outgoing_major), &[1.0, 2.0],
                );
                let incoming = frame(
                    StreamCodec::TrueHd, 1, 4, 1, Some(incoming_major), &[1.0, 2.0],
                );
                let result = truehd_drop_decision(
                    FrameMatchingStrategy::Pcm, Some(&outgoing), &incoming, None, true, false,
                );
                let expected = if incoming_major {
                    DropTarget::Outgoing
                } else {
                    DropTarget::Incoming
                };
                assert_eq!(result.target, expected,
                    "outgoing_major={outgoing_major}, incoming_major={incoming_major}");
            }
        }
    }

    #[test]
    fn reversed_truehd_duplicate_policy_uses_outgoing_sync_state() {
        for outgoing_major in [false, true] {
            for incoming_major in [false, true] {
                let outgoing = frame(
                    StreamCodec::TrueHd, 0, 0, 0, Some(outgoing_major), &[1.0, 2.0],
                );
                let incoming = frame(
                    StreamCodec::TrueHd, 1, 4, 1, Some(incoming_major), &[1.0, 2.0],
                );
                let result = truehd_drop_decision(
                    FrameMatchingStrategy::Pcm, Some(&outgoing), &incoming, None, true, true,
                );
                let expected = if outgoing_major {
                    DropTarget::Incoming
                } else {
                    DropTarget::Outgoing
                };
                assert_eq!(result.target, expected,
                    "outgoing_major={outgoing_major}, incoming_major={incoming_major}");
                assert!(result.reason.contains("reversed_policy"));
            }
        }
    }

    #[test]
    fn reversed_queue_policy_uses_outgoing_sync_state() {
        let mut queue = BoundaryFrameQueue::new_with_strategy_and_reverse_drop(
            StreamCodec::TrueHd, FrameMatchingStrategy::Pcm, true,
        );
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(true), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let incoming = frame(StreamCodec::TrueHd, 1, 4, 20, Some(false), &[1.0, 2.0]);
        assert!(queue.push(incoming, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
        let next = frame(StreamCodec::TrueHd, 1, 8, 21, Some(false), &[3.0, 4.0]);
        let decisions = queue.push(next, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].disposition, FrameDisposition::Dropped);
        assert_eq!(decisions[1].reason, "dropped_incoming_pcm_duplicate_by_outgoing_major_sync");
        assert_eq!(emitted, vec![0]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 8]);
    }

    #[test]
    fn truehd_pcm_major_incoming_drops_outgoing_even_when_second_incoming_is_major() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(false), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let mut incoming_first = frame(StreamCodec::TrueHd, 1, 4, 20, Some(true), &[1.0, 2.0]);
        incoming_first.truehd_decoder_duplicate = Some(true); // PCM strategy must ignore this.
        let first = queue.push(incoming_first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert!(first.is_empty(), "the boundary decision waits for incoming AU n+1");
        assert_eq!(queue.pending_frame_count(), 2);
        let incoming_second = frame(StreamCodec::TrueHd, 1, 8, 21, Some(true), &[3.0, 4.0]);
        let decisions = queue.push(incoming_second, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert!(decisions[0].boundary_outgoing);
        assert_eq!(decisions[0].reason, "dropped_outgoing_pcm_duplicate_before_incoming_major_sync");
        assert_eq!(decisions[1].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].source_offset, 4);
        assert_eq!(queue.max_pending_frames_observed(), 3);
        assert_eq!(emitted, vec![4]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![4, 8]);
    }

    #[test]
    fn truehd_pcm_preserves_valid_branch_restart_when_followed_by_major_sync() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        let mut outgoing = frame(StreamCodec::TrueHd, 72, 1_650_969_954, 10, Some(false), &[1.0, 2.0]);
        outgoing.truehd_restart_lossless_checks = vec![
            crate::truehd_stream::TrueHdRestartLosslessCheck {
                presentation_index: 0, block_index: 0, output_timing_16: 34_888,
                stored_check: 0x5a,
            },
        ];
        queue.push(outgoing, |_| Ok(())).unwrap();

        let mut incoming_branch = frame(
            StreamCodec::TrueHd, 73, 1_650_973_046, 20, Some(true), &[1.0, 2.0],
        );
        incoming_branch.parser_branch_advance_samples = Some(1688);
        incoming_branch.parser_branch_valid = Some(true);
        incoming_branch.truehd_restart_lossless_checks = vec![
            crate::truehd_stream::TrueHdRestartLosslessCheck {
                presentation_index: 0, block_index: 0, output_timing_16: 34_888,
                stored_check: 0x00,
            },
        ];
        assert!(queue.push(incoming_branch, |f| {
            emitted.push(f.source_offset);
            Ok(())
        }).unwrap().is_empty());

        // This is the captured next AU: also major-sync, but not a branch AU.
        let incoming_next = frame(
            StreamCodec::TrueHd, 73, 1_650_974_002, 21, Some(true), &[3.0, 4.0],
        );
        let decisions = queue.push(incoming_next, |f| {
            emitted.push(f.source_offset);
            Ok(())
        }).unwrap();

        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert!(decisions[0].boundary_outgoing);
        assert_eq!(
            decisions[0].reason,
            "dropped_outgoing_pcm_duplicate_before_incoming_major_sync",
        );
        assert_eq!(decisions[1].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].source_offset, 1_650_973_046);
        assert_eq!(decisions[1].truehd_restart_lossless_checks[0].stored_check, 0x00);
        assert_eq!(decisions[1].boundary_outgoing_restart_lossless_checks[0].stored_check, 0x5a);
        assert_eq!(emitted, vec![1_650_973_046]);

        queue.finish(|f| {
            emitted.push(f.source_offset);
            Ok(())
        }).unwrap();
        assert_eq!(emitted, vec![1_650_973_046, 1_650_974_002]);
    }

    #[test]
    fn truehd_pcm_major_incoming_drops_outgoing_when_second_incoming_is_not_major() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(true), &[1.0, 2.0]), |_| Ok(())).unwrap();
        let incoming_first = frame(StreamCodec::TrueHd, 1, 4, 20, Some(true), &[1.0, 2.0]);
        assert!(queue.push(incoming_first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
        let incoming_second = frame(StreamCodec::TrueHd, 1, 8, 21, Some(false), &[3.0, 4.0]);
        let decisions = queue.push(incoming_second, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert!(decisions[0].boundary_outgoing);
        assert_eq!(decisions[1].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].reason, "dropped_outgoing_pcm_duplicate_before_incoming_major_sync");
        assert_eq!(emitted, vec![4]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![4, 8]);
    }

    #[test]
    fn truehd_keeps_both_when_pcm_evidence_is_unavailable() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
        let mut emitted = Vec::new();
        queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, Some(false), &[]), |_| Ok(())).unwrap();
        let incoming_first = frame(StreamCodec::TrueHd, 1, 4, 20, Some(false), &[]);
        assert!(queue.push(incoming_first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
        let incoming_second = frame(StreamCodec::TrueHd, 1, 8, 21, Some(false), &[3.0, 4.0]);
        let decisions = queue.push(incoming_second, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions[0].reason, "pcm_duplicate_not_confirmed");
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].disposition, FrameDisposition::Kept);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4, 8]);
    }

    #[test]
    fn truehd_incoming_minor_drops_incoming_for_either_outgoing_sync_state() {
        for outgoing_sync in [Some(false), Some(true)] {
            let mut queue = BoundaryFrameQueue::new(StreamCodec::TrueHd);
            let mut emitted = Vec::new();
            queue.push(frame(StreamCodec::TrueHd, 0, 0, 10, outgoing_sync, &[1.0, 2.0]), |_| Ok(())).unwrap();
            let incoming_first = frame(StreamCodec::TrueHd, 1, 4, 20, Some(false), &[1.0, 2.0]);
            assert!(queue.push(incoming_first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
            let incoming_second = frame(StreamCodec::TrueHd, 1, 8, 21, Some(false), &[3.0, 4.0]);
            let decisions = queue.push(incoming_second, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
            assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
            assert_eq!(decisions[1].disposition, FrameDisposition::Dropped);
            assert_eq!(emitted, vec![0]);
            queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
            assert_eq!(emitted, vec![0, 8]);
        }
    }

    #[test]
    fn output_timing_preserves_incoming_major_sync_and_drops_outgoing_duplicate() {
        let mut queue = BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::OutputTiming);
        let mut emitted = Vec::new();
        let first = frame(StreamCodec::TrueHd, 0, 0, 0, Some(false), &[1.0]);
        let outgoing = frame(StreamCodec::TrueHd, 0, 4, 1, Some(false), &[2.0]);
        queue.push(first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        let prior = queue.push(outgoing, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(prior[0].disposition, FrameDisposition::Kept);
        let mut incoming_major = frame(StreamCodec::TrueHd, 1, 8, 2, Some(true), &[2.0]);
        incoming_major.truehd_decoder_duplicate = Some(true);
        assert!(queue.push(incoming_major, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
        let incoming_next = frame(StreamCodec::TrueHd, 1, 12, 3, Some(false), &[3.0]);
        let decisions = queue.push(incoming_next, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert!(decisions[0].boundary_outgoing);
        assert_eq!(decisions[1].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[1].reason, "dropped_outgoing_duplicate_before_incoming_major_sync");
        assert_eq!(emitted, vec![0, 8]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 8, 12]);
    }

    #[test]
    fn output_timing_drops_duplicate_incoming_minor_sync_without_lookahead_proof() {
        let mut queue = BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::OutputTiming);
        let mut emitted = Vec::new();
        let first = frame(StreamCodec::TrueHd, 0, 0, 0, Some(false), &[1.0]);
        let outgoing = frame(StreamCodec::TrueHd, 0, 4, 1, Some(false), &[2.0]);
        queue.push(first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        queue.push(outgoing, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();

        let mut incoming_minor = frame(StreamCodec::TrueHd, 1, 8, 2, Some(false), &[2.0]);
        incoming_minor.truehd_decoder_duplicate = Some(true);
        assert!(queue.push(incoming_minor, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());

        // OutputTiming waits for the next incoming AU before finalising the
        // PlayItem join. The duplicate decision itself does not depend on its
        // sync classification.
        let next = frame(StreamCodec::TrueHd, 1, 12, 3, Some(false), &[3.0]);
        let decisions = queue.push(next, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert!(decisions[0].boundary_outgoing);
        assert_eq!(decisions[1].disposition, FrameDisposition::Dropped);
        assert_eq!(decisions[1].reason, "dropped_incoming_minor_sync_duplicate");
        assert_eq!(emitted, vec![0, 4]);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4, 12]);
    }

    #[test]
    fn output_timing_does_not_drop_internal_duplicate_flag_aus() {
        let mut queue = BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::OutputTiming);
        let mut emitted = Vec::new();
        let mut first = frame(StreamCodec::TrueHd, 0, 0, 0, Some(false), &[1.0]);
        first.truehd_decoder_duplicate = Some(true);
        let mut second = frame(StreamCodec::TrueHd, 0, 4, 1, Some(false), &[2.0]);
        second.truehd_decoder_duplicate = Some(true);
        let third = frame(StreamCodec::TrueHd, 0, 8, 2, Some(false), &[3.0]);
        assert!(queue.push(first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap().is_empty());
        let d2 = queue.push(second, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(d2[0].disposition, FrameDisposition::Kept);
        assert_eq!(d2[0].reason, "not_the_outgoing_boundary_frame");
        let d3 = queue.push(third, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(d3[0].disposition, FrameDisposition::Kept);
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4, 8]);
    }

    #[test]
    fn output_timing_does_not_drop_across_unsupported_connection_condition() {
        let mut queue = BoundaryFrameQueue::new_with_strategy(StreamCodec::TrueHd, FrameMatchingStrategy::OutputTiming);
        let mut emitted = Vec::new();
        let first = frame(StreamCodec::TrueHd, 0, 0, 0, Some(false), &[1.0]);
        let outgoing = frame(StreamCodec::TrueHd, 0, 4, 1, Some(false), &[2.0]);
        queue.push(first, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        queue.push(outgoing, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        let mut incoming = frame(StreamCodec::TrueHd, 1, 8, 2, Some(true), &[2.0]);
        incoming.connection_condition = Some(6);
        incoming.truehd_decoder_duplicate = Some(true);
        let decisions = queue.push(incoming, |f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|d| d.disposition == FrameDisposition::Kept));
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![0, 4, 8]);
    }

    #[test]
    fn missing_pts_does_not_block_pcm_confirmed_boundary_removal() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::Ac3);
        let mut outgoing = frame(StreamCodec::Ac3, 0, 0, 10, None, &[1.0, 2.0]);
        outgoing.pts_90khz_subticks = None;
        outgoing.duration_90khz_subticks = None;
        queue.push(outgoing, |_| Ok(())).unwrap();
        let mut incoming = frame(StreamCodec::Ac3, 1, 4, 20, None, &[1.0, 2.0]);
        incoming.pts_90khz_subticks = None;
        incoming.duration_90khz_subticks = None;
        let decisions = queue.push(incoming, |_| Ok(())).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        assert_eq!(decisions[0].reason, "dropped_outgoing_pcm_duplicate");
    }

    #[test]
    fn connection_condition_six_does_not_authorise_boundary_duplicate_removal() {
        let mut queue = BoundaryFrameQueue::new(StreamCodec::Ac3);
        queue.push(frame(StreamCodec::Ac3, 0, 0, 10, None, &[1.0, 2.0]), |_| Ok(())).unwrap();
        let mut incoming = frame(StreamCodec::Ac3, 1, 4, 20, None, &[1.0, 2.0]);
        incoming.connection_condition = Some(6);
        let decisions = queue.push(incoming, |_| Ok(())).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Kept);
        assert_eq!(decisions[0].reason, "ac3_boundary_not_eligible_for_pcm_matching");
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
        assert_eq!(decisions[0].reason, "dropped_outgoing_pcm_duplicate");
        queue.finish(|f| { emitted.push(f.source_offset); Ok(()) }).unwrap();
        assert_eq!(emitted, vec![4]);
    }

    #[test]
    fn selection_writer_emits_unchanged_selected_bytes_and_reports_drops() {
        let mut writer = StreamSelectionWriter::new(StreamCodec::Ac3, Vec::new());
        writer.push_frame(frame(StreamCodec::Ac3, 0, 0, 10, None, &[1.0, 2.0])).unwrap();
        writer.push_frame(frame(StreamCodec::Ac3, 0, 4, 12, None, &[3.0, 4.0])).unwrap();
        let decisions = writer.push_frame(frame(StreamCodec::Ac3, 1, 8, 20, None, &[3.0, 4.0])).unwrap();
        assert_eq!(decisions[0].disposition, FrameDisposition::Dropped);
        let report = writer.finish().unwrap();
        assert_eq!(report.selected_frame_count, 2);
        assert_eq!(report.dropped_frame_count, 1);
        assert_eq!(report.output_bytes, 8);
        assert_eq!(report.max_pending_frames, 1);
        assert_eq!(report.pcm_decode_failure_count, 0);
        assert_eq!(writer.into_inner().unwrap(), vec![0, 0, 0, 0, 8, 8, 8, 8]);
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
