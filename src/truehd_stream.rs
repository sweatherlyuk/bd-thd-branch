//! Incremental TrueHD access-unit extraction, parsing and decoding.
//!
//! This processor owns the codec state across arbitrary input chunks. It never
//! stores a completed compressed AU: each AU is exposed to the caller during the
//! callback and can be written, compared, or released before the next AU is read.
//! Only the extractor's incomplete-AU/sync-search tail and codec state persist.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const MAX_UNCONSUMED_TRUEHD_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRUEHD_LOSSLESS_MISMATCH_DETAILS: usize = 256;
const MAX_TRUEHD_MODIFIED_AU_DETAILS: usize = 512;
const MAX_TRUEHD_CHANGED_RANGES_PER_AU: usize = 256;
use truehd::process::{
    decode::Decoder,
    extract::Extractor,
    parse::Parser,
};
use truehd::utils::errors::ExtractError;

/// A borrowed view of one complete TrueHD access unit.
///
/// The byte and PCM slices are valid only for the duration of the callback. A
/// consumer that needs to defer a boundary decision must copy that AU into its
/// own explicitly bounded pending-frame queue.
pub struct TrueHdAccessUnit<'a> {
    pub offset: usize,
    /// Stored restart-header check bytes in this source AU, indexed by presentation/block.
    pub restart_lossless_checks: Vec<TrueHdRestartLosslessCheck>,
    pub bytes: &'a [u8],
    pub major_sync: bool,
    pub input_timing_16: Option<u16>,
    pub initial_timestamp_prefix: bool,
    pub restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub parser_branch_advance_samples: Option<usize>,
    pub parser_branch_valid: Option<bool>,
    pub parser_branch_failed_conditions: Vec<String>,
    /// The stateful TrueHD decoder's native duplicate-time decision. None means
    /// parsing or decoding did not produce a trustworthy decision.
    pub decoder_duplicate: Option<bool>,
    pub decoded_samples: Option<usize>,
    pub sample_rate_hz: Option<u32>,
    pub channel_count: Option<usize>,
    /// Valid sample range only; the decoder buffer's unused capacity is excluded.
    pub pcm_samples: Option<&'a [[i32; 16]]>,
}

/// Cheap, copyable counters for hot-path progress checks. Unlike
/// TrueHdStreamSummary, this snapshot never clones diagnostic vectors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrueHdStreamProgress {
    pub input_bytes: usize,
    pub access_units: usize,
    pub parse_errors: usize,
    pub decode_errors: usize,
    pub last_complete_au_end_offset: usize,
    pub lossless_checks_examined: usize,
    pub lossless_check_mismatches: usize,
    pub lossless_mismatch_details_omitted: usize,
    pub lossless_mismatch_detail_count: usize,
    pub modified_access_unit_count: usize,
    pub modified_byte_count: usize,
    pub modified_access_units_omitted: usize,
    pub modified_access_unit_detail_count: usize,
    pub restart_headers_patched: usize,
    pub substreams_reintegrity_updated: usize,
}

/// One lossless-check mismatch observed before the selected-output repair patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdLosslessMismatch {
    pub output_access_unit_index: u64,
    pub output_access_unit_byte_offset: u64,
    pub presentation_index: usize,
    pub block_index: usize,
    pub stored_check: u8,
    pub calculated_check: u8,
    pub lossless_accumulator: u32,
    pub major_sync: bool,
    /// Filled by the selected-frame sink, which has the source provenance.
    pub play_item_index: Option<usize>,
    pub clip_id: Option<String>,
    pub source_offset: Option<u64>,
    pub playlist_pts_90khz_subticks: Option<i64>,
    pub pes_anchors: Vec<crate::PesFrameAnchor>,
    pub physical_sources: Vec<crate::PhysicalSourceSpan>,
}

/// A contiguous range of bytes changed by output repair. Offsets are relative to the AU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdChangedByteRange {
    pub offset: usize,
    pub original_hex: String,
    pub patched_hex: String,
}

/// Original stored lossless-check byte from one source AU restart header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdRestartLosslessCheck {
    pub presentation_index: usize,
    pub block_index: usize,
    pub output_timing_16: u16,
    pub stored_check: u8,
}

/// One restart header found while scanning an elementary stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdRestartCheckRecord {
    pub output_access_unit_index: u64,
    pub output_access_unit_byte_offset: u64,
    pub access_unit_length: usize,
    pub presentation_index: usize,
    pub block_index: usize,
    pub restart_sync_word: u16,
    pub output_timing_16: u16,
    pub stored_check: u8,
    pub calculated_check: Option<u8>,
    pub lossless_accumulator: Option<u32>,
    pub branch_restart: bool,
}

/// One restart-header lossless-check rewrite within a modified AU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdRestartHeaderModification {
    pub presentation_index: usize,
    pub block_index: usize,
    pub restart_sync_word: u16,
    pub output_timing_16: u16,
    /// Playlist presentation time of the containing AU, in 90 kHz subticks.
    /// Filled by the playlist sink when source timing provenance is available.
    #[serde(default)]
    pub playlist_pts_90khz_subticks: Option<i64>,
    pub original_lossless_check: u8,
    /// Stored check byte from the outgoing AU at the same presentation/block, if this
    /// AU is the incoming side of a confirmed duplicate boundary.
    #[serde(default)]
    pub outgoing_lossless_check: Option<u8>,
    pub patched_lossless_check: u8,
    pub lossless_accumulator: u32,
}

/// Complete audit record for an AU whose compressed bytes actually changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdModifiedAccessUnit {
    pub output_access_unit_index: u64,
    pub output_access_unit_byte_offset: u64,
    pub access_unit_length: usize,
    pub major_sync: bool,
    pub branch_restart: bool,
    pub changed_byte_count: usize,
    pub changed_byte_ranges: Vec<TrueHdChangedByteRange>,
    pub changed_byte_ranges_omitted: usize,
    pub restart_headers: Vec<TrueHdRestartHeaderModification>,
    /// Filled by the selected-frame sink, which owns playlist/source provenance.
    pub play_item_index: Option<usize>,
    pub clip_id: Option<String>,
    pub source_offset: Option<u64>,
    pub playlist_pts_90khz_subticks: Option<i64>,
    pub pes_anchors: Vec<crate::PesFrameAnchor>,
    pub physical_sources: Vec<crate::PhysicalSourceSpan>,
}

/// Counters and byte-frontier information for a completed logical stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrueHdStreamSummary {
    /// Complete restart-header inventory emitted by explicit forensic diagnostics.
    pub restart_check_records: Vec<TrueHdRestartCheckRecord>,
    pub input_bytes: usize,
    pub access_units: usize,
    pub extractor_errors: usize,
    pub parse_errors: usize,
    pub decode_errors: usize,
    pub last_complete_au_end_offset: usize,
    pub extractor_error_events: Vec<crate::mixed_split::TrueHdExtractorErrorEvent>,
    pub extractor_error_events_omitted: usize,
    /// Restart headers whose decoded-PCM lossless check was calculated.
    pub lossless_checks_examined: usize,
    /// Stored checks that differed from the calculated output-stream value.
    pub lossless_check_mismatches: usize,
    /// Bounded audit records for the mismatches counted above.
    pub lossless_mismatch_details: Vec<TrueHdLosslessMismatch>,
    /// Additional mismatches beyond the bounded detail-record limit.
    pub lossless_mismatch_details_omitted: usize,
    /// Number of AUs whose compressed bytes changed during repair.
    pub modified_access_unit_count: usize,
    /// Total number of compressed bytes changed across all repaired AUs.
    pub modified_byte_count: usize,
    /// Bounded records describing actual AU byte changes.
    pub modified_access_units: Vec<TrueHdModifiedAccessUnit>,
    /// Modified AUs beyond the bounded detail-record limit.
    pub modified_access_units_omitted: usize,
    /// Restart-header checks deliberately not compared at a seamless branch.
    pub lossless_checks_skipped_after_branch: usize,
    /// Restart headers whose stored lossless-check byte actually changed.
    /// This excludes headers that were examined and already contained the calculated value.
    pub restart_headers_patched: usize,
    /// Enclosing substream parity/CRC pairs regenerated during the write.
    pub substreams_reintegrity_updated: usize,
}

fn changed_byte_ranges(original: &[u8], patched: &[u8]) -> (Vec<TrueHdChangedByteRange>, usize, usize) {
    let mut ranges = Vec::new();
    let mut omitted = 0usize;
    let mut changed_bytes = 0usize;
    let mut index = 0usize;
    while index < original.len().min(patched.len()) {
        if original[index] == patched[index] {
            index += 1;
            continue;
        }
        let start = index;
        while index < original.len().min(patched.len()) && original[index] != patched[index] {
            index += 1;
        }
        changed_bytes = changed_bytes.saturating_add(index - start);
        if ranges.len() < MAX_TRUEHD_CHANGED_RANGES_PER_AU {
            let original_hex = original[start..index].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            let patched_hex = patched[start..index].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            ranges.push(TrueHdChangedByteRange { offset: start, original_hex, patched_hex });
        } else {
            omitted = omitted.saturating_add(1);
        }
    }
    (ranges, omitted, changed_bytes)
}

/// Stateful, forward-only TrueHD processor.
///
/// Feed it arbitrary chunks with `push_bytes`. The extractor, parser and decoder
/// remain alive between calls. Call `finish` exactly once at the actual logical
/// EOF; physical M2TS, PES and PlayItem boundaries must not call it.
pub struct TrueHdStreamProcessor {
    extractor: Extractor,
    parser: Parser,
    decoder: Decoder,
    summary: TrueHdStreamSummary,
    finished: bool,
    prefix_probe: Vec<u8>,
    allow_unclassified_gaps: bool,
    allowed_timestamp_prefix_ends: HashSet<usize>,
    repair_lossless_checks: bool,
    collect_lossless_checks: bool,
    /// The playlist selector can identify a branch from the source stream even
    /// when dropping the outgoing AU means the output parser no longer sees it.
    next_access_unit_is_branch_restart: bool,
    lossless_states: [crate::LosslessAuditState; 4],
}

impl Default for TrueHdStreamProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl TrueHdStreamProcessor {
    pub fn new() -> Self {
        Self {
            extractor: Extractor::default(),
            parser: Parser::default(),
            decoder: Decoder::default(),
            summary: TrueHdStreamSummary::default(),
            finished: false,
            prefix_probe: Vec::with_capacity(16),
            allow_unclassified_gaps: false,
            allowed_timestamp_prefix_ends: HashSet::new(),
            repair_lossless_checks: false,
            collect_lossless_checks: false,
            next_access_unit_is_branch_restart: false,
            lossless_states: std::array::from_fn(|_| crate::LosslessAuditState::default()),
        }
    }

    /// Construct a processor that recalculates and patches every restart-header
    /// lossless check, restart CRC, and enclosing substream integrity fields while
    /// the selected output stream is being written.
    pub fn new_with_lossless_repair() -> Self {
        let mut processor = Self::new();
        processor.repair_lossless_checks = true;
        processor
    }

    pub fn new_diagnostic() -> Self {
        let mut processor = Self::new();
        processor.allow_unclassified_gaps = true;
        processor.collect_lossless_checks = true;
        processor
    }

    /// Mark the filtered-stream end offset of a verified per-PlayItem 16-byte
    /// timestamp prefix. The prefix remains in the byte stream, but is not an AU.
    pub fn allow_timestamp_prefix_end(&mut self, filtered_end_offset: usize) {
        self.allowed_timestamp_prefix_ends.insert(filtered_end_offset);
    }

    /// Mark the next extracted AU as the incoming side of a source-confirmed
    /// playlist branch. The marker is consumed by exactly one AU.
    pub fn mark_next_access_unit_as_branch_restart(&mut self) {
        self.next_access_unit_is_branch_restart = true;
    }

    /// Supply another input chunk and synchronously deliver every complete AU
    /// now available. The callback runs before the processor advances to the
    /// next AU, so the completed compressed bytes need not accumulate.
    pub fn push_bytes<F>(&mut self, bytes: &[u8], mut on_access_unit: F) -> Result<()>
    where
        F: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        ensure!(!self.finished, "cannot feed TrueHD data after logical EOF");
        self.summary.input_bytes = self.summary.input_bytes
            .checked_add(bytes.len())
            .context("TrueHD input byte count overflow")?;
        if self.prefix_probe.len() < 16 {
            let take = (16 - self.prefix_probe.len()).min(bytes.len());
            self.prefix_probe.extend_from_slice(&bytes[..take]);
        }
        self.extractor.push_bytes(bytes);
        self.drain_available(&mut on_access_unit)?;
        let unconsumed = self.summary.input_bytes
            .saturating_sub(self.summary.last_complete_au_end_offset);
        ensure!(unconsumed <= MAX_UNCONSUMED_TRUEHD_BYTES,
            "TrueHD extractor retained more than {} MiB without completing an access unit",
            MAX_UNCONSUMED_TRUEHD_BYTES / (1024 * 1024));
        Ok(())
    }

    /// Finalise only at logical playlist EOF. A partial AU or unclassified tail
    /// is an error; an incomplete intermediate chunk is simply retained by the
    /// extractor until a later call to `push_bytes`.
    pub fn finish<F>(&mut self, mut on_access_unit: F) -> Result<TrueHdStreamSummary>
    where
        F: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        ensure!(!self.finished, "TrueHD stream processor was already finalised");
        self.drain_available(&mut on_access_unit)?;
        self.finished = true;

        ensure!(self.summary.access_units > 0, "no TrueHD access units were extracted");
        ensure!(
            self.summary.last_complete_au_end_offset == self.summary.input_bytes,
            "unclassified or incomplete TrueHD tail at logical EOF: last complete AU ends at {}, input ends at {} ({} bytes remain)",
            self.summary.last_complete_au_end_offset,
            self.summary.input_bytes,
            self.summary.input_bytes.saturating_sub(self.summary.last_complete_au_end_offset)
        );
        Ok(self.summary.clone())
    }

    /// Diagnostic finalisation records an incomplete tail instead of failing
    /// the observer run. Production/output finalisation remains strict via finish().
    pub fn finish_diagnostic<F>(&mut self, mut on_access_unit: F) -> Result<TrueHdStreamSummary>
    where
        F: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        ensure!(!self.finished, "TrueHD stream processor was already finalised");
        self.drain_available(&mut on_access_unit)?;
        self.finished = true;
        ensure!(self.summary.access_units > 0, "no TrueHD access units were extracted");
        if self.summary.last_complete_au_end_offset != self.summary.input_bytes {
            self.summary.extractor_errors = self.summary.extractor_errors.saturating_add(1);
            if self.summary.extractor_error_events.len() < 64 {
                self.summary.extractor_error_events.push(
                    crate::mixed_split::TrueHdExtractorErrorEvent {
                        error_debug: "incomplete or unclassified TrueHD tail at logical EOF".to_owned(),
                        filtered_input_end_offset: self.summary.input_bytes,
                        last_complete_au_end_offset: self.summary.last_complete_au_end_offset,
                        unconsumed_filtered_bytes: self.summary.input_bytes
                            .saturating_sub(self.summary.last_complete_au_end_offset),
                        last_complete_source_end_offset: None,
                        unconsumed_source_start_offset: None,
                        at_logical_eof: true,
                    }
                );
            } else {
                self.summary.extractor_error_events_omitted =
                    self.summary.extractor_error_events_omitted.saturating_add(1);
            }
        }
        Ok(self.summary.clone())
    }

    /// Drain restart-header inventory records emitted since the previous call.
    /// This lets forensic callers write large inventories incrementally without
    /// retaining every restart header in memory for the lifetime of the stream.
    pub fn take_restart_check_records(&mut self) -> Vec<TrueHdRestartCheckRecord> {
        std::mem::take(&mut self.summary.restart_check_records)
    }

    /// Return scalar progress without cloning the accumulated diagnostic records.
    /// Use this in per-access-unit hot paths; summary() is intended for snapshots.
    pub fn progress(&self) -> TrueHdStreamProgress {
        let summary = &self.summary;
        TrueHdStreamProgress {
            input_bytes: summary.input_bytes,
            access_units: summary.access_units,
            parse_errors: summary.parse_errors,
            decode_errors: summary.decode_errors,
            last_complete_au_end_offset: summary.last_complete_au_end_offset,
            lossless_checks_examined: summary.lossless_checks_examined,
            lossless_check_mismatches: summary.lossless_check_mismatches,
            lossless_mismatch_details_omitted: summary.lossless_mismatch_details_omitted,
            lossless_mismatch_detail_count: summary.lossless_mismatch_details.len(),
            modified_access_unit_count: summary.modified_access_unit_count,
            modified_byte_count: summary.modified_byte_count,
            modified_access_units_omitted: summary.modified_access_units_omitted,
            modified_access_unit_detail_count: summary.modified_access_units.len(),
            restart_headers_patched: summary.restart_headers_patched,
            substreams_reintegrity_updated: summary.substreams_reintegrity_updated,
        }
    }

    /// Borrow only mismatch records added since a previous progress snapshot.
    pub fn lossless_mismatch_details_since(&self, start: usize) -> &[TrueHdLosslessMismatch] {
        self.summary.lossless_mismatch_details.get(start..).unwrap_or(&[])
    }

    /// Borrow only modification records added since a previous progress snapshot.
    pub fn modified_access_units_since(&self, start: usize) -> &[TrueHdModifiedAccessUnit] {
        self.summary.modified_access_units.get(start..).unwrap_or(&[])
    }

    pub fn summary(&self) -> TrueHdStreamSummary {
        self.summary.clone()
    }

    fn drain_available<F>(&mut self, on_access_unit: &mut F) -> Result<()>
    where
        F: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        loop {
            let mut frame = match self.extractor.next() {
                Some(Ok(frame)) => frame,
                Some(Err(ExtractError::InsufficientData)) | None => break,
                Some(Err(error)) => {
                    self.summary.extractor_errors = self.summary.extractor_errors.saturating_add(1);
                    if self.summary.extractor_error_events.len() < 64 {
                        self.summary.extractor_error_events.push(
                            crate::mixed_split::TrueHdExtractorErrorEvent {
                                error_debug: format!("{error:?}"),
                                filtered_input_end_offset: self.summary.input_bytes,
                                last_complete_au_end_offset: self.summary.last_complete_au_end_offset,
                                unconsumed_filtered_bytes: self.summary.input_bytes
                                    .saturating_sub(self.summary.last_complete_au_end_offset),
                                last_complete_source_end_offset: None,
                                unconsumed_source_start_offset: None,
                                at_logical_eof: false,
                            }
                        );
                    } else {
                        self.summary.extractor_error_events_omitted =
                            self.summary.extractor_error_events_omitted.saturating_add(1);
                    }
                    continue;
                }
            };

            let frame_start = frame.offset as usize;
            let frame_end = frame_start.checked_add(frame.data.len())
                .context("TrueHD access-unit end offset overflow")?;
            ensure!(
                frame_end <= self.summary.input_bytes,
                "TrueHD extractor returned AU ending beyond supplied input"
            );
            let initial_timestamp_prefix = frame_start == 16
                && self.prefix_probe.as_slice().get(0) == Some(&0x01)
                && self.prefix_probe.as_slice().get(1) == Some(&0x10)
                && self.prefix_probe.as_slice().get(14) == Some(&0x80)
                && self.prefix_probe.as_slice().get(15) == Some(&0x00);
            if self.summary.access_units == 0 && frame_start > 0 && !initial_timestamp_prefix {
                if self.allow_unclassified_gaps {
                    self.summary.extractor_errors = self.summary.extractor_errors.saturating_add(1);
                    if self.summary.extractor_error_events.len() < 64 {
                        self.summary.extractor_error_events.push(
                            crate::mixed_split::TrueHdExtractorErrorEvent {
                                error_debug: "unclassified bytes before the first TrueHD access unit".to_owned(),
                                filtered_input_end_offset: frame_start,
                                last_complete_au_end_offset: 0,
                                unconsumed_filtered_bytes: frame_start,
                                last_complete_source_end_offset: None,
                                unconsumed_source_start_offset: None,
                                at_logical_eof: false,
                            }
                        );
                    } else {
                        self.summary.extractor_error_events_omitted =
                            self.summary.extractor_error_events_omitted.saturating_add(1);
                    }
                } else {
                    ensure!(initial_timestamp_prefix,
                        "unclassified bytes before first TrueHD access unit at offset {frame_start}");
                }
            }
            if self.summary.access_units > 0 && frame_start != self.summary.last_complete_au_end_offset
                && !self.allowed_timestamp_prefix_ends.remove(&frame_start)
            {
                if self.allow_unclassified_gaps && frame_start > self.summary.last_complete_au_end_offset {
                    let previous_end = self.summary.last_complete_au_end_offset;
                    if !self.summary.extractor_error_events.iter().any(|event|
                        event.last_complete_au_end_offset == previous_end
                    ) {
                        self.summary.extractor_errors = self.summary.extractor_errors.saturating_add(1);
                        if self.summary.extractor_error_events.len() < 64 {
                            self.summary.extractor_error_events.push(
                                crate::mixed_split::TrueHdExtractorErrorEvent {
                                    error_debug: "unclassified bytes between complete TrueHD access units".to_owned(),
                                    filtered_input_end_offset: frame_start,
                                    last_complete_au_end_offset: previous_end,
                                    unconsumed_filtered_bytes: frame_start.saturating_sub(previous_end),
                                    last_complete_source_end_offset: None,
                                    unconsumed_source_start_offset: None,
                                    at_logical_eof: false,
                                }
                            );
                        } else {
                            self.summary.extractor_error_events_omitted =
                                self.summary.extractor_error_events_omitted.saturating_add(1);
                        }
                    }
                } else {
                    ensure!(
                        frame_start == self.summary.last_complete_au_end_offset,
                        "unclassified bytes between TrueHD access units: previous AU ends at {}, next AU starts at {}",
                        self.summary.last_complete_au_end_offset,
                        frame_start
                    );
                }
            }

            let explicit_branch_restart = std::mem::take(&mut self.next_access_unit_is_branch_restart);
            let parsed = self.parser.parse_recovering(&frame);
            // ExtractedFrame stores immutable shared bytes. Only allocate a mutable
            // AU copy when this processor is explicitly operating as the output patcher.
            let mut patched_data = self.repair_lossless_checks.then(|| frame.data.to_vec());
            let mut restart_output_timings = Vec::new();
            let mut restart_lossless_checks = Vec::new();
            let mut parser_branch_advance_samples = None;
            let mut parser_branch_valid = None;
            let mut parser_branch_failed_conditions = Vec::new();
            let (input_timing_16, decoded) = if let Some(access_unit) = parsed.as_ref() {
                // Snapshot the source bytes before patch_truehd_access_unit mutates
                // the parsed headers and the repaired output buffer.
                restart_lossless_checks = access_unit.substream_segment.iter()
                    .enumerate()
                    .flat_map(|(presentation_index, segment)| {
                        segment.block.iter().enumerate().filter_map(move |(block_index, block)| {
                            block.restart_header.as_ref().map(|header| TrueHdRestartLosslessCheck {
                                presentation_index,
                                block_index,
                                output_timing_16: header.output_timing,
                                stored_check: header.lossless_check,
                            })
                        })
                    })
                    .collect();
                let timing = Some(access_unit.input_timing);
                if let Some(branch) = self.parser.branches().last()
                    .filter(|branch| branch.byte_offset == frame.offset)
                {
                    parser_branch_advance_samples = Some(branch.advance);
                    parser_branch_valid = Some(
                        branch.conditions.advance_step
                            && branch.conditions.fifo_duration
                            && branch.conditions.within_75ms
                            && branch.conditions.data_rate,
                    );
                    parser_branch_failed_conditions = [
                        (!branch.conditions.advance_step).then_some("advance step"),
                        (!branch.conditions.fifo_duration).then_some("FIFO duration"),
                        (!branch.conditions.within_75ms).then_some("75 ms limit"),
                        (!branch.conditions.data_rate).then_some("peak data rate"),
                    ].into_iter().flatten().map(str::to_owned).collect();
                }
                for (presentation_index, segment) in access_unit.substream_segment.iter().enumerate() {
                    for (block_index, block) in segment.block.iter().enumerate() {
                        if let Some(header) = &block.restart_header {
                            restart_output_timings.push(crate::audio_split::TrueHdRestartTiming {
                                presentation_index,
                                block_index,
                                restart_sync_word: u16::from(header.restart_sync_word),
                                output_timing_16: header.output_timing,
                            });
                        }
                    }
                }
                // Decode all declared presentations in one shared pass, then use
                // the one with the greatest actual decoded channel count for PCM
                // boundary matching. Presentation indices are not a reliable proxy
                // for channel count (copies/downmixes and stream layout changes).
                match self.decoder.decode_presentations(
                    access_unit,
                    &[true; truehd::process::MAX_PRESENTATIONS],
                ) {
                    Ok(presentations) => {
                        if self.repair_lossless_checks || self.collect_lossless_checks {
                            let branch_restart = explicit_branch_restart
                                || self.parser.branches().iter()
                                    .any(|branch| branch.byte_offset == frame.offset);
                            let mut restart_accumulators = Vec::new();
                            let mut restart_modifications = Vec::new();
                            for (presentation, decoded) in presentations.iter().enumerate() {
                                if let Some(decoded) = decoded {
                                    let restart_header_count = access_unit.substream_segment[presentation].block.iter()
                                        .filter(|block| block.restart_header.is_some()).count();
                                    let (_, restarts) = self.lossless_states[presentation]
                                        .consume_access_unit_with_accumulators(
                                            access_unit, decoded, presentation, frame.index, branch_restart,
                                        )
                                        .with_context(|| format!(
                                            "calculating presentation {presentation} lossless state at selected output AU {}",
                                            frame.index
                                        ))?;
                                    if branch_restart {
                                        // oadec/truehdd skip this comparison, but FFmpeg
                                        // checks it against the pre-branch PCM accumulator.
                                        self.summary.lossless_checks_skipped_after_branch =
                                            self.summary.lossless_checks_skipped_after_branch
                                                .saturating_add(restart_header_count);
                                    }
                                    for (block_index, accumulator) in restarts {
                                        let header = access_unit.substream_segment[presentation].block[block_index]
                                            .restart_header.as_ref()
                                            .expect("restart accumulator corresponds to a restart header");
                                        let calculated_check = crate::truehd_repair::fold_lossless_accumulator(accumulator);
                                        if self.collect_lossless_checks {
                                            self.summary.restart_check_records.push(TrueHdRestartCheckRecord {
                                                output_access_unit_index: frame.index,
                                                output_access_unit_byte_offset: frame_start as u64,
                                                access_unit_length: frame.data.len(),
                                                presentation_index: presentation,
                                                block_index,
                                                restart_sync_word: u16::from(header.restart_sync_word),
                                                output_timing_16: header.output_timing,
                                                stored_check: header.lossless_check,
                                                calculated_check: Some(calculated_check),
                                                lossless_accumulator: Some(accumulator),
                                                branch_restart,
                                            });
                                        }
                                        if !branch_restart {
                                            self.summary.lossless_checks_examined =
                                                self.summary.lossless_checks_examined.saturating_add(1);
                                            if calculated_check != header.lossless_check {
                                                self.summary.lossless_check_mismatches =
                                                    self.summary.lossless_check_mismatches.saturating_add(1);
                                                if self.summary.lossless_mismatch_details.len() < MAX_TRUEHD_LOSSLESS_MISMATCH_DETAILS {
                                                    self.summary.lossless_mismatch_details.push(
                                                    TrueHdLosslessMismatch {
                                                        output_access_unit_index: frame.index,
                                                        output_access_unit_byte_offset: frame_start as u64,
                                                        presentation_index: presentation,
                                                        block_index,
                                                        stored_check: header.lossless_check,
                                                        calculated_check,
                                                        lossless_accumulator: accumulator,
                                                        major_sync: frame.is_major_sync(),
                                                        play_item_index: None,
                                                        clip_id: None,
                                                        source_offset: None,
                                                        playlist_pts_90khz_subticks: None,
                                                        pes_anchors: Vec::new(),
                                                        physical_sources: Vec::new(),
                                                    }
                                                    );
                                                } else {
                                                    self.summary.lossless_mismatch_details_omitted = self.summary
                                                        .lossless_mismatch_details_omitted.saturating_add(1);
                                                }
                                            }
                                        }
                                        // Only submit headers whose stored check byte will
                                        // actually change. This keeps ordinary, already-valid
                                        // restart headers byte-for-byte untouched. Branch
                                        // restarts use the pre-branch accumulator required by
                                        // FFmpeg; ordinary restarts use their section-local one.
                                        if calculated_check != header.lossless_check {
                                            restart_modifications.push(TrueHdRestartHeaderModification {
                                                presentation_index: presentation,
                                                block_index,
                                                restart_sync_word: u16::from(header.restart_sync_word),
                                                output_timing_16: header.output_timing,
                                                playlist_pts_90khz_subticks: None,
                                                original_lossless_check: header.lossless_check,
                                                outgoing_lossless_check: None,
                                                patched_lossless_check: calculated_check,
                                                lossless_accumulator: accumulator,
                                            });
                                            restart_accumulators.push((presentation, block_index, accumulator));
                                        }
                                    }
                                } else if self.collect_lossless_checks {
                                    // Keep the stored byte in the inventory even when this
                                    // presentation could not be decoded; calculated fields stay blank.
                                    for (block_index, block) in access_unit.substream_segment[presentation].block.iter().enumerate() {
                                        if let Some(header) = &block.restart_header {
                                            self.summary.restart_check_records.push(TrueHdRestartCheckRecord {
                                                output_access_unit_index: frame.index,
                                                output_access_unit_byte_offset: frame_start as u64,
                                                access_unit_length: frame.data.len(),
                                                presentation_index: presentation,
                                                block_index,
                                                restart_sync_word: u16::from(header.restart_sync_word),
                                                output_timing_16: header.output_timing,
                                                stored_check: header.lossless_check,
                                                calculated_check: None,
                                                lossless_accumulator: None,
                                                branch_restart,
                                            });
                                        }
                                    }
                                } else if access_unit.substream_segment[presentation].block.iter()
                                    .any(|block| block.restart_header.is_some())
                                {
                                    anyhow::bail!(
                                        "presentation {presentation} has restart headers but no decoded PCM at selected output AU {}",
                                        frame.index
                                    );
                                }
                            }
                            if self.repair_lossless_checks {
                            let reintegrated = crate::patch_truehd_access_unit(
                                access_unit,
                                patched_data.as_deref_mut().expect("repair mode allocated mutable AU bytes"),
                                &restart_accumulators,
                            ).with_context(|| format!(
                                "patching selected output TrueHD AU {}", frame.index
                            ))?;
                            self.summary.restart_headers_patched = self.summary.restart_headers_patched
                                .saturating_add(restart_accumulators.len());
                            self.summary.substreams_reintegrity_updated = self.summary
                                .substreams_reintegrity_updated.saturating_add(reintegrated);
                            let patched_bytes = patched_data.as_deref()
                                .expect("repair mode retains the patched AU bytes");
                            let (changed_byte_ranges, changed_byte_ranges_omitted, changed_byte_count) =
                                changed_byte_ranges(frame.data.as_ref(), patched_bytes);
                            if changed_byte_count > 0 {
                                self.summary.modified_access_unit_count =
                                    self.summary.modified_access_unit_count.saturating_add(1);
                                self.summary.modified_byte_count =
                                    self.summary.modified_byte_count.saturating_add(changed_byte_count);
                                if self.summary.modified_access_units.len() < MAX_TRUEHD_MODIFIED_AU_DETAILS {
                                    self.summary.modified_access_units.push(TrueHdModifiedAccessUnit {
                                        output_access_unit_index: frame.index,
                                        output_access_unit_byte_offset: frame_start as u64,
                                        access_unit_length: frame.data.len(),
                                        major_sync: frame.is_major_sync(),
                                        branch_restart,
                                        changed_byte_count,
                                        changed_byte_ranges,
                                        changed_byte_ranges_omitted,
                                        restart_headers: restart_modifications,
                                        play_item_index: None,
                                        clip_id: None,
                                        source_offset: None,
                                        playlist_pts_90khz_subticks: None,
                                        pes_anchors: Vec::new(),
                                        physical_sources: Vec::new(),
                                    });
                                } else {
                                    self.summary.modified_access_units_omitted =
                                        self.summary.modified_access_units_omitted.saturating_add(1);
                                }
                            }
                            }
                        }
                        let decoded = presentations
                            .into_iter()
                            .flatten()
                            .max_by_key(|presentation| presentation.channel_count);
                        if decoded.is_none() {
                            self.summary.decode_errors =
                                self.summary.decode_errors.saturating_add(1);
                        }
                        (timing, decoded)
                    }
                    Err(error) => {
                        self.summary.decode_errors = self.summary.decode_errors.saturating_add(1);
                        if self.repair_lossless_checks {
                            anyhow::bail!("cannot repair selected output AU {}: {error}", frame.index);
                        }
                        if self.collect_lossless_checks {
                            let branch_restart = explicit_branch_restart
                                || self.parser.branches().iter()
                                    .any(|branch| branch.byte_offset == frame.offset);
                            for (presentation, segment) in access_unit.substream_segment.iter().enumerate() {
                                for (block_index, block) in segment.block.iter().enumerate() {
                                    if let Some(header) = &block.restart_header {
                                        self.summary.restart_check_records.push(TrueHdRestartCheckRecord {
                                            output_access_unit_index: frame.index,
                                            output_access_unit_byte_offset: frame_start as u64,
                                            access_unit_length: frame.data.len(),
                                            presentation_index: presentation,
                                            block_index,
                                            restart_sync_word: u16::from(header.restart_sync_word),
                                            output_timing_16: header.output_timing,
                                            stored_check: header.lossless_check,
                                            calculated_check: None,
                                            lossless_accumulator: None,
                                            branch_restart,
                                        });
                                    }
                                }
                            }
                        }
                        (timing, None)
                    }
                }
            } else {
                self.summary.parse_errors = self.summary.parse_errors.saturating_add(1);
                if self.repair_lossless_checks {
                    self.lossless_states = std::array::from_fn(|_| crate::LosslessAuditState::default());
                    anyhow::bail!("cannot repair selected output AU {}: TrueHD syntax parser could not establish block boundaries", frame.index);
                }
                self.decoder.reset_for_next_major_sync();
                (frame.data.get(2..4).map(|b| u16::from_be_bytes([b[0], b[1]])), None)
            };

            if let Some(decoded) = decoded.as_ref() {
                ensure!(
                    decoded.sample_length <= decoded.pcm_data.len(),
                    "TrueHD decoded sample length exceeds PCM buffer capacity"
                );
            }
            let view = TrueHdAccessUnit {
                offset: frame_start,
                restart_lossless_checks,
                bytes: patched_data.as_deref().unwrap_or_else(|| frame.data.as_ref()),
                major_sync: frame.is_major_sync(),
                input_timing_16,
                initial_timestamp_prefix,
                restart_output_timings,
                parser_branch_advance_samples,
                parser_branch_valid,
                parser_branch_failed_conditions,
                decoder_duplicate: decoded.as_ref().map(|value| value.is_duplicate),
                decoded_samples: decoded.as_ref().map(|value| value.sample_length),
                sample_rate_hz: decoded.as_ref().map(|value| value.sampling_frequency),
                channel_count: decoded.as_ref().map(|value| value.channel_count),
                pcm_samples: decoded.as_ref().map(|value| &value.pcm_data[..value.sample_length]),
            };
            on_access_unit(view)?;

            self.summary.access_units = self.summary.access_units.saturating_add(1);
            self.summary.last_complete_au_end_offset = frame_end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_byte_ranges_report_exact_original_and_patched_runs() {
        let original = [0x00, 0x01, 0x02, 0x03, 0x04];
        let patched = [0x00, 0x09, 0x08, 0x03, 0x05];
        let (ranges, omitted, changed) = changed_byte_ranges(&original, &patched);
        assert_eq!(changed, 3);
        assert_eq!(omitted, 0);
        assert_eq!(ranges, vec![
            TrueHdChangedByteRange {
                offset: 1,
                original_hex: "0102".to_owned(),
                patched_hex: "0908".to_owned(),
            },
            TrueHdChangedByteRange {
                offset: 4,
                original_hex: "04".to_owned(),
                patched_hex: "05".to_owned(),
            },
        ]);
    }

    #[test]
    fn branch_restart_at_previous_output_time_is_reported_as_duplicate() {
        // Captured from the 00978 -> 00980 seamless branch in the regression disc.
        // The outgoing context contains 13 AUs; the incoming fixture is its first AU.
        // The incoming restart header repeats output time 16864. This fixture's
        // selected presentation decodes to PCM identical to the outgoing final AU.
        const OUTGOING_LEN: usize = 6404;
        let captured = include_bytes!("../tests/fixtures/truehd-branch-pair.thd");
        let mut processor = TrueHdStreamProcessor::new();
        let mut previous_pcm: Option<Vec<[i32; 16]>> = None;
        let mut incoming_pcm: Option<Vec<[i32; 16]>> = None;
        let mut incoming_duplicate = None;
        let mut incoming_restart_time = None;

        processor.push_bytes(captured, |au| {
            if au.offset < OUTGOING_LEN {
                if let Some(samples) = au.pcm_samples {
                    previous_pcm = Some(samples.to_vec());
                }
            } else {
                incoming_duplicate = au.decoder_duplicate;
                incoming_pcm = au.pcm_samples.map(|samples| samples.to_vec());
                incoming_restart_time = au.restart_output_timings.first()
                    .map(|timing| timing.output_timing_16);
            }
            Ok(())
        }).unwrap();

        assert_eq!(processor.summary().access_units, 14);
        assert_eq!(incoming_restart_time, Some(16864));
        assert_eq!(incoming_duplicate, Some(true));
        assert!(previous_pcm.is_some());
        assert!(incoming_pcm.is_some());
        assert_eq!(previous_pcm, incoming_pcm);
    }


    #[test]
    fn streaming_output_repair_regenerates_restart_checks_and_passes_readback_audit() {
        let captured = include_bytes!("../tests/fixtures/truehd-branch-pair.thd");
        let mut processor = TrueHdStreamProcessor::new_with_lossless_repair();
        let mut patched = Vec::with_capacity(captured.len());
        processor.push_bytes(captured, |au| {
            patched.extend_from_slice(au.bytes);
            Ok(())
        }).unwrap();

        let summary = processor.summary();
        assert_eq!(summary.access_units, 14);
        assert!(summary.lossless_checks_examined > 0);
        assert!(summary.lossless_checks_skipped_after_branch > 0,
            "fixture must exercise a detected branch restart");
        assert_eq!(
            summary.restart_headers_patched,
            summary.modified_access_units.iter()
                .flat_map(|au| au.restart_headers.iter())
                .filter(|header| header.original_lossless_check != header.patched_lossless_check)
                .count(),
            "the patched-header counter must count only actual lossless-check byte changes",
        );
        assert_eq!(summary.lossless_check_mismatches, 3,
            "this fixture intentionally contains three ordinary restart-check mismatches");
        assert!(!patched.is_empty());

        let mut validator = crate::TrueHdStreamValidator::new_all_presentations().unwrap();
        validator.push_bytes(&patched).unwrap();
        let report = validator.finish();
        assert_eq!(report.parse_errors, 0);
        assert_eq!(report.decode_errors, 0);
        assert_eq!(report.lossless_check_mismatch_count, 0);
    }

    #[test]
    fn source_branch_marker_skips_restart_checks_without_output_parser_branch_event() {
        // The incoming AU is a major sync, but when presented to a fresh output
        // parser there is no preceding AU from which it could infer the splice.
        const OUTGOING_LEN: usize = 6404;
        let captured = include_bytes!("../tests/fixtures/truehd-branch-pair.thd");
        let incoming = &captured[OUTGOING_LEN..];
        let mut processor = TrueHdStreamProcessor::new_with_lossless_repair();
        let mut patched = Vec::new();
        processor.mark_next_access_unit_as_branch_restart();
        processor.push_bytes(incoming, |au| {
            patched.extend_from_slice(au.bytes);
            Ok(())
        }).unwrap();

        let summary = processor.summary();
        assert_eq!(summary.access_units, 1);
        assert_eq!(summary.parse_errors, 0);
        assert_eq!(summary.decode_errors, 0);
        assert_eq!(summary.lossless_checks_examined, 0);
        assert!(summary.lossless_checks_skipped_after_branch >= 3);
        assert_eq!(
            summary.restart_headers_patched,
            summary.modified_access_units.iter()
                .flat_map(|au| au.restart_headers.iter())
                .filter(|header| header.original_lossless_check != header.patched_lossless_check)
                .count(),
            "only branch restart checks whose stored byte changes are counted as patched"
        );
        assert!(!patched.is_empty());
    }

    #[test]
    fn diagnostic_restart_check_inventory_can_be_drained_incrementally() {
        let captured = include_bytes!("../tests/fixtures/truehd-branch-pair.thd");
        let mut processor = TrueHdStreamProcessor::new_diagnostic();
        processor.push_bytes(captured, |_| Ok(())).unwrap();
        let records = processor.take_restart_check_records();
        assert!(!records.is_empty());
        assert!(records.iter().all(|record| record.calculated_check.is_some()));
        assert!(processor.summary().restart_check_records.is_empty());
    }

    #[test]
    fn diagnostic_finish_reports_unclassified_leading_bytes() {
        let mut data = vec![0xaa; 16];
        data.extend_from_slice(truehd::process::EXAMPLE_DATA);
        let mut processor = TrueHdStreamProcessor::new_diagnostic();
        processor.push_bytes(&data, |_| Ok(())).unwrap();
        let summary = processor.finish_diagnostic(|_| Ok(())).unwrap();
        assert!(summary.access_units > 0);
        assert!(summary.extractor_error_events.iter().any(|event|
            event.error_debug.contains("unclassified bytes before the first")
        ));
    }

    #[test]
    fn diagnostic_finish_reports_incomplete_eof_tail_without_hiding_complete_aus() {
        let data = &truehd::process::EXAMPLE_DATA[..truehd::process::EXAMPLE_DATA.len() - 1];
        let mut processor = TrueHdStreamProcessor::new();
        processor.push_bytes(data, |_| Ok(())).unwrap();
        let summary = processor.finish_diagnostic(|_| Ok(())).unwrap();
        assert!(summary.access_units > 0);
        assert_eq!(summary.extractor_errors, 1);
        assert_eq!(summary.extractor_error_events.len(), 1);
        let event = &summary.extractor_error_events[0];
        assert!(event.at_logical_eof);
        assert!(event.unconsumed_filtered_bytes > 0);
    }

    #[test]
    fn processor_rejects_input_after_logical_eof() {
        let mut processor = TrueHdStreamProcessor::new();
        let result = processor.finish(|_| Ok(()));
        assert!(result.is_err());
        assert!(processor.push_bytes(&[], |_| Ok(())).is_err());
    }

    #[test]
    fn processor_does_not_treat_an_intermediate_short_chunk_as_eof() {
        let mut processor = TrueHdStreamProcessor::new();
        processor.push_bytes(&[0x00, 0x00, 0x00], |_| Ok(())).unwrap();
        assert_eq!(processor.summary().input_bytes, 3);
        assert_eq!(processor.summary().access_units, 0);
        // The short input is not finalised until finish() is explicitly called.
        assert!(processor.finish(|_| Ok(())).is_err());
    }
}