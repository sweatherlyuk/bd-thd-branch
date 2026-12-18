//! Bounded playlist-window trimming and codec-specific PCM boundary selection.
//!
//! This is the bridge between live frame callbacks and final per-codec writers.
//! It deliberately owns only one IN-window candidate, one OUT-window candidate,
//! and the boundary queue's one undecided frame. It does not retain a playlist
//! timeline or compressed frame store.

use anyhow::{ensure, Context, Result};
use std::{cell::RefCell, collections::HashMap, io::Write, rc::Rc};

use crate::{
    Ac3Candidate, FrameDisposition, FrameProvenance, FrameSelectionDecision,
    PesFrameAnchor, PhysicalSourceSpan, PlayItemTiming, PlaylistPtsMapper,
    FrameMatchingStrategy, StreamCodec, StreamFrame, TrueHdAccessUnit,
};

#[derive(Debug, Clone)]
pub struct StreamPlaylistItem {
    pub timing: PlayItemTiming,
    pub clip_id: String,
    /// MPLS connection condition associated with this PlayItem.
    pub connection_condition: Option<u8>,
    pub frame_matching_strategy: FrameMatchingStrategy,
}

/// Per-PlayItem TrueHD output-clock progression. Minor-sync AUs inherit the
/// previous major-sync restart clock plus decoded samples since that restart.
#[derive(Debug, Default, Clone, Copy)]
struct TrueHdOutputClockState {
    major_sync_output: Option<u16>,
    samples_since_major_sync: Option<u64>,
}

impl TrueHdOutputClockState {
    fn observe(
        &mut self,
        major_sync: bool,
        restart_output_timings: &[crate::audio_split::TrueHdRestartTiming],
        decoded_samples: Option<usize>,
    ) -> Option<u16> {
        if major_sync {
            self.major_sync_output = restart_output_timings.first()
                .map(|header| header.output_timing_16);
            self.samples_since_major_sync = Some(0);
        }
        let effective = self.major_sync_output.zip(self.samples_since_major_sync)
            .map(|(base, elapsed)| base.wrapping_add(elapsed as u16));
        let consistent = restart_output_timings.iter().all(|header|
            Some(header.output_timing_16) == effective);
        if self.samples_since_major_sync.is_some() {
            if let Some(samples) = decoded_samples {
                if let Some(elapsed) = self.samples_since_major_sync.as_mut() {
                    *elapsed = elapsed.saturating_add(samples as u64);
                }
            } else {
                self.samples_since_major_sync = None;
            }
        }
        if consistent { effective } else { None }
    }
}

struct WindowState {
    play_item_index: usize,
    /// Number of this item's frames whose presentation intervals overlap the
    /// concatenated MPLS playlist timeline.
    eligible_count: usize,
    previous_pts: Option<i64>,
}

/// Receives a completed frame after playlist-window trimming and boundary selection.
/// Implementations may write bytes directly or retain the frame temporarily for
/// a bounded cross-codec ordering decision.
pub trait PlaylistFrameSink {
    fn write_frame(&mut self, frame: StreamFrame) -> Result<()>;
}

/// Summary of the in-stream TrueHD integrity pass performed immediately before
/// selected access units are written to their destination.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrueHdOutputRepairReport {
    pub enabled: bool,
    pub access_units: usize,
    pub lossless_checks_examined: usize,
    pub lossless_check_mismatches: usize,
    pub lossless_mismatch_details: Vec<crate::TrueHdLosslessMismatch>,
    pub lossless_mismatch_details_omitted: usize,
    pub restart_headers_patched: usize,
    pub substreams_reintegrity_updated: usize,
    /// Output byte offsets of selected AUs identified as source-side branch restarts
    /// that could not be safely normalised into the continuous timing model.
    pub branch_restart_output_offsets: Vec<u64>,
    /// Output byte offsets where a rate-only branch marker was normalised. The
    /// original input_timing and output_timing values are preserved.
    pub normalized_branch_output_offsets: Vec<u64>,
    /// Independent audit of the patched bytes supplied to the output sink.
    pub validation_summary: Option<crate::TrueHdValidationSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrueHdRateNormalization {
    NotApplied,
    BranchPoint,
    Continuation,
}

/// Conservatively removes a rate-only branch marker from an assembled stream.
///
/// The Blu-ray input/output clocks are not retimed. A branch is normalised only
/// when the source parser marked it valid, the input interval passes the FIFO,
/// peak-rate and 75 ms tests, and every restart output clock continues exactly
/// from the preceding selected AU. Later major syncs carrying the same source
/// rate are raised to the first stream rate so they do not reintroduce the
/// marker. Rate increases and branches with independent timing jumps are left
/// untouched.
#[derive(Debug, Default)]
struct TrueHdRateOnlyBranchNormalizer {
    canonical_peak_data_rate: Option<u16>,
    active_source_peak_data_rate: Option<u16>,
    previous_input_timing_16: Option<u16>,
    previous_output_timing_16: Option<u16>,
    previous_access_unit_length_words: Option<u32>,
    previous_samples_per_au: Option<u32>,
    previous_sample_rate_hz: Option<u32>,
    previous_peak_data_rate: Option<u16>,
    previous_variable_rate: Option<bool>,
}

impl TrueHdRateOnlyBranchNormalizer {
    fn observe(&mut self, frame: &mut StreamFrame) -> Result<TrueHdRateNormalization> {
        ensure!(frame.codec == StreamCodec::TrueHd,
            "TrueHD timing normalizer received a non-TrueHD frame");
        ensure!(frame.compressed_bytes.len() >= 4,
            "TrueHD access unit is shorter than its four-byte header");

        let input_timing = u16::from_be_bytes([
            frame.compressed_bytes[2],
            frame.compressed_bytes[3],
        ]);
        if let Some(parsed_input_timing) = frame.truehd_input_timing_16 {
            ensure!(parsed_input_timing == input_timing,
                "TrueHD input_timing metadata disagrees with the access-unit header");
        }
        let length_words = u32::from(
            u16::from_be_bytes([
                frame.compressed_bytes[0] & 0x0f,
                frame.compressed_bytes[1],
            ]) & 0x0fff
        );
        let current_sample_count = frame.pcm.as_ref().and_then(|pcm| {
            (pcm.channel_count > 0 && pcm.samples.len() % pcm.channel_count == 0)
                .then_some((pcm.samples.len() / pcm.channel_count) as u32)
        });
        let current_sample_rate = frame.pcm.as_ref().map(|pcm| pcm.sample_rate_hz);
        let current_output_timing = frame.truehd_effective_output_timing_16;
        let mut current_peak_rate = self.previous_peak_data_rate;
        let mut current_variable_rate = self.previous_variable_rate.unwrap_or(false);
        let mut normalization = TrueHdRateNormalization::NotApplied;

        if frame.major_sync == Some(true) {
            ensure!(frame.compressed_bytes.len() >= 32,
                "TrueHD major-sync access unit is shorter than its fixed syntax");
            let rate_word = u16::from_be_bytes([
                frame.compressed_bytes[18],
                frame.compressed_bytes[19],
            ]);
            current_variable_rate = rate_word & 0x8000 != 0;
            let source_peak_rate = rate_word & 0x7fff;
            if self.canonical_peak_data_rate.is_none() {
                self.canonical_peak_data_rate = Some(source_peak_rate);
            }
            let canonical_peak_rate = self.canonical_peak_data_rate.unwrap();
            let source_branch = frame.parser_branch_advance_samples.is_some();

            if source_peak_rate == canonical_peak_rate {
                self.active_source_peak_data_rate = None;
                current_peak_rate = Some(source_peak_rate);
            } else if source_branch {
                self.active_source_peak_data_rate = None;
                let valid_rate_only_branch =
                    frame.parser_branch_valid == Some(true)
                    && source_peak_rate < canonical_peak_rate
                    && self.previous_peak_data_rate
                        .is_some_and(|previous| previous <= canonical_peak_rate)
                    && !self.input_timing_is_jump(
                        input_timing,
                        current_variable_rate,
                        current_sample_count,
                        current_sample_rate,
                    )
                    && !self.output_timing_is_jump(frame);

                if valid_rate_only_branch {
                    crate::truehd_repair::patch_major_sync_peak_data_rate(
                        &mut frame.compressed_bytes,
                        canonical_peak_rate,
                    )?;
                    self.active_source_peak_data_rate = Some(source_peak_rate);
                    current_peak_rate = Some(canonical_peak_rate);
                    frame.parser_branch_advance_samples = None;
                    frame.parser_branch_valid = None;
                    frame.parser_branch_failed_conditions.clear();
                    normalization = TrueHdRateNormalization::BranchPoint;
                } else {
                    current_peak_rate = Some(source_peak_rate);
                }
            } else if self.active_source_peak_data_rate == Some(source_peak_rate)
                && self.previous_peak_data_rate == Some(canonical_peak_rate)
            {
                crate::truehd_repair::patch_major_sync_peak_data_rate(
                    &mut frame.compressed_bytes,
                    canonical_peak_rate,
                )?;
                current_peak_rate = Some(canonical_peak_rate);
                normalization = TrueHdRateNormalization::Continuation;
            } else {
                self.active_source_peak_data_rate = None;
                current_peak_rate = Some(source_peak_rate);
            }
        }

        self.previous_input_timing_16 = Some(input_timing);
        self.previous_output_timing_16 = current_output_timing;
        self.previous_access_unit_length_words = Some(length_words);
        self.previous_samples_per_au = current_sample_count.or(self.previous_samples_per_au);
        self.previous_sample_rate_hz = current_sample_rate.or(self.previous_sample_rate_hz);
        self.previous_peak_data_rate = current_peak_rate;
        self.previous_variable_rate = Some(current_variable_rate);
        Ok(normalization)
    }

    fn input_timing_is_jump(
        &self,
        input_timing: u16,
        variable_rate: bool,
        current_samples_per_au: Option<u32>,
        current_sample_rate_hz: Option<u32>,
    ) -> bool {
        let (
            Some(previous_input),
            Some(previous_length_words),
            Some(previous_peak_rate),
            Some(previous_samples_per_au),
            Some(previous_sample_rate_hz),
        ) = (
            self.previous_input_timing_16,
            self.previous_access_unit_length_words,
            self.previous_peak_data_rate,
            self.previous_samples_per_au,
            self.previous_sample_rate_hz,
        ) else {
            return true;
        };
        if previous_peak_rate == 0
            || previous_samples_per_au == 0
            || previous_sample_rate_hz == 0
            || current_samples_per_au.is_some_and(|samples| samples != previous_samples_per_au)
            || current_sample_rate_hz.is_some_and(|rate| rate != previous_sample_rate_hz)
        {
            return true;
        }

        let interval = u32::from(input_timing.wrapping_sub(previous_input));
        let previous_fifo_duration = (
            (u64::from(previous_length_words) << 8)
                + u64::from(previous_peak_rate)
                - 1
        ) / u64::from(previous_peak_rate);
        let too_short = interval < (previous_samples_per_au >> 2);
        let under_fifo = u64::from(interval) < previous_fifo_duration;
        let over_rate = variable_rate
            && (u64::from(previous_length_words) << 8)
                > u64::from(interval) * u64::from(previous_peak_rate);
        let too_long = u64::from(interval)
            > (u64::from(previous_sample_rate_hz) * 3 + 39) / 40;
        too_short || under_fifo || over_rate || too_long
    }

    fn output_timing_is_jump(&self, frame: &StreamFrame) -> bool {
        let (
            Some(previous_output),
            Some(previous_samples_per_au),
            Some(current_output),
        ) = (
            self.previous_output_timing_16,
            self.previous_samples_per_au,
            frame.truehd_effective_output_timing_16,
        ) else {
            return true;
        };
        let expected = previous_output.wrapping_add(previous_samples_per_au as u16);
        current_output != expected
            || frame.truehd_restart_output_timings.is_empty()
            || frame.truehd_restart_output_timings.iter()
                .any(|timing| timing.output_timing_16 != expected)
    }
}

/// A selected-frame sink that repairs TrueHD lossless checks and dependent
/// integrity fields in memory before forwarding each AU. It keeps one parser,
/// decoder and four presentation accumulators for the complete output stream.
pub struct TrueHdRepairingFrameSink<W: PlaylistFrameSink> {
    inner: W,
    processor: Option<crate::TrueHdStreamProcessor>,
    validator: Option<Box<crate::TrueHdStreamValidator>>,
    normalizer: Option<TrueHdRateOnlyBranchNormalizer>,
    report: std::rc::Rc<std::cell::RefCell<TrueHdOutputRepairReport>>,
}

impl<W: PlaylistFrameSink> TrueHdRepairingFrameSink<W> {
    pub fn into_inner(mut self) -> W {
        if let Some(validator) = self.validator.take() {
            self.report.borrow_mut().validation_summary = Some((*validator).finish());
        }
        self.inner
    }

    pub fn new(
        inner: W,
        enabled: bool,
    ) -> Result<(Self, std::rc::Rc<std::cell::RefCell<TrueHdOutputRepairReport>>)> {
        let report = std::rc::Rc::new(std::cell::RefCell::new(TrueHdOutputRepairReport {
            enabled,
            ..TrueHdOutputRepairReport::default()
        }));
        let processor = enabled.then(crate::TrueHdStreamProcessor::new_with_lossless_repair);
        let validator = if enabled {
            Some(Box::new(crate::TrueHdStreamValidator::new_all_presentations()?))
        } else {
            None
        };
        let normalizer = enabled.then(TrueHdRateOnlyBranchNormalizer::default);
        Ok((Self { inner, processor, validator, normalizer, report: std::rc::Rc::clone(&report) }, report))
    }
}

impl<W: PlaylistFrameSink> PlaylistFrameSink for TrueHdRepairingFrameSink<W> {
    fn write_frame(&mut self, mut frame: StreamFrame) -> Result<()> {
        if let Some(processor) = self.processor.as_mut() {
            ensure!(frame.codec == StreamCodec::TrueHd,
                "TrueHD repair sink received a non-TrueHD frame");
            let before = processor.summary();
            let normalization = if let Some(normalizer) = self.normalizer.as_mut() {
                normalizer.observe(&mut frame)?
            } else {
                TrueHdRateNormalization::NotApplied
            };
            if normalization == TrueHdRateNormalization::BranchPoint {
                self.report.borrow_mut().normalized_branch_output_offsets
                    .push(before.input_bytes as u64);
            }
            let mut patched = Vec::with_capacity(frame.compressed_bytes.len());
            // Preserve a source-side branch marker unless the normalizer has
            // proved that this was only a peak-rate declaration change.
            if frame.parser_branch_advance_samples.is_some() {
                processor.mark_next_access_unit_as_branch_restart();
                self.report.borrow_mut().branch_restart_output_offsets
                    .push(before.input_bytes as u64);
            }
            processor.push_bytes(&frame.compressed_bytes, |au| {
                patched.extend_from_slice(au.bytes);
                Ok(())
            }).context("calculating and patching selected TrueHD output access unit")?;
            let summary = processor.summary();
            ensure!(summary.access_units == before.access_units.saturating_add(1),
                "selected output frame did not produce exactly one complete TrueHD access unit");
            ensure!(summary.last_complete_au_end_offset == summary.input_bytes,
                "selected output frame left unclassified bytes after TrueHD access-unit extraction");
            ensure!(summary.parse_errors == 0 && summary.decode_errors == 0,
                "selected TrueHD output failed its in-stream parser/decoder audit");
            ensure!(patched.len() > 0,
                "selected TrueHD output access unit produced no patched bytes");
            frame.compressed_bytes = patched;
            let mut report = self.report.borrow_mut();
            report.access_units = summary.access_units;
            report.lossless_checks_examined = summary.lossless_checks_examined;
            report.lossless_check_mismatches = summary.lossless_check_mismatches;
            let new_mismatches = summary.lossless_mismatch_details
                .iter()
                .skip(before.lossless_mismatch_details.len())
                .cloned()
                .map(|mut mismatch| {
                    mismatch.play_item_index = Some(frame.play_item_index);
                    mismatch.clip_id = Some(frame.clip_id.clone());
                    mismatch.source_offset = Some(frame.source_offset);
                    mismatch.playlist_pts_90khz_subticks = frame.pts_90khz_subticks;
                    mismatch.pes_anchors = frame.provenance.pes_anchors.clone();
                    mismatch.physical_sources = frame.provenance.physical_sources.clone();
                    mismatch
                });
            report.lossless_mismatch_details.extend(new_mismatches);
            report.lossless_mismatch_details_omitted = summary.lossless_mismatch_details_omitted;
            report.restart_headers_patched = summary.restart_headers_patched;
            report.substreams_reintegrity_updated = summary.substreams_reintegrity_updated;
        }
        if let Some(validator) = self.validator.as_mut() {
            if frame.parser_branch_advance_samples.is_some() {
                validator.mark_next_access_unit_as_branch_restart();
            }
            validator.push_bytes(&frame.compressed_bytes)
                .context("independently validating patched selected TrueHD output access unit")?;
        }
        self.inner.write_frame(frame)
    }
}

/// Discards selected compressed frames while preserving the normal streaming
/// analysis, timing and boundary-selection path. Intended for diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiscardPlaylistFrameSink;

impl PlaylistFrameSink for DiscardPlaylistFrameSink {
    fn write_frame(&mut self, _frame: StreamFrame) -> Result<()> {
        Ok(())
    }
}

/// Synchronous observation hooks for the authoritative playlist frame pipeline.
/// `on_frame` runs after playlist PTS mapping and before IN/OUT trimming, so it
/// sees every complete candidate. `on_selection_decision` reports decisions
/// made by the shared boundary selector. Implementations should write large
/// evidence incrementally and must not retain frame payloads or PCM beyond the
/// callback except for a deliberately bounded boundary window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MplsTrimReason { BeforeIn, AfterOut }

pub trait PlaylistFrameObserver {
    fn on_frame(&mut self, _frame: &StreamFrame) -> Result<()> { Ok(()) }

    /// Reports a complete frame rejected by the writer's playlist-global MPLS interval policy.
    fn on_mpls_trimmed_out(&mut self, _frame: &StreamFrame, _reason: MplsTrimReason) -> Result<()> { Ok(()) }

    /// Called only for frames whose presentation intervals overlap the valid
    /// playlist timeline, immediately before the shared boundary selector sees them.
    fn on_trimmed_frame(&mut self, _frame: &StreamFrame) -> Result<()> { Ok(()) }

    fn on_selection_decision(&mut self, _decision: &FrameSelectionDecision) -> Result<()> { Ok(()) }
}

impl<W: Write> PlaylistFrameSink for W {
    fn write_frame(&mut self, frame: StreamFrame) -> Result<()> {
        self.write_all(&frame.compressed_bytes)
            .context("writing selected streamed compressed frame")
    }
}

const MAX_INTERLEAVED_PENDING_FRAMES: usize = 8192;
const MAX_INTERLEAVED_PENDING_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterleavedStreamMergeReport {
    pub selected_truehd_frame_count: usize,
    pub selected_ac3_frame_count: usize,
    pub output_bytes: u64,
    pub initial_offset_90khz_subticks: i64,
    pub max_pending_frames: usize,
    pub max_pending_payload_bytes: usize,
    pub ordering: String,
}

struct InterleavedFrameMergeWriter<W: Write> {
    writer: W,
    pending: Vec<StreamFrame>,
    pending_bytes: usize,
    latest_pts: [Option<i64>; 2],
    latest_item: [Option<usize>; 2],
    first_pts: [Option<i64>; 2],
    last_emitted_key: Option<(i64, usize, u64, u8)>,
    selected_truehd_frame_count: usize,
    selected_ac3_frame_count: usize,
    output_bytes: u64,
    max_pending_frames: usize,
    max_pending_payload_bytes: usize,
    max_pending_frame_limit: usize,
    max_pending_payload_limit: usize,
    finished: bool,
}

impl<W: Write> InterleavedFrameMergeWriter<W> {
    fn new(writer: W) -> Self {
        Self::new_with_limits(writer, MAX_INTERLEAVED_PENDING_FRAMES, MAX_INTERLEAVED_PENDING_PAYLOAD_BYTES)
    }

    fn new_with_limits(writer: W, max_pending_frame_limit: usize, max_pending_payload_limit: usize) -> Self {
        Self {
            writer,
            pending: Vec::new(),
            pending_bytes: 0,
            latest_pts: [None, None],
            latest_item: [None, None],
            first_pts: [None, None],
            last_emitted_key: None,
            selected_truehd_frame_count: 0,
            selected_ac3_frame_count: 0,
            output_bytes: 0,
            max_pending_frames: 0,
            max_pending_payload_bytes: 0,
            max_pending_frame_limit,
            max_pending_payload_limit,
            finished: false,
        }
    }

    fn codec_order(codec: StreamCodec) -> usize {
        match codec {
            StreamCodec::TrueHd => 0,
            StreamCodec::Ac3 => 1,
        }
    }

    fn frame_key(frame: &StreamFrame) -> (i64, usize, u64, u8) {
        (
            frame.pts_90khz_subticks.expect("merge frames must have playlist PTS"),
            frame.play_item_index,
            frame.source_offset,
            Self::codec_order(frame.codec) as u8,
        )
    }

    fn sort_pending(&mut self) {
        self.pending.sort_by_key(Self::frame_key);
    }

    fn emit_frame(&mut self, frame: StreamFrame) -> Result<()> {
        self.writer.write_all(&frame.compressed_bytes)
            .context("writing PTS-ordered interleaved frame")?;
        self.output_bytes = self.output_bytes.checked_add(frame.compressed_bytes.len() as u64)
            .context("interleaved output byte count overflow")?;
        self.last_emitted_key = Some(Self::frame_key(&frame));
        match frame.codec {
            StreamCodec::TrueHd => self.selected_truehd_frame_count += 1,
            StreamCodec::Ac3 => self.selected_ac3_frame_count += 1,
        }
        Ok(())
    }

    fn emit_ready_before(&mut self, watermark: i64) -> Result<()> {
        self.sort_pending();
        let ready_count = self.pending.partition_point(|frame|
            frame.pts_90khz_subticks.expect("validated PTS") < watermark
        );
        let ready: Vec<_> = self.pending.drain(..ready_count).collect();
        for frame in ready {
            self.pending_bytes = self.pending_bytes.saturating_sub(frame.compressed_bytes.len());
            self.emit_frame(frame)?;
        }
        Ok(())
    }

    fn push(&mut self, frame: StreamFrame) -> Result<()> {
        ensure!(!self.finished, "cannot add frames after interleaved merge EOF");
        let pts = frame.pts_90khz_subticks
            .context("interleaved frame has no trustworthy playlist PTS")?;
        let codec = Self::codec_order(frame.codec);
        let key = Self::frame_key(&frame);
        if let Some(last_emitted) = self.last_emitted_key {
            ensure!(key >= last_emitted,
                "interleaved frame at PTS {} would precede already-written ordering key {:?}; refusing unbounded reordering",
                pts, last_emitted);
        }
        if let Some(previous_item) = self.latest_item[codec] {
            ensure!(frame.play_item_index >= previous_item,
                "interleaved {:?} frame moved backwards from PlayItem {} to {}",
                frame.codec, previous_item, frame.play_item_index);
            if frame.play_item_index == previous_item {
                if let Some(previous_pts) = self.latest_pts[codec] {
                    ensure!(pts >= previous_pts,
                        "non-monotonic interleaved {:?} PTS within PlayItem {}: {} follows {}",
                        frame.codec, frame.play_item_index, pts, previous_pts);
                }
            }
        } else {
            self.first_pts[codec] = Some(pts);
        }
        self.latest_item[codec] = Some(frame.play_item_index);
        self.latest_pts[codec] = Some(pts);
        self.pending_bytes = self.pending_bytes.checked_add(frame.compressed_bytes.len())
            .context("interleaved pending payload byte count overflow")?;
        self.pending.push(frame);

        // Record and enforce the actual transient high-water mark before any
        // watermark flush can release frames.
        self.max_pending_frames = self.max_pending_frames.max(self.pending.len());
        self.max_pending_payload_bytes = self.max_pending_payload_bytes.max(self.pending_bytes);
        ensure!(self.pending.len() <= self.max_pending_frame_limit,
            "interleaved merge exceeded its bounded pending-frame limit ({})", self.max_pending_frame_limit);
        ensure!(self.pending_bytes <= self.max_pending_payload_limit,
            "interleaved merge exceeded its bounded pending-payload limit ({} bytes)", self.max_pending_payload_limit);

        // A watermark is valid only when both codec streams have reached the
        // same PlayItem. At a PlayItem transition, the first retained frame may
        // be before IN_TIME, so pause emission until both codecs expose that
        // item's lower bound. The global last-emitted key guards any overlap
        // larger than the bounded look-ahead can safely accommodate.
        if self.latest_item[0].is_some()
            && self.latest_item[0] == self.latest_item[1]
        {
            let watermark = self.latest_pts[0].unwrap().min(self.latest_pts[1].unwrap());
            self.emit_ready_before(watermark)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<InterleavedStreamMergeReport> {
        ensure!(!self.finished, "interleaved merge was already finalised");
        self.finished = true;
        ensure!(self.first_pts[0].is_some(), "interleaved output contains no selected TrueHD frames");
        ensure!(self.first_pts[1].is_some(), "interleaved output contains no selected AC-3 frames");
        self.sort_pending();
        self.pending_bytes = 0;
        for frame in std::mem::take(&mut self.pending) {
            self.emit_frame(frame)?;
        }
        self.writer.flush().context("flushing interleaved output")?;
        Ok(InterleavedStreamMergeReport {
            selected_truehd_frame_count: self.selected_truehd_frame_count,
            selected_ac3_frame_count: self.selected_ac3_frame_count,
            output_bytes: self.output_bytes,
            initial_offset_90khz_subticks: self.first_pts[0].unwrap().min(self.first_pts[1].unwrap()),
            max_pending_frames: self.max_pending_frames,
            max_pending_payload_bytes: self.max_pending_payload_bytes,
            ordering: "frames sorted by reconstructed playlist PTS; equal-PTS frames use PlayItem index, source elementary offset, then TrueHD before AC-3; online watermark merge".to_string(),
        })
    }
}

#[derive(Clone)]
pub struct InterleavedFrameSink<W: Write> {
    shared: Rc<RefCell<InterleavedFrameMergeWriter<W>>>,
}

pub(crate) struct InterleavedFrameMergeHandle<W: Write> {
    shared: Rc<RefCell<InterleavedFrameMergeWriter<W>>>,
}

impl<W: Write> InterleavedFrameSink<W> {
    pub(crate) fn pair(writer: W) -> (Self, Self, InterleavedFrameMergeHandle<W>) {
        let shared = Rc::new(RefCell::new(InterleavedFrameMergeWriter::new(writer)));
        (
            Self { shared: Rc::clone(&shared) },
            Self { shared: Rc::clone(&shared) },
            InterleavedFrameMergeHandle { shared },
        )
    }
}

impl<W: Write> InterleavedFrameMergeHandle<W> {
    pub(crate) fn finish(self) -> Result<(InterleavedStreamMergeReport, W)> {
        let mut merge = Rc::try_unwrap(self.shared)
            .map_err(|_| anyhow::anyhow!("interleaved codec writers still hold merge references"))?
            .into_inner();
        let report = merge.finish()?;
        Ok((report, merge.writer))
    }
}

pub(crate) struct TeePlaylistFrameSink<W: Write, B> {
    first: W,
    second: B,
}

impl<W: Write, B> TeePlaylistFrameSink<W, B> {
    pub(crate) fn new(first: W, second: B) -> Self {
        Self { first, second }
    }

    pub(crate) fn into_parts(self) -> (W, B) {
        (self.first, self.second)
    }
}

impl<W: Write, B: PlaylistFrameSink> PlaylistFrameSink for TeePlaylistFrameSink<W, B> {
    fn write_frame(&mut self, frame: StreamFrame) -> Result<()> {
        self.first.write_all(&frame.compressed_bytes)
            .context("writing separate codec stream from tee sink")?;
        self.second.write_frame(frame)
    }
}

impl<W: Write> PlaylistFrameSink for InterleavedFrameSink<W> {
    fn write_frame(&mut self, mut frame: StreamFrame) -> Result<()> {
        // PCM and provenance have already served their purpose in the
        // codec-specific boundary selector. The interleaver needs only the
        // ordering key and compressed bytes; release potentially much larger
        // decoded PCM buffers before retaining a frame in its merge window.
        frame.clip_id.clear();
        frame.connection_condition = None;
        frame.duration_90khz_subticks = None;
        frame.major_sync = None;
        frame.pcm = None;
        frame.pcm_decode_error = None;
        frame.provenance = FrameProvenance::default();
        self.shared.borrow_mut().push(frame)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistStreamWriterReport {
    pub selected_frame_count: usize,
    pub dropped_frame_count: usize,
    pub output_bytes: u64,
    pub max_pending_frames: usize,
    pub max_pending_payload_bytes: usize,
    pub pcm_decode_failure_count: usize,
    pub per_play_item_frame_counts: Vec<usize>,
    pub initial_offset_90khz_subticks: Option<i64>,
    pub timeline_frame_count: usize,
    /// Sum of selected output-frame durations, excluding removed duplicates.
    pub selected_duration_90khz_subticks: Option<i64>,
    pub timeline_gap_count: usize,
    pub timeline_overlap_count: usize,
    /// Backwards PTS transitions in selected-frame emission order.
    pub timeline_pts_regression_count: usize,
    pub largest_gap_90khz_subticks: i64,
    pub largest_overlap_90khz_subticks: i64,
    /// Present when in-stream TrueHD lossless auditing/repair was enabled.
    pub truehd_lossless_check_count: Option<usize>,
    pub truehd_lossless_check_mismatch_count: Option<usize>,
    pub truehd_lossless_mismatch_details: Vec<crate::TrueHdLosslessMismatch>,
    pub truehd_lossless_mismatch_details_omitted: usize,
    pub truehd_restart_headers_repaired: Option<usize>,
    pub truehd_substreams_reintegrity_updated: Option<usize>,
    /// Source-confirmed branch restart offsets in the assembled TrueHD output
    /// that remain after conservative normalisation.
    pub truehd_branch_restart_output_offsets: Vec<u64>,
    /// Source-confirmed rate-only branch points normalised without changing
    /// input_timing or output_timing.
    pub truehd_normalized_branch_output_offsets: Vec<u64>,
    /// Independent validator summary from the same in-memory bytes sent to the sink.
    pub truehd_output_validation: Option<crate::TrueHdValidationSummary>,
}

/// Checked arithmetic shared by the streaming writer and diagnostic duration reports.
pub(crate) fn checked_accumulate_duration(total: i64, duration: i64) -> Option<i64> {
    total.checked_add(duration)
}

pub(crate) fn checked_remove_duration(total: i64, removed: i64) -> Option<i64> {
    total.checked_sub(removed)
}

/// Update continuity statistics as selected frames are emitted. Only the preceding
/// interval is retained. A backwards PTS transition is reported separately rather
/// than silently sorted into a different timeline.
fn record_continuity_interval(
    report: &mut PlaylistStreamWriterReport,
    previous: &mut Option<(i64, i64)>,
    pts: i64,
    duration: i64,
) {
    report.timeline_frame_count = report.timeline_frame_count.saturating_add(1);
    if let Some((previous_pts, previous_duration)) = *previous {
        if pts < previous_pts {
            report.timeline_pts_regression_count =
                report.timeline_pts_regression_count.saturating_add(1);
        } else {
            let previous_end = previous_pts.saturating_add(previous_duration);
            let delta = pts.saturating_sub(previous_end);
            if delta > 0 {
                report.timeline_gap_count = report.timeline_gap_count.saturating_add(1);
                report.largest_gap_90khz_subticks =
                    report.largest_gap_90khz_subticks.max(delta);
            } else if delta < 0 {
                report.timeline_overlap_count = report.timeline_overlap_count.saturating_add(1);
                report.largest_overlap_90khz_subticks =
                    report.largest_overlap_90khz_subticks.max(delta.saturating_abs());
            }
        }
    }
    *previous = Some((pts, duration));
}

/// A single-codec streaming playlist writer.
///
/// Frames arrive in elementary-stream order and are mapped into concatenated
/// playlist time. A frame is temporally eligible when its half-open presentation
/// interval overlaps any valid PlayItem interval. This deliberately allows an
/// incoming clip's pre-IN frames to fill the preceding PlayItem's playlist
/// interval, and allows a frame straddling the final OUT to be retained. A frame
/// is trimmed only when its complete interval is outside the playlist timeline.
///
/// The writer then applies the bounded adjacent-PlayItem PCM selector and writes
/// accepted compressed bytes directly to the supplied writer. No frame timeline
/// or playlist-wide payload collection is constructed.
pub struct PlaylistStreamWriter<W: PlaylistFrameSink> {
    codec: StreamCodec,
    strategy: FrameMatchingStrategy,
    truehd_output_clock_states: HashMap<usize, TrueHdOutputClockState>,
    items: Vec<StreamPlaylistItem>,
    item_positions: HashMap<usize, usize>,
    playlist_windows: Vec<(i64, i64)>,
    mapper: PlaylistPtsMapper,
    writer: W,
    window: Option<WindowState>,
    queue: crate::BoundaryFrameQueue,
    report: PlaylistStreamWriterReport,
    last_continuity_interval: Option<(i64, i64)>,
    observer: Option<Box<dyn PlaylistFrameObserver>>,
    finished: bool,
}

impl<W: PlaylistFrameSink> PlaylistStreamWriter<W> {
    pub fn new(codec: StreamCodec, items: Vec<StreamPlaylistItem>, writer: W) -> Result<Self> {
        ensure!(!items.is_empty(), "streaming playlist writer needs at least one PlayItem");
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                ensure!(items[index - 1].timing.play_item_index < item.timing.play_item_index,
                    "streaming PlayItems must be in strictly increasing playlist order");
                ensure!(matches!(item.connection_condition, Some(5 | 6)),
                    "PlayItem {} has unsupported or missing connection condition {:?}; refusing to flatten it",
                    item.timing.play_item_index, item.connection_condition);
            }
        }
        let strategy = items[0].frame_matching_strategy;
        ensure!(items.iter().all(|item| item.frame_matching_strategy == strategy),
            "all PlayItems in a playlist writer must use the same frame-matching strategy");
        let timings = items.iter().map(|item| item.timing).collect();
        let mut item_positions = HashMap::with_capacity(items.len());
        let mut playlist_windows = Vec::with_capacity(items.len());
        let mut playlist_base = 0i128;
        let scale = i128::from(crate::PTS_SUBTICKS_PER_TICK);
        for (position, item) in items.iter().enumerate() {
            item_positions.insert(item.timing.play_item_index, position);
            let start = playlist_base;
            let end = start + i128::from(item.timing.out_time_45khz - item.timing.in_time_45khz) * 2 * scale;
            playlist_windows.push((
                i64::try_from(start).context("playlist IN window exceeds signed PTS range")?,
                i64::try_from(end).context("playlist OUT window exceeds signed PTS range")?,
            ));
            playlist_base = end;
        }
        let mut report = PlaylistStreamWriterReport::default();
        report.per_play_item_frame_counts = vec![0; items.len()];
        Ok(Self {
            codec,
            strategy,
            truehd_output_clock_states: HashMap::new(),
            mapper: PlaylistPtsMapper::new(timings)?,
            items,
            item_positions,
            playlist_windows,
            writer,
            window: None,
            queue: crate::BoundaryFrameQueue::new_with_strategy(codec, strategy),
            report,
            last_continuity_interval: None,
            observer: None,
            finished: false,
        })
    }

    /// Attach a synchronous observer without changing frame selection or sink behaviour.
    pub fn set_observer<O: PlaylistFrameObserver + 'static>(&mut self, observer: O) {
        self.observer = Some(Box::new(observer));
    }

    /// Callback suitable for demux_segmented_pid_to_mixed_processors_with_provenance.
    pub fn push_truehd_au(
        &mut self,
        au: TrueHdAccessUnit<'_>,
        provenance: FrameProvenance,
    ) -> Result<Vec<FrameSelectionDecision>> {
        ensure!(!self.finished, "cannot feed frames after playlist writer EOF");
        ensure!(self.codec == StreamCodec::TrueHd, "TrueHD AU sent to a non-TrueHD playlist writer");
        let (clip_id, connection_condition, play_item_index) = {
            let (item, play_item_index) = self.item_for_provenance(&provenance)?;
            (item.clip_id.clone(), item.connection_condition, play_item_index)
        };
        let effective_output_timing_16 = if self.strategy == FrameMatchingStrategy::None {
            None
        } else {
            self.truehd_output_clock_states
                .entry(play_item_index)
                .or_default()
                .observe(au.major_sync, &au.restart_output_timings, au.decoded_samples)
        };
        let mut frame = if self.strategy == FrameMatchingStrategy::Pcm {
            StreamFrame::from_truehd(
                au, provenance, play_item_index, clip_id,
                connection_condition, None,
            )?
        } else {
            StreamFrame::from_truehd_without_pcm(
                au, provenance, play_item_index, clip_id,
                connection_condition, None,
            )?
        };
        frame.truehd_effective_output_timing_16 = effective_output_timing_16;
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
        let mut frame = if self.strategy == FrameMatchingStrategy::Pcm {
            StreamFrame::from_ac3_with_native_pcm(
                candidate, bytes, provenance, play_item_index, item.clip_id.clone(),
                item.connection_condition, None,
            )?
        } else {
            // Decoder-flag TrueHD matching and extraction-only mode do not
            // need AC-3 PCM boundary analysis.
            StreamFrame::from_ac3(
                candidate, bytes, provenance, play_item_index, item.clip_id.clone(),
                item.connection_condition, None, None,
            )?
        };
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
        let position = *self.item_positions.get(&play_item_index)
            .context("streamed frame belongs to a PlayItem outside this playlist")?;
        let item = &self.items[position];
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
        if let Some(observer) = self.observer.as_mut() {
            observer.on_frame(&frame)?;
        }

        let mut decisions = Vec::new();
        if self.window.as_ref().is_some_and(|window|
            frame.play_item_index != window.play_item_index
        ) {
            decisions.extend(self.finish_window()?);
        }

        if self.window.is_none() {
            self.window = Some(WindowState {
                play_item_index: frame.play_item_index,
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

        if self.frame_overlaps_playlist_windows(pts, frame.duration_90khz_subticks)? {
            self.window.as_mut().expect("window exists").eligible_count += 1;
            decisions.extend(self.queue_frame(frame)?);
        } else {
            let first_start = self.playlist_windows.first()
                .context("playlist has no presentation windows")?.0;
            let reason = match frame.duration_90khz_subticks {
                Some(duration) => {
                    let end = pts.checked_add(duration)
                        .context("frame presentation interval overflow")?;
                    if end <= first_start {
                        MplsTrimReason::BeforeIn
                    } else {
                        MplsTrimReason::AfterOut
                    }
                }
                None => MplsTrimReason::AfterOut,
            };
            if let Some(observer) = self.observer.as_mut() {
                observer.on_mpls_trimmed_out(&frame, reason)?;
            }
        }

        self.update_pending_high_water();
        Ok(decisions)
    }

    /// Test the complete half-open frame interval against every valid playlist
    /// interval. The mapper expresses all PlayItems in one concatenated time
    /// domain; using only the source item's own IN/OUT would incorrectly discard
    /// valid incoming preroll (or outgoing tail) that overlaps an adjacent item.
    fn frame_overlaps_playlist_windows(
        &self,
        pts: i64,
        duration: Option<i64>,
    ) -> Result<bool> {
        if let Some(duration) = duration {
            ensure!(duration > 0, "frame duration must be positive for playlist trimming");
            let frame_end = pts.checked_add(duration)
                .context("frame presentation interval overflow")?;
            return Ok(self.playlist_windows.iter().any(|(window_start, window_end)|
                pts < *window_end && frame_end > *window_start
            ));
        }

        // Without a known duration we cannot prove that a frame beginning before
        // the playlist start is wholly outside it. Retain it rather than make an
        // unsafe trim; a frame beginning at/after final OUT is certainly outside.
        let last_end = self.playlist_windows.last()
            .context("playlist has no presentation windows")?.1;
        // The mapper constructs adjacent, gapless playlist intervals. Without
        // a duration, every start before final OUT is conservatively retained.
        Ok(pts < last_end)
    }

    fn finish_window(&mut self) -> Result<Vec<FrameSelectionDecision>> {
        let Some(window) = self.window.take() else { return Ok(Vec::new()); };
        ensure!(window.eligible_count > 0,
            "PlayItem {} has no frame interval overlapping the playlist presentation timeline",
            window.play_item_index);
        Ok(Vec::new())
    }

    fn queue_frame(&mut self, frame: StreamFrame) -> Result<Vec<FrameSelectionDecision>> {
        if let Some(observer) = self.observer.as_mut() {
            observer.on_trimmed_frame(&frame)?;
        }
        let writer = &mut self.writer;
        let report = &mut self.report;
        let previous_interval = &mut self.last_continuity_interval;
        let decisions = self.queue.push(frame, |selected| {
            let selected_bytes = selected.compressed_bytes.len() as u64;
            let selected_pts = selected.pts_90khz_subticks
                .context("selected streamed frame has no playlist PTS")?;
            let selected_item = selected.play_item_index;
            let selected_duration = selected.duration_90khz_subticks;
            writer.write_frame(selected)?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.selected_duration_90khz_subticks = match (report.selected_duration_90khz_subticks, selected_duration) {
                (Some(total), Some(duration)) => checked_accumulate_duration(total, duration),
                (None, Some(duration)) if report.selected_frame_count == 1 => Some(duration),
                _ => None,
            };
            report.output_bytes = report.output_bytes
                .checked_add(selected_bytes)
                .context("streamed playlist output byte count overflow")?;
            if report.initial_offset_90khz_subticks.is_none() {
                report.initial_offset_90khz_subticks = Some(selected_pts);
            }
            let item_index = selected_item.checked_sub(1)
                .context("streamed PlayItem index is not one-based")?;
            let item_count = report.per_play_item_frame_counts.get_mut(item_index)
                .context("selected frame PlayItem is outside the playlist report")?;
            *item_count = item_count.saturating_add(1);
            if let Some(duration) = selected_duration {
                record_continuity_interval(report, previous_interval, selected_pts, duration);
            }
            Ok(())
        })?;
        if let Some(observer) = self.observer.as_mut() {
            for decision in &decisions {
                observer.on_selection_decision(decision)?;
            }
        }
        self.report.dropped_frame_count = self.report.dropped_frame_count
            .saturating_add(decisions.iter().filter(|decision|
                decision.disposition == FrameDisposition::Dropped
            ).count());
        Ok(decisions)
    }

    fn update_pending_high_water(&mut self) {
        self.report.max_pending_frames = self.report.max_pending_frames.max(
            self.queue.max_pending_frames_observed()
        );
        self.report.max_pending_payload_bytes = self.report.max_pending_payload_bytes.max(
            self.queue.max_pending_payload_bytes_observed()
        );
    }

    pub fn finish(&mut self) -> Result<PlaylistStreamWriterReport> {
        ensure!(!self.finished, "playlist stream writer was already finalised");
        self.finished = true;
        self.finish_window()?;
        let writer = &mut self.writer;
        let report = &mut self.report;
        let previous_interval = &mut self.last_continuity_interval;
        let final_decisions = self.queue.finish_decisions(|selected| {
            let selected_bytes = selected.compressed_bytes.len() as u64;
            let selected_pts = selected.pts_90khz_subticks
                .context("final selected streamed frame has no playlist PTS")?;
            let selected_item = selected.play_item_index;
            let selected_duration = selected.duration_90khz_subticks;
            writer.write_frame(selected)?;
            report.selected_frame_count = report.selected_frame_count.saturating_add(1);
            report.selected_duration_90khz_subticks = match (report.selected_duration_90khz_subticks, selected_duration) {
                (Some(total), Some(duration)) => checked_accumulate_duration(total, duration),
                (None, Some(duration)) if report.selected_frame_count == 1 => Some(duration),
                _ => None,
            };
            report.output_bytes = report.output_bytes
                .checked_add(selected_bytes)
                .context("final streamed playlist output byte count overflow")?;
            if report.initial_offset_90khz_subticks.is_none() {
                report.initial_offset_90khz_subticks = Some(selected_pts);
            }
            let item_index = selected_item.checked_sub(1)
                .context("final streamed PlayItem index is not one-based")?;
            let item_count = report.per_play_item_frame_counts.get_mut(item_index)
                .context("final selected frame PlayItem is outside the playlist report")?;
            *item_count = item_count.saturating_add(1);
            if let Some(duration) = selected_duration {
                record_continuity_interval(report, previous_interval, selected_pts, duration);
            }
            Ok(())
        })?;
        for decision in &final_decisions {
            if let Some(observer) = self.observer.as_mut() {
                observer.on_selection_decision(decision)?;
            }
            if decision.disposition == FrameDisposition::Dropped {
                self.report.dropped_frame_count = self.report.dropped_frame_count.saturating_add(1);
            }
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

    #[test]
    fn minor_sync_effective_output_clock_is_inferred_from_major_sync_and_wraps() {
        let mut state = TrueHdOutputClockState::default();
        let restart = crate::audio_split::TrueHdRestartTiming {
            presentation_index: 0,
            block_index: 0,
            restart_sync_word: 0xf872,
            output_timing_16: 65_530,
        };
        assert_eq!(state.observe(true, &[restart], Some(10)), Some(65_530));
        assert_eq!(state.observe(false, &[], Some(20)), Some(4));
        assert_eq!(state.observe(false, &[], Some(5)), Some(24));
    }

    #[test]
    fn minor_sync_clock_is_unavailable_without_a_preceding_major_sync() {
        let mut state = TrueHdOutputClockState::default();
        assert_eq!(state.observe(false, &[], Some(10)), None);
    }

    fn merge_frame(codec: StreamCodec, item: usize, offset: u64, pts: i64, byte: u8) -> StreamFrame {
        StreamFrame {
            codec,
            play_item_index: item,
            clip_id: format!("clip-{item}"),
            connection_condition: Some(5),
            source_offset: offset,
            pts_90khz_subticks: Some(pts),
            duration_90khz_subticks: Some(1),
            truehd_filtered_offset: None,
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: None,
            truehd_restart_output_timings: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            ac3_frame_complete: None,
            ac3_header: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
            major_sync: None,
            pcm: None,
            pcm_decode_error: None,
            provenance: FrameProvenance {
                elementary_start: offset,
                elementary_end: offset + 1,
                ..FrameProvenance::default()
            },
            compressed_bytes: vec![byte],
        }
    }

    #[test]
    fn output_sink_independently_validates_the_patched_bytes_in_memory() {
        let mut extractor = truehd::process::extract::Extractor::default();
        extractor.push_bytes(truehd::process::EXAMPLE_DATA);
        let access_unit = extractor.next().expect("fixture contains an access unit").unwrap();
        let input = access_unit.data.to_vec();

        let mut frame = merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'x');
        frame.compressed_bytes = input.clone();
        frame.provenance.elementary_end = frame.compressed_bytes.len() as u64;

        let (mut sink, report) = TrueHdRepairingFrameSink::new(Vec::<u8>::new(), true).unwrap();
        sink.write_frame(frame).unwrap();
        let output = sink.into_inner();

        assert_eq!(output.len(), input.len());
        let report = report.borrow();
        let validation = report.validation_summary.as_ref()
            .expect("in-memory output validator was finalised with the sink");
        assert_eq!(validation.access_units, 1);
        assert_eq!(validation.parse_errors, 0);
        assert_eq!(validation.decode_errors, 0);
        assert_eq!(validation.lossless_check_mismatch_count, 0);
        assert_eq!(validation.restart_header_integrity_errors, 0);
        assert_eq!(validation.substream_parity_errors, 0);
        assert_eq!(validation.substream_crc_errors, 0);
    }

    #[test]
    fn continuity_accounting_is_constant_state_and_reports_pts_regressions() {
        let mut report = PlaylistStreamWriterReport::default();
        let mut previous = None;
        record_continuity_interval(&mut report, &mut previous, 100, 10);
        record_continuity_interval(&mut report, &mut previous, 115, 10);
        record_continuity_interval(&mut report, &mut previous, 90, 10);
        record_continuity_interval(&mut report, &mut previous, 100, 10);

        assert_eq!(report.timeline_frame_count, 4);
        assert_eq!(report.timeline_gap_count, 1);
        assert_eq!(report.largest_gap_90khz_subticks, 5);
        assert_eq!(report.timeline_overlap_count, 0);
        assert_eq!(report.timeline_pts_regression_count, 1);
        assert_eq!(previous, Some((100, 10)));
    }

    #[test]
    fn interleaved_sink_releases_pcm_and_provenance_before_pending_merge() {
        let (mut truehd_sink, _ac3_sink, _handle) =
            InterleavedFrameSink::pair(Vec::new());
        let mut pending = merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'x');
        pending.pcm = Some(crate::PcmFrame {
            sample_rate_hz: 48_000,
            channel_count: 2,
            samples: vec![0.25; 16_384],
        });
        pending.provenance.physical_sources.push(crate::PhysicalSourceSpan {
            elementary_start: 0,
            elementary_end: 1,
            segment_index: 0,
            path: "00001.m2ts".into(),
            play_item_index: Some(1),
            clip_id: Some("clip-1".into()),
            source_byte_start: 0,
            source_byte_end: 1,
        });
        truehd_sink.write_frame(pending).unwrap();
        let merge = truehd_sink.shared.borrow();
        assert!(merge.pending[0].pcm.is_none());
        assert!(merge.pending[0].provenance.physical_sources.is_empty());
        assert!(merge.pending[0].clip_id.is_empty());
        assert_eq!(merge.pending_bytes, 1);
    }

    #[test]
    fn online_merge_matches_global_pts_order_with_one_watermark_per_codec() {
        let mut merge = InterleavedFrameMergeWriter::new(Vec::new());
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'T')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 1, 200, b'U')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 2, 150, b'a')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 3, 250, b'b')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 4, 300, b'V')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 5, 350, b'c')).unwrap();

        let report = merge.finish().unwrap();
        assert_eq!(merge.writer, b"TaUbVc");
        assert_eq!(report.selected_truehd_frame_count, 3);
        assert_eq!(report.selected_ac3_frame_count, 3);
        assert_eq!(report.initial_offset_90khz_subticks, 100);
        assert_eq!(report.output_bytes, 6);
        assert_eq!(report.max_pending_frames, 3);
        assert_eq!(report.max_pending_payload_bytes, 3);
    }

    #[test]
    fn online_merge_handles_small_pts_regression_at_playitem_boundary() {
        let mut merge = InterleavedFrameMergeWriter::new(Vec::new());
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'a')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 1, 180, b'b')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 2, 120, b'c')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 3, 190, b'd')).unwrap();

        // The first retained frame of PlayItem 2 may be before its IN point,
        // and therefore slightly earlier than the outgoing PlayItem's tail.
        merge.push(merge_frame(StreamCodec::TrueHd, 2, 4, 170, b'e')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 2, 5, 175, b'f')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 2, 6, 220, b'g')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 2, 7, 230, b'h')).unwrap();

        merge.finish().unwrap();
        assert_eq!(merge.writer, b"acefbdgh");
    }

    #[test]
    fn equal_pts_uses_playitem_offset_then_truehd_before_ac3_tie_breaks() {
        let mut merge = InterleavedFrameMergeWriter::new(Vec::new());
        merge.push(merge_frame(StreamCodec::Ac3, 1, 30, 100, b'a')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 40, 100, b'T')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 2, 20, 100, b'd')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 2, 10, 100, b't')).unwrap();
        merge.finish().unwrap();
        assert_eq!(merge.writer, b"aTtd");
    }

    #[test]
    fn bounded_merge_fails_closed_when_one_codec_runs_too_far_ahead() {
        let mut merge = InterleavedFrameMergeWriter::new_with_limits(Vec::new(), 1, 1024);
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'a')).unwrap();
        assert!(merge.push(merge_frame(StreamCodec::TrueHd, 1, 1, 200, b'b')).is_err());
    }

    #[test]
    fn merge_fails_closed_if_a_later_frame_precedes_already_written_pts() {
        let mut merge = InterleavedFrameMergeWriter::new(Vec::new());
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'a')).unwrap();
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 1, 200, b'b')).unwrap();
        merge.push(merge_frame(StreamCodec::Ac3, 1, 2, 150, b'c')).unwrap();
        // The watermark has safely emitted PTS 100. A later playlist item
        // regressing below that already-written key cannot be repaired within
        // the bounded pending window, so the merge must fail rather than lie.
        assert!(merge.push(merge_frame(StreamCodec::TrueHd, 2, 3, 90, b'd')).is_err());
    }

    #[test]
    fn bounded_merge_fails_closed_on_pending_payload_byte_limit() {
        let mut merge = InterleavedFrameMergeWriter::new_with_limits(Vec::new(), 10, 3);
        merge.push(merge_frame(StreamCodec::TrueHd, 1, 0, 100, b'a')).unwrap();
        let mut large = merge_frame(StreamCodec::TrueHd, 1, 1, 200, b'b');
        large.compressed_bytes = vec![0; 3];
        assert!(merge.push(large).is_err());
    }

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
            truehd_filtered_offset: None,
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: None,
            truehd_restart_output_timings: Vec::new(),
            truehd_effective_output_timing_16: None,
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            ac3_frame_complete: None,
            ac3_header: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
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
                initial_timestamp_prefix_anchor: None,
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
                frame_matching_strategy: FrameMatchingStrategy::Pcm,
            },
            StreamPlaylistItem {
                timing: PlayItemTiming {
                    play_item_index: 2,
                    in_time_45khz: 0,
                    out_time_45khz: 100,
                },
                clip_id: "clip-2".into(),
                connection_condition: Some(5),
                frame_matching_strategy: FrameMatchingStrategy::Pcm,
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
        assert_eq!(report.selected_duration_90khz_subticks, Some(22 * 20 * crate::PTS_SUBTICKS_PER_TICK));
        assert_eq!(report.dropped_frame_count, 0);
        assert_eq!(output.len(), 44);
        assert_eq!(report.max_pending_frames, 3,
            "TrueHD PCM matching holds the outgoing AU, first incoming AU, and second incoming lookahead AU");
        assert!(report.max_pending_payload_bytes <= 6,
            "the three-AU lookahead should account for all temporarily buffered payload bytes");
        assert_eq!(
            output.chunks_exact(2).map(|bytes| (bytes[0], bytes[1])).collect::<Vec<_>>(),
            (0u8..=11).map(|index| (1u8, index))
                .chain((0u8..=9).map(|index| (2u8, index)))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn retains_preroll_and_boundary_straddling_frames_but_trims_wholly_external_intervals() {
        let items = vec![
            StreamPlaylistItem {
                timing: PlayItemTiming {
                    play_item_index: 1,
                    in_time_45khz: 100,
                    out_time_45khz: 200,
                },
                clip_id: "clip-1".into(),
                connection_condition: Some(5),
                frame_matching_strategy: FrameMatchingStrategy::Pcm,
            },
            StreamPlaylistItem {
                timing: PlayItemTiming {
                    play_item_index: 2,
                    in_time_45khz: 300,
                    out_time_45khz: 400,
                },
                clip_id: "clip-2".into(),
                connection_condition: Some(5),
                frame_matching_strategy: FrameMatchingStrategy::Pcm,
            },
        ];
        let mut writer = PlaylistStreamWriter::new(StreamCodec::TrueHd, items, Vec::new()).unwrap();

        // PlayItem 1 maps local PTS 170 to -30 ticks (wholly before the
        // playlist), while local PTS 190 maps to -10 and its 20-tick AU
        // straddles playlist start. The latter must be retained.
        for (index, pts) in [170, 190, 200, 220].into_iter().enumerate() {
            writer.push_frame(frame(1, index, pts)).unwrap();
        }

        // PlayItem 2 starts at playlist PTS 200. Its local PTS 590 maps to
        // playlist PTS 190, so this frame is valid preroll filling the prior
        // item's final 10 ticks. Local PTS 790 maps to 390 and straddles
        // final OUT at 400; local PTS 800 starts exactly at OUT and is dropped.
        for (index, pts) in [590, 600, 780, 790, 800].into_iter().enumerate() {
            writer.push_frame(frame(2, index, pts)).unwrap();
        }

        writer.finish().unwrap();
        let output = writer.into_inner().unwrap();
        let selected = output.chunks_exact(2)
            .map(|bytes| (bytes[0], bytes[1]))
            .collect::<Vec<_>>();
        assert_eq!(selected, vec![
            (1, 1), (1, 2), (1, 3),
            (2, 0), (2, 1), (2, 2), (2, 3),
        ]);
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

    #[derive(Clone, Default)]
    struct RecordingObserver {
        frames: Rc<RefCell<Vec<(usize, u64, usize)>>>,
        trimmed: Rc<RefCell<Vec<(usize, u64)>>>,
        decisions: Rc<RefCell<Vec<(u64, FrameDisposition, String)>>>,
    }

    impl PlaylistFrameObserver for RecordingObserver {
        fn on_frame(&mut self, frame: &StreamFrame) -> Result<()> {
            self.frames.borrow_mut().push((
                frame.play_item_index,
                frame.source_offset,
                frame.compressed_bytes.len(),
            ));
            Ok(())
        }

        fn on_trimmed_frame(&mut self, frame: &StreamFrame) -> Result<()> {
            self.trimmed.borrow_mut().push((frame.play_item_index, frame.source_offset));
            Ok(())
        }

        fn on_selection_decision(&mut self, decision: &FrameSelectionDecision) -> Result<()> {
            self.decisions.borrow_mut().push((
                decision.source_offset,
                decision.disposition,
                decision.reason.to_string(),
            ));
            Ok(())
        }
    }

    #[test]
    fn discard_sink_runs_shared_selection_and_observes_candidates_and_decisions() {
        let observer = RecordingObserver::default();
        let observed = observer.clone();
        let mut writer = PlaylistStreamWriter::new(
            StreamCodec::TrueHd, playlist_items(), DiscardPlaylistFrameSink,
        ).unwrap();
        writer.set_observer(observer);

        for item in 1..=2 {
            for index in 0..=11 {
                let mut candidate = frame(item, index, index as i64 * 20);
                if (item == 1 && index == 11) || (item == 2 && index == 0) {
                    candidate.pcm = Some(crate::PcmFrame {
                        sample_rate_hz: 48_000,
                        channel_count: 1,
                        samples: vec![0.25, 0.5, 0.75, 1.0],
                    });
                    candidate.major_sync = Some(item == 2);
                    if item == 2 {
                        candidate.truehd_decoder_duplicate = Some(true);
                    }
                }
                writer.push_frame(candidate).unwrap();
            }
        }
        let report = writer.finish().unwrap();
        let sink = writer.into_inner().unwrap();

        let frames = observed.frames.borrow();
        let trimmed = observed.trimmed.borrow();
        let decisions = observed.decisions.borrow();
        assert_eq!(frames.len(), 24, "observer sees all mapped candidates, including OUT-window frames");
        assert!(frames.iter().any(|(item, offset, _)| *item == 1 && *offset == 10_022));
        assert_eq!(trimmed.len(), 22, "trimmed observer excludes both OUT-window candidates");
        assert!(trimmed.iter().any(|(item, offset)| *item == 1 && *offset == 10_022),
            "the outgoing tail frame remains eligible because its interval is inside the playlist timeline");
        assert!(trimmed.iter().all(|(item, offset)|
            !(*item == 2 && (*offset == 20_020 || *offset == 20_022))
        ), "only incoming frames starting at or beyond the final playlist OUT are trimmed");
        assert_eq!(decisions.len(), 22, "each of the 22 in-window frames receives one selector decision");
        assert!(decisions.iter().any(|(_, disposition, reason)|
            *disposition == FrameDisposition::Dropped
                && reason == "dropped_outgoing_pcm_duplicate_before_incoming_major_sync"
        ));
        assert_eq!(report.selected_frame_count, 21);
        assert_eq!(report.dropped_frame_count, 1);
        assert_eq!(report.output_bytes, 42);
        assert_eq!(sink, DiscardPlaylistFrameSink);
    }
}


#[cfg(test)]
mod truehd_rate_only_branch_normalizer_tests {
    use super::*;

    fn frame(
        bytes: &[u8],
        output_timing: u16,
        branch_advance: Option<usize>,
    ) -> StreamFrame {
        let input_timing = u16::from_be_bytes([bytes[2], bytes[3]]);
        StreamFrame {
            codec: StreamCodec::TrueHd,
            play_item_index: 1,
            clip_id: "00875".to_string(),
            connection_condition: Some(5),
            source_offset: 0,
            pts_90khz_subticks: Some(0),
            duration_90khz_subticks: Some(117_600),
            truehd_filtered_offset: None,
            truehd_initial_timestamp_prefix: false,
            truehd_input_timing_16: Some(input_timing),
            truehd_restart_output_timings: vec![crate::audio_split::TrueHdRestartTiming {
                presentation_index: 0,
                block_index: 0,
                restart_sync_word: 0x31ea,
                output_timing_16: output_timing,
            }],
            truehd_effective_output_timing_16: Some(output_timing),
            parser_branch_advance_samples: branch_advance,
            parser_branch_valid: branch_advance.map(|_| true),
            parser_branch_failed_conditions: Vec::new(),
            truehd_decoder_duplicate: None,
            ac3_header: None,
            ac3_frame_complete: None,
            ac3_crc1_valid: None,
            ac3_crc2_valid: None,
            major_sync: Some(true),
            pcm: Some(crate::stream_selection::PcmFrame {
                sample_rate_hz: 48_000,
                channel_count: 2,
                samples: vec![0.0; 80],
            }),
            pcm_decode_error: None,
            provenance: Default::default(),
            compressed_bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn normalises_rate_only_branch_and_following_major_syncs_without_retiming() {
        let outgoing = [
            0x90, 0xec, 0x97, 0x10, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x87, 0x7d, 0x30, 0x7c, 0x00, 0x3e,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0xcf, 0x20,
        ];
        let incoming_first = [
            0xe1, 0xdd, 0x9d, 0x3c, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x86, 0x14, 0x30, 0x7c, 0x00, 0x3f,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0x6d, 0xd6,
        ];
        let incoming_second = [
            0xf1, 0xf4, 0x9d, 0x8b, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x86, 0x14, 0x30, 0x7c, 0x00, 0x3f,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0x6d, 0xd6,
        ];

        let mut normalizer = TrueHdRateOnlyBranchNormalizer::default();
        let mut outgoing = frame(&outgoing, 40_512, None);
        assert_eq!(
            normalizer.observe(&mut outgoing).unwrap(),
            TrueHdRateNormalization::NotApplied
        );

        let mut incoming = frame(&incoming_first, 40_552, Some(260));
        assert_eq!(
            normalizer.observe(&mut incoming).unwrap(),
            TrueHdRateNormalization::BranchPoint
        );
        assert_eq!(u16::from_be_bytes([
            incoming.compressed_bytes[18], incoming.compressed_bytes[19]
        ]) & 0x7fff, 1917);
        assert_eq!(u16::from_be_bytes([
            incoming.compressed_bytes[2], incoming.compressed_bytes[3]
        ]), 40_252);
        assert_eq!(incoming.truehd_effective_output_timing_16, Some(40_552));
        assert_eq!(incoming.parser_branch_advance_samples, None);

        let mut incoming_next = frame(&incoming_second, 40_592, None);
        assert_eq!(
            normalizer.observe(&mut incoming_next).unwrap(),
            TrueHdRateNormalization::Continuation
        );
        assert_eq!(u16::from_be_bytes([
            incoming_next.compressed_bytes[18], incoming_next.compressed_bytes[19]
        ]) & 0x7fff, 1917);
        assert_eq!(u16::from_be_bytes([
            incoming_next.compressed_bytes[2], incoming_next.compressed_bytes[3]
        ]), 40_331);
    }

    #[test]
    fn leaves_rate_change_untouched_when_output_clock_is_discontinuous() {
        let outgoing = [
            0x90, 0xec, 0x97, 0x10, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x87, 0x7d, 0x30, 0x7c, 0x00, 0x3e,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0xcf, 0x20,
        ];
        let incoming = [
            0xe1, 0xdd, 0x9d, 0x3c, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x86, 0x14, 0x30, 0x7c, 0x00, 0x3f,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0x6d, 0xd6,
        ];

        let mut normalizer = TrueHdRateOnlyBranchNormalizer::default();
        let mut outgoing = frame(&outgoing, 40_512, None);
        normalizer.observe(&mut outgoing).unwrap();
        let mut incoming = frame(&incoming, 40_553, Some(260));
        assert_eq!(
            normalizer.observe(&mut incoming).unwrap(),
            TrueHdRateNormalization::NotApplied
        );
        assert_eq!(incoming.parser_branch_advance_samples, Some(260));
        assert_eq!(u16::from_be_bytes([
            incoming.compressed_bytes[18], incoming.compressed_bytes[19]
        ]) & 0x7fff, 1556);
    }
}
