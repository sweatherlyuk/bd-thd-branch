//! Blu-ray seamless-branch audio reconstruction and source timing diagnostics.
//!
//! Processing selects repeated TrueHD boundary access units from decoded PCM matches,
//! copies retained compressed payloads unchanged, and validates/repairs lossless-check
//! information before publishing candidate tracks.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs::{self, OpenOptions}, io::{Read, Seek, SeekFrom, Write}, path::Path};
use truehd::{process::{decode::{Decoder, DecodedAccessUnit}, extract::Extractor, parse::Parser}, structs::access_unit::AccessUnit, utils::errors::ExtractError};

pub mod disc_scan;
pub mod clpi;
pub mod clpi_cpi;
pub mod mpls_stn;
pub mod audio_split;
pub mod timing;
pub mod mixed_split;
pub mod branch;
pub mod branch_plan;
pub mod assemble;
pub mod playlist_build;
pub mod mkv_timecodes;
pub mod video_timing;
pub mod av_timing;
pub mod native_video;
pub mod video_stream;
pub mod truehd_repair;
pub mod truehd_internal_timing;
pub mod fragment_extract;
pub mod segmented_reader;
pub mod pes_events;
pub mod stream_processor;
pub mod stream_selection;
pub mod stream_playlist;
pub mod stream_playlist_driver;
pub use stream_playlist::{DiscardPlaylistFrameSink, InterleavedFrameSink, InterleavedStreamMergeReport, PlaylistFrameObserver, PlaylistFrameSink, PlaylistStreamWriter, PlaylistStreamWriterReport, StreamPlaylistItem, TrueHdBranchRestartCheckComparison};
pub use stream_playlist_driver::{PlaylistInterleavedAndSeparateStreamRunOutput, PlaylistInterleavedStreamRunOutput, PlaylistStreamPlan, PlaylistStreamRunOutput, PlaylistStreamRunReport, PlaylistStreamSourceItem};
pub use stream_selection::{
    BoundaryFrameQueue, FrameDisposition, FrameSelectionDecision, FrameMatchingStrategy, PcmFrame,
    PlayItemTiming, PlaylistPtsMapper, StreamCodec, StreamFrame,
    StreamSelectionReport, StreamSelectionWriter,
};
pub use stream_processor::{
    demux_pid_to_mixed_processors,
    demux_pid_to_mixed_processors_with_provenance,
    demux_segmented_pid_to_mixed_processors,
    demux_segmented_pid_to_mixed_processors_with_provenance,
    demux_segmented_pid_schedule_to_mixed_processors_with_provenance,
    demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer,
    FrameProvenance,
    MixedAudioStreamProcessor,
    MixedAudioStreamSummary,
    PesFrameAnchor,
    PhysicalSourceSpan,
};
pub use pes_events::{
    demux_pid_with_events, demux_pid_with_events_for_playlist, PesEvent, PesSourcePosition,
};
pub mod truehd_stream;
pub use truehd_stream::{TrueHdAccessUnit, TrueHdChangedByteRange, TrueHdLosslessMismatch, TrueHdModifiedAccessUnit, TrueHdRestartHeaderModification, TrueHdRestartLosslessCheck, TrueHdStreamProcessor, TrueHdStreamSummary};
pub use segmented_reader::{SegmentedReader, SegmentedSource, SegmentBoundary};
pub use fragment_extract::{extract_truehd_fragment, FragmentExtractionReport};
pub use playlist_build::{build_playlist_candidates, build_playlist_candidates_with_strategy, build_playlist_candidates_with_strategy_and_reverse_drop, build_playlist_timing_diagnostics, build_playlist_timing_diagnostics_with_options, build_playlist_timing_diagnostics_with_report_options, build_playlist_timing_diagnostics_with_decoder_validation, build_playlist_timing_diagnostics_with_boundary_capture, build_playlist_timing_diagnostics_with_boundary_captures, build_playlist_timing_diagnostics_with_strategy_and_boundary_captures, BuiltPlayItemReport, FrameProvenanceSummary, PusiPrefixPlayItemDiagnostic, PlaylistBuildReport, PlaylistTimingReport};
pub use assemble::{
    assemble_interleaved_track, assemble_interleaved_track_to_writer, assemble_selected_track, assemble_selected_track_to_writer, AssembledInterleavedTrack,
    AssembledTrack, AssembledTrackReport, InterleavedTrackReport,
};
pub use branch_plan::{ac3_timeline_from_frames, plan_playlist_frames, trim_playitem_timeline, truehd_timeline_from_frames, truehd_timeline_from_compact_frames, PlaylistAudioFrame, PlayItemAudioTimeline, PlaylistFrameSelectionPlan, PlayItemFrameSelection, ConnectionPlanEntry};
pub use branch::{frame_duration_90khz_subticks, select_connection_frames, AudioFrameTiming, ConnectionSelection, PTS_SUBTICKS_PER_TICK};
pub use mixed_split::{split_mixed_clip, split_mixed_clip_for_playitem, split_mixed_clip_for_playitem_bounded, split_mixed_clip_for_playitem_diagnostics, split_mixed_clip_for_playitem_bounded_stream, split_mixed_clip_for_playitem_diagnostics_stream, MixedClipSplit, MixedClipSplitReport, MixedClipStreamIndex, MixedClipStreamWriter, TrueHdPcmEdgeEvidence};
pub use timing::{unwrap_pts_33, PTS_MODULUS};
pub use audio_split::{find_ac3_candidates, inspect_mixed_payload, inspect_mixed_payload_with_pts, parse_ac3_header, Ac3Candidate, Ac3FrameHeader, MixedAudioInspection, TrueHdRange, TrueHdTimelineFrame};
pub use clpi::{discover_truehd_pids, parse_clpi, truehd_pids, ClpiInfo, ClpiProgram, ClpiStream, ClpiAtcSequence, ClpiStcSequence};
pub use clpi_cpi::{parse_cpi, AccessPoint, CpiInfo, EpCoarseEntry, EpFineEntry, EpMap};
pub use mpls_stn::PlaylistStream;
pub use disc_scan::{scan_disc_folder, DiscScanReport, DiscPlayItemReport};
pub use truehd_repair::{accumulate_decoded_pcm, accumulate_lossless_samples, crc8_bits, fold_lossless_accumulator, locate_restart_headers, patch_restart_header_lossless, patch_restart_integrity, verify_restart_integrity, substream_crc8, RestartHeaderLocation as TrueHdRestartHeaderLocation, RestartIntegrityReport as TrueHdRestartIntegrityReport, read_bits as read_truehd_bits, substream_parity, write_bits as write_truehd_bits, BitRange as TrueHdBitRange, LosslessSample as TrueHdLosslessSample, RestartIntegrityLayout as TrueHdRestartIntegrityLayout};

pub const MPLS_TIMEBASE: u64 = 45_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Playlist {
    pub version: String,
    pub items: Vec<PlaylistItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaylistItem {
    pub index: usize,
    pub clip_id: String,
    pub codec_id: String,
    pub stc_id: u8,
    /// MPLS timestamps are in 45 kHz units.
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
    pub connection_condition: u8,
    pub is_multi_angle: bool,
    pub duration_90khz: u64,
    #[serde(default)]
    pub streams: Vec<PlaylistStream>,
}

fn be_u16(b: &[u8], p: usize) -> Result<u16> {
    let s = b.get(p..p + 2).context("truncated MPLS u16")?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}
fn be_u32(b: &[u8], p: usize) -> Result<u32> {
    let s = b.get(p..p + 4).context("truncated MPLS u32")?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse the primary PlayItem sequence from an MPLS file.
/// Unknown trailing PlayItem fields are skipped using each item's declared length.
pub fn parse_mpls(data: &[u8]) -> Result<Playlist> {
    ensure!(data.len() >= 40, "MPLS file is shorter than its 40-byte header");
    ensure!(&data[0..4] == b"MPLS", "not an MPLS file (bad signature)");
    let version = std::str::from_utf8(&data[4..8]).context("invalid MPLS version")?.to_owned();
    ensure!(matches!(version.as_str(), "0100" | "0200" | "0240" | "0300"), "unsupported MPLS version {version}");
    let playlist_start = be_u32(data, 8)? as usize;
    ensure!(playlist_start + 10 <= data.len(), "playlist section offset is outside the file");
    let section_len = be_u32(data, playlist_start)? as usize;
    let section_end = playlist_start.checked_add(4).and_then(|x| x.checked_add(section_len))
        .context("playlist section length overflow")?;
    ensure!(section_end <= data.len(), "playlist section is truncated");
    let count = be_u16(data, playlist_start + 6)? as usize;
    let mut pos = playlist_start + 10;
    let mut items = Vec::with_capacity(count);

    for index in 0..count {
        let item_len = be_u16(data, pos).context("missing PlayItem length")? as usize;
        let start = pos + 2;
        let end = start.checked_add(item_len).context("PlayItem length overflow")?;
        ensure!(end <= section_end, "PlayItem {} exceeds playlist section", index + 1);
        ensure!(item_len >= 32, "PlayItem {} is too short", index + 1);

        let clip_id = std::str::from_utf8(&data[start..start + 5])
            .context("invalid clip identifier")?.to_owned();
        let codec_id = std::str::from_utf8(&data[start + 5..start + 9])
            .context("invalid clip codec identifier")?.to_owned();
        let flags = be_u16(data, start + 9)?;
        let stc_id = data[start + 11];
        let in_time = be_u32(data, start + 12)? as u64;
        let out_time = be_u32(data, start + 16)? as u64;
        ensure!(out_time > in_time, "PlayItem {} has non-positive duration", index + 1);
        let connection_condition = (flags & 0x000f) as u8;
        let is_multi_angle = flags & 0x0010 != 0;
        let mut stn_start = start.checked_add(32).context("PlayItem STN offset overflow")?;
        if is_multi_angle {
            ensure!(stn_start < end, "truncated multi-angle PlayItem header");
            let angle_count = data[stn_start] as usize;
            ensure!(angle_count >= 1, "multi-angle PlayItem has zero angles");
            stn_start = stn_start.checked_add(2 + (angle_count - 1) * 10)
                .context("multi-angle PlayItem length overflow")?;
        }
        ensure!(stn_start < end, "PlayItem has no STN table");
        let streams = crate::mpls_stn::parse_stn_table(data, stn_start, end)
            .with_context(|| format!("parsing STN table for PlayItem {}", index + 1))?;

        items.push(PlaylistItem {
            index: index + 1, clip_id, codec_id, stc_id,
            in_time_45khz: in_time, out_time_45khz: out_time,
            connection_condition, is_multi_angle,
            duration_90khz: (out_time - in_time) * 2, streams,
        });
        pos = end;
    }
    Ok(Playlist { version, items })
}

pub fn load_mpls(path: &Path) -> Result<Playlist> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_mpls(&bytes).with_context(|| format!("parsing {}", path.display()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuReport {
    pub index: u64,
    pub source_offset: u64,
    pub byte_len: usize,
    pub major_sync: bool,
    pub parsed: bool,
    pub decoded_samples: Option<usize>,
    pub sample_rate: Option<u32>,
    pub channels: Option<usize>,
    pub parse_error: Option<String>,
    pub decode_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchReport {
    pub au_index: usize,
    pub byte_offset: u64,
    pub sample_position: u64,
    pub decoder_advance: usize,
    pub valid: bool,
    pub failed_conditions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LosslessCheckReport {
    pub access_unit_index: u64,
    pub presentation: usize,
    pub expected: u8,
    pub calculated: u8,
    pub status: String,
}

#[derive(Debug, Clone)]
struct LosslessAuditState {
    accumulator: u32,
    channel_assignment: [u8; 16],
    max_matrix_channel: Option<u8>,
    block_size: usize,
}

impl Default for LosslessAuditState {
    fn default() -> Self {
        Self {
            accumulator: 0,
            channel_assignment: [0; 16],
            max_matrix_channel: None,
            block_size: 8,
        }
    }
}

impl LosslessAuditState {
    fn consume_access_unit(
        &mut self,
        au: &AccessUnit,
        decoded: &DecodedAccessUnit,
        presentation: usize,
        access_unit_index: u64,
        branch_restart: bool,
    ) -> Result<Vec<LosslessCheckReport>> {
        self.consume_access_unit_with_accumulators(
            au, decoded, presentation, access_unit_index, branch_restart,
        ).map(|(reports, _)| reports)
    }

    fn consume_access_unit_with_accumulators(
        &mut self,
        au: &AccessUnit,
        decoded: &DecodedAccessUnit,
        presentation: usize,
        access_unit_index: u64,
        branch_restart: bool,
    ) -> Result<(Vec<LosslessCheckReport>, Vec<(usize, u32)>)> {
        let mut reports = Vec::new();
        let mut restart_accumulators = Vec::new();
        let mut sample_offset = 0usize;
        for (block_index, block) in au.substream_segment[presentation].block.iter().enumerate() {
            if let Some(header) = &block.restart_header {
                let accumulator = self.accumulator;
                // FFmpeg checks this header against the PCM accumulated before the
                // branch and then resets its accumulator. Branch-aware validators skip
                // the comparison but perform the same reset. Rewrite the stored value
                // from the assembled output's preceding PCM so both models agree.
                restart_accumulators.push((block_index, accumulator));
                let calculated = crate::truehd_repair::fold_lossless_accumulator(accumulator);
                reports.push(LosslessCheckReport {
                    access_unit_index,
                    presentation,
                    expected: header.lossless_check,
                    calculated,
                    status: if branch_restart {
                        "not-compared-after-branch".into()
                    } else if calculated == header.lossless_check {
                        "passed".into()
                    } else {
                        "mismatch".into()
                    },
                });
                self.accumulator = 0;
                self.block_size = 8;
                self.max_matrix_channel = Some(header.max_matrix_chan);
                for index in 0..=header.max_matrix_chan as usize {
                    ensure!(header.ch_assign[index] < 16, "TrueHD channel assignment is outside PCM channel array");
                    self.channel_assignment[index] = header.ch_assign[index] as u8;
                }
            }

            if let Some(block_size) = block.block_header.as_ref().and_then(|header| header.block_size) {
                self.block_size = block_size;
            }
            let block_samples = self.block_size;
            ensure!((8..=160).contains(&block_samples), "parsed TrueHD block size is outside 8..=160");
            let end = sample_offset.checked_add(block_samples)
                .context("TrueHD block sample offset overflow")?;
            // The decoder's lossless_check accumulator covers every sample in
            // the decoded blocks, including trailing samples later excluded by
            // the terminator's zero_samples field. sample_length is the valid
            // output-PCM range; pcm_data.len() is the full decoded AU range.
            ensure!(decoded.sample_length <= decoded.pcm_data.len(),
                "TrueHD valid sample length exceeds decoded PCM buffer");
            ensure!(end <= decoded.pcm_data.len(),
                "TrueHD parsed block samples exceed decoded PCM buffer");
            if let Some(max_matrix) = self.max_matrix_channel {
                crate::truehd_repair::accumulate_decoded_pcm(
                    &mut self.accumulator,
                    &decoded.pcm_data[sample_offset..end],
                    &self.channel_assignment,
                    max_matrix,
                )?;
            }
            sample_offset = end;
        }
        ensure!(sample_offset == decoded.pcm_data.len(),
            "TrueHD parsed block sample count ({sample_offset}) does not match decoded PCM buffer length ({})",
            decoded.pcm_data.len());
        Ok((reports, restart_accumulators))
    }
}


#[derive(Debug, Clone)]
struct SubstreamRepairEnvelope {
    presentation: usize,
    protected_data: crate::truehd_repair::BitRange,
    parity_bit: Option<usize>,
    crc_bit: Option<usize>,
    end_bit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdRepairSummary {
    pub access_units: u64,
    pub restart_headers_examined: usize,
    pub lossless_check_mismatches: usize,
    pub restart_headers_patched: usize,
    /// Branch restart checks skipped by comparison; their values are repaired when needed for continuous decoders.
    #[serde(default)]
    pub restart_headers_skipped_after_branch: usize,
    pub substreams_reintegrity_updated: usize,
}

fn associate_restart_headers(
    au: &AccessUnit,
    data: &[u8],
    locations: &[crate::truehd_repair::RestartHeaderLocation],
) -> Result<Vec<(usize, usize, crate::truehd_repair::RestartHeaderLocation)>> {
    let mut expected = Vec::new();
    for presentation in 0..4 {
        for (block_index, block) in au.substream_segment[presentation].block.iter().enumerate() {
            if let Some(header) = &block.restart_header {
                expected.push((presentation, block_index, header));
            }
        }
    }
    ensure!(expected.len() == locations.len(),
        "restart-header syntax walk found {} headers but bit scanner found {} CRC-valid candidates",
        expected.len(), locations.len());

    let mut associated = Vec::with_capacity(expected.len());
    for ((presentation, block_index, header), location) in expected.into_iter().zip(locations.iter().copied()) {
        ensure!(u16::from(header.restart_sync_word) == location.sync_word,
            "restart-header sync word disagrees with parsed block at presentation {presentation}, block {block_index}");
        ensure!(header.lossless_check == crate::truehd_repair::read_bits(data, location.lossless_check_bit, 8)? as u8,
            "restart-header lossless field disagrees with parsed block");
        ensure!(header.max_matrix_chan == location.max_matrix_channel,
            "restart-header matrix-channel count disagrees with parsed block");
        for index in 0..=header.max_matrix_chan as usize {
            ensure!(header.ch_assign[index] == location.channel_assignment[index] as usize,
                "restart-header channel assignment disagrees with parsed block");
        }
        associated.push((presentation, block_index, location));
    }
    Ok(associated)
}

fn derive_substream_repair_envelopes(
    au: &AccessUnit,
    data: &[u8],
) -> Result<Vec<SubstreamRepairEnvelope>> {
    let substream_count = au.substream_directory.iter()
        .take_while(|directory| directory.substream_end_ptr != 0).count();
    ensure!(substream_count > 0, "access unit has no usable substream end pointers");
    let segment_end = au.extra_data.as_ref()
        .map(|extra| extra.extra_data_offset.checked_mul(8)
            .ok_or_else(|| anyhow::anyhow!("extra-data bit offset overflow")))
        .transpose()?
        .unwrap_or(data.len().checked_mul(8)
            .ok_or_else(|| anyhow::anyhow!("access-unit bit length overflow"))?);
    ensure!(segment_end <= data.len() * 8, "substream area extends beyond access unit");
    let last_end_ptr = au.substream_directory[substream_count - 1].substream_end_ptr as usize;
    let total_segment_bits = last_end_ptr.checked_mul(16)
        .ok_or_else(|| anyhow::anyhow!("substream end pointer overflow"))?;
    let common_start = segment_end.checked_sub(total_segment_bits)
        .ok_or_else(|| anyhow::anyhow!("substream end pointer precedes its segment start"))?;
    ensure!(common_start % 16 == 0 && segment_end % 16 == 0,
        "substream segment boundaries are not 16-bit aligned");

    let mut envelopes = Vec::with_capacity(substream_count);
    let mut previous_end_ptr = 0usize;
    for presentation in 0..substream_count {
        let directory = &au.substream_directory[presentation];
        let end_ptr = directory.substream_end_ptr as usize;
        ensure!(end_ptr > previous_end_ptr, "substream end pointers are not strictly increasing");
        let start_bit = common_start + previous_end_ptr * 16;
        let end_bit = common_start + end_ptr * 16;
        ensure!(end_bit <= segment_end && end_bit <= data.len() * 8,
            "substream {presentation} end lies outside the access unit");

        if directory.crc_present {
            ensure!(end_bit - start_bit >= 16, "substream {presentation} is too short for parity and CRC");
            let parity_bit = end_bit - 16;
            let crc_bit = end_bit - 8;
            let protected_data = crate::truehd_repair::BitRange {
                start: start_bit,
                len: parity_bit - start_bit,
            };
            let stored_parity = crate::truehd_repair::read_bits(data, parity_bit, 8)? as u8;
            let stored_crc = crate::truehd_repair::read_bits(data, crc_bit, 8)? as u8;
            ensure!(stored_parity == au.substream_segment[presentation].substream_parity,
                "substream {presentation} parity offset does not match parsed syntax");
            ensure!(stored_crc == au.substream_segment[presentation].substream_crc,
                "substream {presentation} CRC offset does not match parsed syntax");
            envelopes.push(SubstreamRepairEnvelope {
                presentation,
                protected_data,
                parity_bit: Some(parity_bit),
                crc_bit: Some(crc_bit),
                end_bit,
            });
        } else {
            envelopes.push(SubstreamRepairEnvelope {
                presentation,
                protected_data: crate::truehd_repair::BitRange {
                    start: start_bit,
                    len: end_bit - start_bit,
                },
                parity_bit: None,
                crc_bit: None,
                end_bit,
            });
        }
        previous_end_ptr = end_ptr;
    }
    Ok(envelopes)
}

/// Patch every restart header in one already-parsed access unit using accumulators
/// calculated from the selected output stream's decoded PCM. All restart headers are
/// rewritten, even when the stored value already matches, so dependent integrity
/// fields are regenerated as part of the original output write.
pub(crate) fn patch_truehd_access_unit(
    au: &AccessUnit,
    data: &mut [u8],
    restart_accumulators: &[(usize, usize, u32)],
) -> Result<usize> {
    if restart_accumulators.is_empty() {
        return Ok(0);
    }
    let locations = crate::truehd_repair::locate_restart_headers(data)
        .context("scanning restart headers during streaming output repair")?;
    let associated = associate_restart_headers(au, data, &locations)?;
    let envelopes = if au.substream_directory.iter().any(|directory| directory.crc_present) {
        derive_substream_repair_envelopes(au, data)?
    } else {
        Vec::new()
    };
    let mut reintegrated = 0usize;
    for &(presentation, block_index, accumulator) in restart_accumulators {
        let location = associated.iter()
            .find(|(p, b, _)| *p == presentation && *b == block_index)
            .map(|(_, _, location)| *location)
            .ok_or_else(|| anyhow::anyhow!(
                "no source offset for presentation {presentation}, block {block_index} during streaming output repair"
            ))?;
        if au.substream_directory[presentation].crc_present {
            let envelope = envelopes.iter().find(|envelope| {
                if envelope.presentation != presentation { return false; }
                let protected_end = envelope.parity_bit.unwrap_or(envelope.end_bit);
                location.header.start >= envelope.protected_data.start
                    && location.restart_crc_bit + 8 <= protected_end
            }).ok_or_else(|| anyhow::anyhow!(
                "restart header is outside its derived substream envelope during streaming output repair"
            ))?;
            crate::truehd_repair::patch_restart_integrity(
                data,
                crate::truehd_repair::RestartIntegrityLayout {
                    header: location.header,
                    lossless_check_bit: location.lossless_check_bit,
                    restart_crc_bit: location.restart_crc_bit,
                    substream_data: envelope.protected_data,
                    substream_parity_bit: envelope.parity_bit
                        .context("CRC-present substream has no parity field")?,
                    substream_crc_bit: envelope.crc_bit
                        .context("CRC-present substream has no CRC field")?,
                },
                accumulator,
            )?;
            reintegrated = reintegrated.saturating_add(1);
        } else {
            crate::truehd_repair::patch_restart_header_lossless(data, location, accumulator)?;
        }
    }
    Ok(reintegrated)
}

/// Repair restart-header lossless checks in an unpublished candidate elementary stream.
/// The parser's block tree is cross-checked against the bit scanner, and substream
/// boundaries are reconstructed from the access-unit end pointers and extra-data offset.
/// Any ambiguity aborts before the candidate can be published by playlist assembly.
pub fn repair_truehd_file(path: &Path) -> Result<TrueHdRepairSummary> {
    let mut input = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut output = OpenOptions::new().read(true).write(true).open(path)
        .with_context(|| format!("opening candidate {} for repair", path.display()))?;
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();
    let mut states: [LosslessAuditState; 4] =
        std::array::from_fn(|_| LosslessAuditState::default());
    let mut summary = TrueHdRepairSummary {
        access_units: 0,
        restart_headers_examined: 0,
        lossless_check_mismatches: 0,
        restart_headers_patched: 0,
        restart_headers_skipped_after_branch: 0,
        substreams_reintegrity_updated: 0,
    };
    let mut buffer = [0u8; 64 * 1024];

    loop {
        let count = input.read(&mut buffer)
            .with_context(|| format!("reading candidate {}", path.display()))?;
        if count == 0 { break; }
        extractor.push_bytes(&buffer[..count]);

        while let Some(extracted) = extractor.next() {
            let frame = match extracted {
                Ok(frame) => frame,
                Err(ExtractError::InsufficientData) => break,
                Err(error) => return Err(anyhow::anyhow!("TrueHD extraction failed: {error}")),
            };
            summary.access_units += 1;
            let au = match parser.parse_recovering(&frame) {
                Some(au) => au,
                None => {
                    decoder.reset_for_next_major_sync();
                    bail!("cannot repair access unit {}: TrueHD syntax parser could not establish block boundaries", frame.index);
                }
            };
            let decoded = decoder.decode_presentations(&au, &[true; 4])
                .with_context(|| format!("decoding access unit {} for lossless-check repair", frame.index))?;

            let mut pending = Vec::new();
            let branch_restart = parser.branches().iter()
                .any(|branch| branch.au_index as u64 == frame.index);
            for presentation in 0..4 {
                if let Some(decoded_presentation) = decoded[presentation].as_ref() {
                    let restart_header_count = au.substream_segment[presentation].block.iter()
                        .filter(|block| block.restart_header.is_some()).count();
                    let (_, restart_accumulators) = states[presentation]
                        .consume_access_unit_with_accumulators(
                            &au, decoded_presentation, presentation, frame.index, branch_restart,
                        )
                        .with_context(|| format!("calculating presentation {presentation} lossless state at AU {}", frame.index))?;
                    if branch_restart {
                        summary.restart_headers_skipped_after_branch += restart_header_count;
                    }
                    for (block_index, accumulator) in restart_accumulators {
                        let block = &au.substream_segment[presentation].block[block_index];
                        let header = block.restart_header.as_ref().expect("accumulator only recorded for restart header");
                        let calculated = crate::truehd_repair::fold_lossless_accumulator(accumulator);
                        summary.restart_headers_examined += 1;
                        if calculated != header.lossless_check {
                            summary.lossless_check_mismatches += 1;
                            pending.push((presentation, block_index, accumulator));
                        }
                    }
                } else if au.substream_segment[presentation].block.iter().any(|block| block.restart_header.is_some()) {
                    bail!("presentation {presentation} has restart headers but no decoded PCM at AU {}", frame.index);
                }
            }

            if pending.is_empty() {
                continue;
            }

            let locations = crate::truehd_repair::locate_restart_headers(&frame.data)
                .with_context(|| format!("scanning restart headers in AU {}", frame.index))?;
            let associated = associate_restart_headers(&au, &frame.data, &locations)?;
            let envelopes = if au.substream_directory.iter().any(|directory| directory.crc_present) {
                derive_substream_repair_envelopes(&au, &frame.data)?
            } else {
                Vec::new()
            };
            let mut patched = frame.data.to_vec();

            for (presentation, block_index, accumulator) in pending {
                let location = associated.iter()
                    .find(|(p, b, _)| *p == presentation && *b == block_index)
                    .map(|(_, _, location)| *location)
                    .ok_or_else(|| anyhow::anyhow!("no source offset for presentation {presentation}, block {block_index} in AU {}", frame.index))?;
                if au.substream_directory[presentation].crc_present {
                    let envelope = envelopes.iter().find(|envelope| {
                        if envelope.presentation != presentation { return false; }
                        let protected_end = envelope.parity_bit.unwrap_or(envelope.end_bit);
                        location.header.start >= envelope.protected_data.start
                            && location.restart_crc_bit + 8 <= protected_end
                    }).ok_or_else(|| anyhow::anyhow!("restart header is outside its derived substream envelope in AU {}", frame.index))?;
                    let parity_bit = envelope.parity_bit.context("CRC-present substream has no parity field")?;
                    let crc_bit = envelope.crc_bit.context("CRC-present substream has no CRC field")?;
                    crate::truehd_repair::patch_restart_integrity(
                        &mut patched,
                        crate::truehd_repair::RestartIntegrityLayout {
                            header: location.header,
                            lossless_check_bit: location.lossless_check_bit,
                            restart_crc_bit: location.restart_crc_bit,
                            substream_data: envelope.protected_data,
                            substream_parity_bit: parity_bit,
                            substream_crc_bit: crc_bit,
                        },
                        accumulator,
                    ).with_context(|| format!("repairing restart/substream integrity at AU {}, presentation {presentation}, block {block_index}", frame.index))?;
                    summary.substreams_reintegrity_updated += 1;
                } else {
                    crate::truehd_repair::patch_restart_header_lossless(
                        &mut patched, location, accumulator,
                    ).with_context(|| format!("repairing restart header at AU {}, presentation {presentation}, block {block_index}", frame.index))?;
                }
                summary.restart_headers_patched += 1;
            }

            output.seek(SeekFrom::Start(frame.offset))
                .with_context(|| format!("seeking to AU {} for repair", frame.index))?;
            output.write_all(&patched)
                .with_context(|| format!("writing repaired AU {}", frame.index))?;
        }
    }
    output.flush().context("flushing repaired TrueHD candidate")?;
    output.sync_all().context("syncing repaired TrueHD candidate")?;
    Ok(summary)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamReport {
    pub input: String,
    pub access_units: Vec<AuReport>,
    pub branches: Vec<BranchReport>,
    pub total_decoded_samples: u64,
    pub sample_rate: Option<u32>,
    pub decode_errors: usize,
    pub parse_errors: usize,
    #[serde(default)]
    pub lossless_checks: Vec<LosslessCheckReport>,
}

/// Aggregate result from a streaming TrueHD parser/decoder pass.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrueHdValidationSummary {
    pub access_units: u64,
    pub total_decoded_samples: u64,
    pub sample_rate: Option<u32>,
    pub parse_errors: usize,
    pub decode_errors: usize,
    pub branch_count: usize,
    pub invalid_branch_count: usize,
    pub lossless_check_count: usize,
    pub lossless_check_mismatch_count: usize,
    /// Restart-header checks deliberately not compared at a seamless branch.
    #[serde(default)]
    pub lossless_checks_skipped_after_branch: usize,
    /// Restart-header candidates that failed syntax/CRC association in the output stream.
    pub restart_header_integrity_errors: usize,
    /// Substream parity bytes that disagree with the protected substream data.
    pub substream_parity_errors: usize,
    /// Substream CRC bytes that disagree with the protected substream data.
    pub substream_crc_errors: usize,
    /// Substream envelopes that could not be reconstructed unambiguously.
    pub substream_layout_errors: usize,
}

/// Incremental playlist validator. Keep one instance for the complete assembled
/// playlist so parser and decoder state survives seamless PlayItem boundaries.
///
/// Feed bounded chunks (64 KiB is a good default). The upstream extractor uses
/// amortized buffer compaction; feeding an entire multi-gigabyte stream at once
/// can make its front-consumption path repeatedly move a very large tail.
pub struct TrueHdStreamValidator {
    extractor: Extractor,
    parser: Parser,
    decoder: Decoder,
    presentation: Option<usize>,
    access_units: u64,
    total_decoded_samples: u64,
    sample_rate: Option<u32>,
    parse_errors: usize,
    decode_errors: usize,
    lossless_states: [LosslessAuditState; 4],
    lossless_check_count: usize,
    lossless_check_mismatch_count: usize,
    lossless_checks_skipped_after_branch: usize,
    restart_header_integrity_errors: usize,
    substream_parity_errors: usize,
    substream_crc_errors: usize,
    substream_layout_errors: usize,
    source_branch_restart_offsets: HashSet<u64>,
    input_bytes: u64,
}

impl TrueHdStreamValidator {
    pub fn new(presentation: usize) -> Result<Self> {
        ensure!(presentation < 4, "presentation must be 0..=3");
        Self::with_presentations(Some(presentation))
    }

    /// Validate every presentation declared by the stream.
    pub fn new_all_presentations() -> Result<Self> {
        Self::with_presentations(None)
    }

    fn with_presentations(presentation: Option<usize>) -> Result<Self> {
        Ok(Self {
            extractor: Extractor::default(),
            parser: Parser::default(),
            decoder: Decoder::default(),
            presentation,
            access_units: 0,
            total_decoded_samples: 0,
            sample_rate: None,
            parse_errors: 0,
            decode_errors: 0,
            lossless_states: std::array::from_fn(|_| LosslessAuditState::default()),
            lossless_check_count: 0,
            lossless_check_mismatch_count: 0,
            lossless_checks_skipped_after_branch: 0,
            restart_header_integrity_errors: 0,
            substream_parity_errors: 0,
            substream_crc_errors: 0,
            substream_layout_errors: 0,
            source_branch_restart_offsets: HashSet::new(),
            input_bytes: 0,
        })
    }

    /// Mark an output AU whose source-side playlist diagnostics confirmed a branch.
    /// This survives streaming validation, where the outgoing AU is no longer present.
    pub fn mark_branch_restart_at_offset(&mut self, output_byte_offset: u64) {
        self.source_branch_restart_offsets.insert(output_byte_offset);
    }

    /// Mark the next access unit at the current streaming input position as a
    /// source-confirmed branch restart. This keeps markers aligned without readback.
    pub fn mark_next_access_unit_as_branch_restart(&mut self) {
        self.source_branch_restart_offsets.insert(self.input_bytes);
    }

    /// Feed another byte range and drain every complete AU currently available.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.input_bytes = self.input_bytes.checked_add(bytes.len() as u64)
            .context("TrueHD validator input byte count overflow")?;
        self.extractor.push_bytes(bytes);
        while let Some(extracted) = self.extractor.next() {
            let frame = match extracted {
                Ok(frame) => frame,
                Err(ExtractError::InsufficientData) => break,
                Err(_error) => {
                    self.parse_errors += 1;
                    continue;
                }
            };
            self.access_units += 1;
            match self.parser.parse_recovering(&frame) {
                Some(au) => {
                    // Audit the integrity bytes in the AU that was actually read back.
                    // locate_restart_headers only returns candidates with a valid restart
                    // CRC; the parsed syntax tree supplies the expected header count and
                    // associate_restart_headers cross-checks their exact locations.
                    let expected_restart_headers = au.substream_segment.iter()
                        .map(|segment| segment.block.iter()
                            .filter(|block| block.restart_header.is_some()).count())
                        .sum::<usize>();
                    match crate::truehd_repair::locate_restart_headers(&frame.data) {
                        Ok(locations) if locations.len() == expected_restart_headers => {
                            if associate_restart_headers(&au, &frame.data, &locations).is_err() {
                                self.restart_header_integrity_errors =
                                    self.restart_header_integrity_errors.saturating_add(1);
                            }
                        }
                        Ok(locations) => {
                            self.restart_header_integrity_errors = self.restart_header_integrity_errors
                                .saturating_add(expected_restart_headers.abs_diff(locations.len()).max(1));
                        }
                        Err(_) => {
                            self.restart_header_integrity_errors =
                                self.restart_header_integrity_errors.saturating_add(1);
                        }
                    }
                    if au.substream_directory.iter().any(|directory| directory.crc_present) {
                        match derive_substream_repair_envelopes(&au, &frame.data) {
                            Ok(envelopes) => {
                                for envelope in envelopes {
                                    if let (Some(parity_bit), Some(crc_bit)) =
                                        (envelope.parity_bit, envelope.crc_bit)
                                    {
                                        let stored_parity = crate::truehd_repair::read_bits(
                                            &frame.data, parity_bit, 8);
                                        let calculated_parity = crate::truehd_repair::substream_parity(
                                            &frame.data, envelope.protected_data);
                                        match (stored_parity, calculated_parity) {
                                            (Ok(stored), Ok(calculated)) if stored != u64::from(calculated) => {
                                                self.substream_parity_errors =
                                                    self.substream_parity_errors.saturating_add(1);
                                            }
                                            (Err(_), _) | (_, Err(_)) => {
                                                self.substream_parity_errors =
                                                    self.substream_parity_errors.saturating_add(1);
                                            }
                                            _ => {}
                                        }
                                        let stored_crc = crate::truehd_repair::read_bits(
                                            &frame.data, crc_bit, 8);
                                        let calculated_crc = crate::truehd_repair::substream_crc8(
                                            &frame.data, envelope.protected_data);
                                        match (stored_crc, calculated_crc) {
                                            (Ok(stored), Ok(calculated)) if stored != u64::from(calculated) => {
                                                self.substream_crc_errors =
                                                    self.substream_crc_errors.saturating_add(1);
                                            }
                                            (Err(_), _) | (_, Err(_)) => {
                                                self.substream_crc_errors =
                                                    self.substream_crc_errors.saturating_add(1);
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                self.substream_layout_errors =
                                    self.substream_layout_errors.saturating_add(1);
                            }
                        }
                    }
                    let decoded = if let Some(presentation) = self.presentation {
                        self.decoder.decode_presentation(&au, presentation)
                            .map(|value| vec![(presentation, value)])
                    } else {
                        self.decoder.decode_presentations(&au, &[true; 4]).map(|all| {
                            all.into_iter().enumerate()
                                .filter_map(|(presentation, decoded)| decoded.map(|value| (presentation, value)))
                                .collect::<Vec<_>>()
                        })
                    };
                    let branch_restart = self.source_branch_restart_offsets.contains(&(frame.offset as u64))
                        || self.parser.branches().iter()
                            .any(|branch| branch.byte_offset == frame.offset);
                    match decoded {
                        Ok(decoded_units) if !decoded_units.is_empty() => {
                            for (presentation, decoded) in decoded_units {
                                self.total_decoded_samples = self.total_decoded_samples
                                    .saturating_add(decoded.sample_length as u64);
                                self.sample_rate = Some(decoded.sampling_frequency);
                                match self.lossless_states[presentation].consume_access_unit(
                                    &au, &decoded, presentation, self.access_units - 1, branch_restart,
                                ) {
                                    Ok(checks) => {
                                        let skipped = checks.iter()
                                            .filter(|check| check.status == "not-compared-after-branch")
                                            .count();
                                        self.lossless_checks_skipped_after_branch += skipped;
                                        let compared = checks.iter()
                                            .filter(|check| check.status != "not-compared-after-branch");
                                        self.lossless_check_count += compared.clone().count();
                                        self.lossless_check_mismatch_count += compared
                                            .filter(|check| check.expected != check.calculated).count();
                                    }
                                    Err(_) => {
                                        self.decode_errors += 1;
                                        self.lossless_states[presentation] = LosslessAuditState::default();
                                    }
                                }
                            }
                        }
                        Ok(_) | Err(_) => {
                            self.decode_errors += 1;
                            self.lossless_states = std::array::from_fn(|_| LosslessAuditState::default());
                        }
                    }
                }
                None => {
                    self.parse_errors += 1;
                    self.lossless_states = std::array::from_fn(|_| LosslessAuditState::default());
                    self.decoder.reset_for_next_major_sync();
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> TrueHdValidationSummary {
        let branches = self.parser.branches();
        TrueHdValidationSummary {
            access_units: self.access_units,
            total_decoded_samples: self.total_decoded_samples,
            sample_rate: self.sample_rate,
            parse_errors: self.parse_errors,
            decode_errors: self.decode_errors,
            branch_count: branches.len(),
            invalid_branch_count: branches.iter().filter(|branch| !branch.conditions.is_valid()).count(),
            lossless_check_count: self.lossless_check_count,
            lossless_check_mismatch_count: self.lossless_check_mismatch_count,
            lossless_checks_skipped_after_branch: self.lossless_checks_skipped_after_branch,
            restart_header_integrity_errors: self.restart_header_integrity_errors,
            substream_parity_errors: self.substream_parity_errors,
            substream_crc_errors: self.substream_crc_errors,
            substream_layout_errors: self.substream_layout_errors,
        }
    }
}

/// Inspect an extracted TrueHD elementary stream. This uses truehdd's extractor,
/// parser, branch model and decoder. It does not infer Blu-ray clip boundaries.
pub fn inspect_truehd(bytes: &[u8], input_name: &str, presentation: usize) -> Result<StreamReport> {
    ensure!(presentation < 4, "presentation must be 0..=3");
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();
    extractor.push_bytes(bytes);

    let mut access_units = Vec::new();
    let mut total_samples = 0u64;
    let mut sample_rate = None;
    let mut parse_errors = 0usize;
    let mut decode_errors = 0usize;
    let mut lossless_state = LosslessAuditState::default();
    let mut lossless_checks = Vec::new();

    for extracted in extractor {
        let frame = match extracted {
            Ok(frame) => frame,
            Err(ExtractError::InsufficientData) => break,
            Err(e) => {
                parse_errors += 1;
                access_units.push(AuReport {
                    index: access_units.len() as u64, source_offset: 0, byte_len: 0,
                    major_sync: false, parsed: false, decoded_samples: None,
                    sample_rate: None, channels: None,
                    parse_error: Some(e.to_string()), decode_error: None,
                });
                continue;
            }
        };
        let mut report = AuReport {
            index: frame.index, source_offset: frame.offset, byte_len: frame.data.len(),
            major_sync: frame.is_major_sync(), parsed: false, decoded_samples: None,
            sample_rate: None, channels: None, parse_error: None, decode_error: None,
        };
        let au = match parser.parse_recovering(&frame) {
            Some(au) => au,
            None => {
                parse_errors += 1;
                lossless_state = LosslessAuditState::default();
                decoder.reset_for_next_major_sync();
                report.parse_error = Some("parser resynchronised; access unit not parsed".into());
                access_units.push(report);
                continue;
            }
        };
        report.parsed = true;
        match decoder.decode_presentation(&au, presentation) {
            Ok(decoded) => {
                total_samples += decoded.sample_length as u64;
                sample_rate = Some(decoded.sampling_frequency);
                report.decoded_samples = Some(decoded.sample_length);
                report.sample_rate = Some(decoded.sampling_frequency);
                report.channels = Some(decoded.channel_count);
                let branch_restart = parser.branches().iter()
                    .any(|branch| branch.au_index as u64 == frame.index);
                match lossless_state.consume_access_unit(&au, &decoded, presentation, frame.index, branch_restart) {
                    Ok(mut checks) => lossless_checks.append(&mut checks),
                    Err(e) => {
                        decode_errors += 1;
                        report.decode_error = Some(format!("lossless-check audit: {e:#}"));
                    }
                }
            }
            Err(e) => {
                decode_errors += 1;
                lossless_state = LosslessAuditState::default();
                report.decode_error = Some(e.to_string());
            }
        }
        access_units.push(report);
    }

    let branches = parser.branches().iter().map(|b| BranchReport {
        au_index: b.au_index, byte_offset: b.byte_offset, sample_position: b.sample,
        decoder_advance: b.advance, valid: b.conditions.is_valid(),
        failed_conditions: b.conditions.failed().into_iter().map(str::to_owned).collect(),
    }).collect();

    Ok(StreamReport {
        input: input_name.to_owned(), access_units, branches,
        total_decoded_samples: total_samples, sample_rate,
        decode_errors, parse_errors, lossless_checks,
    })
}

pub fn inspect_file(path: &Path, presentation: usize) -> Result<StreamReport> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    inspect_truehd(&bytes, &path.display().to_string(), presentation)
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PesSegment {
    /// Byte range in the concatenated elementary payload, end-exclusive.
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub pts_90khz: Option<u64>,
    #[serde(default)]
    pub unwrapped_pts_90khz: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeadingUnanchoredPacket {
    /// Zero-based transport-packet index in the logical input stream (source segments in order).
    pub source_packet_index: u64,
    /// Byte offset of the complete packet in the logical concatenated transport stream.
    pub source_packet_byte_offset: u64,
    /// Payload start offset relative to the complete source packet.
    pub payload_offset_in_packet: usize,
    pub payload_length: usize,
    pub elementary_start: u64,
    pub elementary_end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DemuxReport {
    pub pid: u16,
    pub packet_size: usize,
    /// Physical source-file transitions in the input stream, expressed as
    /// logical transport-stream byte offsets. Empty for non-segmented readers.
    #[serde(default)]
    pub source_segment_boundaries: Vec<crate::segmented_reader::SegmentBoundary>,
    pub pes_packets: u64,
    pub elementary_bytes: u64,
    pub continuity_errors: u64,
    pub transport_errors: u64,
    /// Non-fatal demux error for a secondary PID in a shared multi-PID pass.
    #[serde(default)]
    pub demux_error: Option<String>,
    /// Bytes at the very start of the selected PID carried by PUSI=0 packets
    /// before the first PES start. These are retained as unanchored ES bytes.
    #[serde(default)]
    pub leading_unanchored_bytes: usize,
    #[serde(default)]
    pub leading_unanchored_packets: usize,
    #[serde(default)]
    pub leading_unanchored_elementary_start: Option<u64>,
    #[serde(default)]
    pub leading_unanchored_elementary_end: Option<u64>,
    /// Bounded first/last samples of leading unanchored packet provenance.
    /// Aggregate packet and byte totals above remain exact.
    #[serde(default)]
    pub leading_unanchored_packet_details: Vec<LeadingUnanchoredPacket>,
    /// Non-PUSI payload encountered after a length-delimited PES has completed.
    /// Retained as unanchored elementary-stream continuation data.
    #[serde(default)]
    pub continuation_unanchored_bytes: usize,
    #[serde(default)]
    pub continuation_unanchored_packets: usize,
    /// Bounded first/last samples of PTS-bearing PES timestamps.
    pub pts_90khz: Vec<u64>,
    /// Corresponding unwrapped PTS samples across the 33-bit MPEG clock rollover.
    #[serde(default)]
    pub unwrapped_pts_90khz: Vec<i64>,
    /// Bounded first/last PES samples. Complete PES timing remains attached to
    /// live frame provenance; these report samples are only compact evidence.
    #[serde(default)]
    pub pes_segments: Vec<PesSegment>,
    /// Number of PES segment records omitted from the bounded report sample.
    #[serde(default)]
    pub pes_segments_omitted: u64,
    /// Number of PTS-bearing PES records omitted from the bounded report sample.
    #[serde(default)]
    pub pts_values_omitted: u64,
    /// Number of leading unanchored packet details omitted from the bounded sample.
    #[serde(default)]
    pub leading_unanchored_packet_details_omitted: u64,
}

const MAX_DEMUX_REPORT_SAMPLES: usize = 4;

fn push_bounded_report_sample<T>(samples: &mut Vec<T>, value: T) -> bool {
    if samples.len() < MAX_DEMUX_REPORT_SAMPLES {
        samples.push(value);
        false
    } else {
        // Preserve the first two and most recent two records. The newest
        // record remains last so the active PES range can still be extended.
        samples.remove(2);
        samples.push(value);
        true
    }
}

impl DemuxReport {
    pub(crate) fn record_pes_segment(&mut self, segment: PesSegment) {
        if push_bounded_report_sample(&mut self.pes_segments, segment) {
            self.pes_segments_omitted = self.pes_segments_omitted.saturating_add(1);
        }
    }

    pub(crate) fn record_pts(&mut self, raw: u64, unwrapped: i64) {
        let omitted = push_bounded_report_sample(&mut self.pts_90khz, raw);
        let unwrapped_omitted =
            push_bounded_report_sample(&mut self.unwrapped_pts_90khz, unwrapped);
        debug_assert_eq!(omitted, unwrapped_omitted);
        if omitted {
            self.pts_values_omitted = self.pts_values_omitted.saturating_add(1);
        }
    }

    pub(crate) fn record_leading_unanchored_packet(&mut self, packet: LeadingUnanchoredPacket) {
        if push_bounded_report_sample(&mut self.leading_unanchored_packet_details, packet) {
            self.leading_unanchored_packet_details_omitted =
                self.leading_unanchored_packet_details_omitted.saturating_add(1);
        }
    }
}

/// Return the declared total PES packet size, when PES_packet_length is nonzero.
fn declared_pes_total_len(pes: &[u8]) -> Option<usize> {
    if pes.len() < 6 { return None; }
    let declared = u16::from_be_bytes([pes[4], pes[5]]) as usize;
    (declared != 0).then_some(6 + declared)
}

/// Append only bytes belonging to the current PES. Bytes after its declared
/// length in the same TS payload are transport stuffing and are not ES data.
fn append_pes_payload(pes: &mut Vec<u8>, payload: &[u8]) {
    let remaining = declared_pes_total_len(pes)
        .map(|total| total.saturating_sub(pes.len()))
        .unwrap_or(payload.len());
    pes.extend_from_slice(&payload[..payload.len().min(remaining)]);
}

fn pes_packet_complete(pes: &[u8]) -> bool {
    declared_pes_total_len(pes).is_some_and(|total| pes.len() >= total)
}

/// Extract one PID's PES elementary payload from an MPEG-2 TS or 192-byte M2TS.
/// The caller supplies the PID (normally obtained from the PlayItem STN table/CLPI).
/// A caller may skip a disc-specific prefix at the start of each PES payload; the
/// default is zero because this function does not guess at private Blu-ray framing.
pub fn demux_pid(data: &[u8], pid: u16, pes_payload_prefix: usize) -> Result<(Vec<u8>, DemuxReport)> {
    let mut elementary = Vec::new();
    let report = demux_pid_to_writer(std::io::Cursor::new(data), pid, pes_payload_prefix, &mut elementary)?;
    Ok((elementary, report))
}
/// Demultiplex a segmented source and attach the physical M2TS transition map
/// collected while the demuxer consumes it. The reader remains the sole source
/// of transport bytes; callers retain boundary provenance in the report.
pub fn demux_segmented_pid_to_writer<W: Write>(
    reader: &mut crate::SegmentedReader,
    pid: u16,
    pes_payload_prefix: usize,
    output: &mut W,
) -> Result<DemuxReport> {
    let mut report = demux_pid_to_writer(&mut *reader, pid, pes_payload_prefix, output)?;
    report.source_segment_boundaries = reader.segment_boundaries().to_vec();
    Ok(report)
}

pub fn demux_pid_to_writer<R: Read, W: Write>(mut reader: R, pid: u16, pes_payload_prefix: usize, output: &mut W) -> Result<DemuxReport> {
    ensure!(pid <= 0x1fff, "PID must be in 0..=0x1fff");
    let mut first = [0u8; 5];
    reader.read_exact(&mut first).context("reading initial transport packet bytes")?;
    let packet_size = if first[4] == 0x47 { 192 } else if first[0] == 0x47 { 188 } else { bail!("input is not aligned to 188-byte TS or 192-byte M2TS packets") };
    let sync_offset = if packet_size == 192 { 4 } else { 0 };
    let mut packet = vec![0u8; packet_size];
    packet[..5].copy_from_slice(&first);
    reader.read_exact(&mut packet[5..]).context("reading first transport packet")?;
    let mut current_pes = Vec::new();
    let mut current_pts = None;
    let mut report = DemuxReport {
        pid, packet_size, source_segment_boundaries: Vec::new(), pes_packets: 0, elementary_bytes: 0, continuity_errors: 0, transport_errors: 0, demux_error: None,
        leading_unanchored_bytes: 0, leading_unanchored_packets: 0, leading_unanchored_elementary_start: None,
        leading_unanchored_elementary_end: None, leading_unanchored_packet_details: Vec::new(), leading_unanchored_packet_details_omitted: 0,
        continuation_unanchored_bytes: 0, continuation_unanchored_packets: 0,
        pts_90khz: Vec::new(), unwrapped_pts_90khz: Vec::new(), pes_segments: Vec::new(), pes_segments_omitted: 0, pts_values_omitted: 0,
    };
    let mut seen_pusi = false;
    let mut last_cc: Option<u8> = None;
    let source_packet_index = std::cell::Cell::new(0u64);
    let advance_packet = |reader: &mut R, packet: &mut Vec<u8>| -> Result<bool> {
        let mut first_byte = [0u8; 1];
        let first_read = loop {
            match reader.read(&mut first_byte) {
                Ok(count) => break count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("reading transport stream"),
            }
        };
        if first_read == 0 { return Ok(false); }
        packet[0] = first_byte[0];
        reader.read_exact(&mut packet[1..]).context("reading transport packet after initial packet")?;
        source_packet_index.set(source_packet_index.get().checked_add(1).context("source packet index overflow")?);
        Ok(true)
    };
    let mut previous_pts: Option<(u64, i64)> = None;
    let mut flush = |pes: &mut Vec<u8>, out: &mut W, rep: &mut DemuxReport, prefix: usize, pts: &mut Option<u64>| -> Result<()> {
        if pes.is_empty() { return Ok(()); }
        ensure!(pes.len() >= 9, "truncated PES header for PID 0x{:04x}", rep.pid);
        ensure!(pes[0..3] == [0, 0, 1], "invalid PES start code for PID 0x{:04x}", rep.pid);
        let header_end = 9usize.checked_add(pes[8] as usize).context("PES header length overflow")?;
        ensure!(header_end <= pes.len(), "PES optional header exceeds assembled packet");
        let declared = u16::from_be_bytes([pes[4], pes[5]]) as usize;
        let usable_end = if declared == 0 { pes.len() } else { pes.len().min(6 + declared) };
        ensure!(header_end <= usable_end, "PES packet length shorter than its header");
        let start = header_end.checked_add(prefix).context("PES prefix overflow")?;
        ensure!(start <= usable_end, "configured PES payload prefix exceeds payload length");
        let elementary_start = rep.elementary_bytes;
        let payload = &pes[start..usable_end];
        out.write_all(payload).context("writing demultiplexed elementary payload")?;
        let elementary_end = elementary_start.checked_add(payload.len() as u64).context("elementary-stream byte count overflow")?;
        rep.pes_packets += 1;
        rep.elementary_bytes = elementary_end;
        let packet_pts = pts.take();
        let packet_unwrapped_pts = if let Some(raw) = packet_pts {
            let unwrapped = crate::pes_events::unwrap_next_pts_33(raw, previous_pts)?;
            previous_pts = Some((raw, unwrapped));
            rep.record_pts(raw, unwrapped);
            Some(unwrapped)
        } else {
            None
        };
        rep.record_pes_segment(PesSegment {
            elementary_start, elementary_end, pts_90khz: packet_pts,
            unwrapped_pts_90khz: packet_unwrapped_pts,
        });
        pes.clear();
        Ok(())
    };
    loop {
        let ts = &packet[sync_offset..sync_offset + 188];
        ensure!(ts[0] == 0x47, "TS sync byte missing at packet {}", report.pes_packets);
        let tei = ts[1] & 0x80 != 0;
        let pusi = ts[1] & 0x40 != 0;
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid != pid { if !advance_packet(&mut reader, &mut packet)? { break; } continue; }
        if tei { report.transport_errors += 1; }
        let adaptation_control = (ts[3] >> 4) & 0x03;
        ensure!(adaptation_control != 0, "reserved adaptation_control on PID 0x{:04x}", pid);
        let cc = ts[3] & 0x0f;
        let has_payload = adaptation_control & 1 != 0;
        let mut payload_pos = 4usize;
        if adaptation_control & 2 != 0 {
            let len = ts[4] as usize;
            payload_pos = 5usize.checked_add(len).context("adaptation field overflow")?;
            ensure!(payload_pos <= 188, "adaptation field exceeds TS packet");
        }
        if !has_payload || payload_pos == 188 { if !advance_packet(&mut reader, &mut packet)? { break; } continue; }
        if let Some(prev) = last_cc { let expected = (prev + 1) & 0x0f; if cc != expected { report.continuity_errors += 1; } }
        last_cc = Some(cc);
        let payload = &ts[payload_pos..];
        if pusi {
            seen_pusi = true;
            flush(&mut current_pes, output, &mut report, pes_payload_prefix, &mut current_pts)?;
            ensure!(payload.len() >= 9 && payload[0..3] == [0, 0, 1], "PID 0x{:04x} payload-unit-start is not a PES header", pid);
            append_pes_payload(&mut current_pes, payload);
            let flags = (payload[7] >> 6) & 0x03;
            if flags == 2 || flags == 3 {
                ensure!(payload.len() >= 14, "truncated PES PTS");
                let p = &payload[9..14];
                current_pts = Some((((p[0] as u64 >> 1) & 7) << 30) | ((p[1] as u64) << 22)
                    | (((p[2] as u64 >> 1) & 0x7f) << 15) | ((p[3] as u64) << 7) | ((p[4] as u64 >> 1) & 0x7f));
            }
            if pes_packet_complete(&current_pes) {
                flush(&mut current_pes, output, &mut report, pes_payload_prefix, &mut current_pts)?;
            }
        } else if !current_pes.is_empty() {
            append_pes_payload(&mut current_pes, payload);
            if pes_packet_complete(&current_pes) {
                flush(&mut current_pes, output, &mut report, pes_payload_prefix, &mut current_pts)?;
            }
        } else {
            let elementary_start = report.elementary_bytes;
            output.write_all(payload).context("writing unanchored elementary continuation")?;
            report.elementary_bytes = report.elementary_bytes.checked_add(payload.len() as u64)
                .context("elementary-stream byte count overflow")?;
            if !seen_pusi {
                if report.leading_unanchored_elementary_start.is_none() {
                    report.leading_unanchored_elementary_start = Some(elementary_start);
                }
                report.leading_unanchored_bytes = report.leading_unanchored_bytes
                    .checked_add(payload.len()).context("leading unanchored byte count overflow")?;
                report.leading_unanchored_packets += 1;
                report.leading_unanchored_elementary_end = Some(report.elementary_bytes);
                report.record_leading_unanchored_packet(LeadingUnanchoredPacket {
                    source_packet_index: source_packet_index.get(),
                    source_packet_byte_offset: source_packet_index.get().checked_mul(packet_size as u64)
                        .context("source packet byte offset overflow")?,
                    payload_offset_in_packet: sync_offset + payload_pos,
                    payload_length: payload.len(),
                    elementary_start,
                    elementary_end: report.elementary_bytes,
                });
            } else {
                report.continuation_unanchored_bytes = report.continuation_unanchored_bytes
                    .checked_add(payload.len()).context("continuation unanchored byte count overflow")?;
                report.continuation_unanchored_packets += 1;
            }
        }
        if !advance_packet(&mut reader, &mut packet)? { break; }
    }
    flush(&mut current_pes, output, &mut report, pes_payload_prefix, &mut current_pts)?;
    ensure!(report.pes_packets > 0 || report.leading_unanchored_bytes > 0, "no PES packets or leading elementary payload found for PID 0x{:04x}", pid);
    Ok(report)
}
/// Demux two distinct PIDs during a single transport-stream traversal.
/// This is used by playlist diagnostics to extract the selected audio and
/// primary-video elementary streams without scanning the M2TS twice.
struct MultiPidDemuxState<'a> {
    output: &'a mut dyn Write,
    report: DemuxReport,
    pes_payload_prefix: usize,
    current_pes: Vec<u8>,
    current_pts: Option<u64>,
    previous_pts: Option<(u64, i64)>,
    seen_pusi: bool,
    last_cc: Option<u8>,
    disabled: bool,
}

impl<'a> MultiPidDemuxState<'a> {
    fn new(pid: u16, pes_payload_prefix: usize, output: &'a mut dyn Write) -> Self {
        Self {
            output,
            report: DemuxReport {
                pid, packet_size: 0, source_segment_boundaries: Vec::new(), pes_packets: 0, elementary_bytes: 0,
                continuity_errors: 0, transport_errors: 0, demux_error: None,
                leading_unanchored_bytes: 0, leading_unanchored_packets: 0,
                leading_unanchored_elementary_start: None,
                leading_unanchored_elementary_end: None,
                leading_unanchored_packet_details: Vec::new(), leading_unanchored_packet_details_omitted: 0,
                continuation_unanchored_bytes: 0, continuation_unanchored_packets: 0,
                pts_90khz: Vec::new(), unwrapped_pts_90khz: Vec::new(),
                pes_segments: Vec::new(), pes_segments_omitted: 0, pts_values_omitted: 0,
            },
            pes_payload_prefix,
            current_pes: Vec::new(),
            current_pts: None,
            previous_pts: None,
            seen_pusi: false,
            last_cc: None,
            disabled: false,
        }
    }

    fn flush_pes(&mut self) -> Result<()> {
        if self.current_pes.is_empty() { return Ok(()); }
        ensure!(self.current_pes.len() >= 9,
            "truncated PES header for PID 0x{:04x}", self.report.pid);
        ensure!(self.current_pes[0..3] == [0, 0, 1],
            "invalid PES start code for PID 0x{:04x}", self.report.pid);
        let header_end = 9usize.checked_add(self.current_pes[8] as usize)
            .context("PES header length overflow")?;
        ensure!(header_end <= self.current_pes.len(),
            "PES optional header exceeds assembled packet");
        let declared = u16::from_be_bytes([self.current_pes[4], self.current_pes[5]]) as usize;
        let usable_end = if declared == 0 { self.current_pes.len() }
            else { self.current_pes.len().min(6 + declared) };
        ensure!(header_end <= usable_end, "PES packet length shorter than its header");
        let start = header_end.checked_add(self.pes_payload_prefix)
            .context("PES prefix overflow")?;
        ensure!(start <= usable_end,
            "configured PES payload prefix exceeds payload length");
        let elementary_start = self.report.elementary_bytes;
        let payload = &self.current_pes[start..usable_end];
        self.output.write_all(payload).context("writing demultiplexed elementary payload")?;
        let elementary_end = elementary_start.checked_add(payload.len() as u64)
            .context("elementary-stream byte count overflow")?;
        self.report.pes_packets += 1;
        self.report.elementary_bytes = elementary_end;
        let packet_pts = self.current_pts.take();
        let packet_unwrapped_pts = if let Some(raw) = packet_pts {
            let unwrapped = crate::pes_events::unwrap_next_pts_33(raw, self.previous_pts)?;
            self.previous_pts = Some((raw, unwrapped));
            self.report.record_pts(raw, unwrapped);
            Some(unwrapped)
        } else {
            None
        };
        self.report.record_pes_segment(PesSegment {
            elementary_start, elementary_end, pts_90khz: packet_pts,
            unwrapped_pts_90khz: packet_unwrapped_pts,
        });
        self.current_pes.clear();
        Ok(())
    }

    fn push_packet(&mut self, ts: &[u8]) -> Result<()> {
        if self.disabled { return Ok(()); }
        let tei = ts[1] & 0x80 != 0;
        let pusi = ts[1] & 0x40 != 0;
        if tei { self.report.transport_errors += 1; }
        let adaptation_control = (ts[3] >> 4) & 0x03;
        ensure!(adaptation_control != 0,
            "reserved adaptation_control on PID 0x{:04x}", self.report.pid);
        let cc = ts[3] & 0x0f;
        let has_payload = adaptation_control & 1 != 0;
        let mut payload_pos = 4usize;
        if adaptation_control & 2 != 0 {
            let len = ts[4] as usize;
            payload_pos = 5usize.checked_add(len).context("adaptation field overflow")?;
            ensure!(payload_pos <= 188, "adaptation field exceeds TS packet");
        }
        if !has_payload || payload_pos == 188 { return Ok(()); }
        if let Some(previous) = self.last_cc {
            let expected = (previous + 1) & 0x0f;
            if cc != expected { self.report.continuity_errors += 1; }
        }
        self.last_cc = Some(cc);
        let payload = &ts[payload_pos..];
        if pusi {
            self.seen_pusi = true;
            self.flush_pes()?;
            ensure!(payload.len() >= 9 && payload[0..3] == [0, 0, 1],
                "PID 0x{:04x} payload-unit-start is not a PES header", self.report.pid);
            append_pes_payload(&mut self.current_pes, payload);
            let flags = (payload[7] >> 6) & 0x03;
            if flags == 2 || flags == 3 {
                ensure!(payload.len() >= 14, "truncated PES PTS");
                let p = &payload[9..14];
                self.current_pts = Some(
                    (((p[0] as u64 >> 1) & 7) << 30)
                    | ((p[1] as u64) << 22)
                    | (((p[2] as u64 >> 1) & 0x7f) << 15)
                    | ((p[3] as u64) << 7)
                    | ((p[4] as u64 >> 1) & 0x7f)
                );
            }
            if pes_packet_complete(&self.current_pes) { self.flush_pes()?; }
        } else if !self.current_pes.is_empty() {
            append_pes_payload(&mut self.current_pes, payload);
            if pes_packet_complete(&self.current_pes) { self.flush_pes()?; }
        } else {
            self.output.write_all(payload).context("writing unanchored elementary continuation")?;
            self.report.elementary_bytes = self.report.elementary_bytes
                .checked_add(payload.len() as u64).context("elementary-stream byte count overflow")?;
            if !self.seen_pusi {
                if self.report.leading_unanchored_elementary_start.is_none() {
                    self.report.leading_unanchored_elementary_start =
                        Some(self.report.elementary_bytes - payload.len() as u64);
                }
                self.report.leading_unanchored_bytes = self.report.leading_unanchored_bytes
                    .checked_add(payload.len()).context("leading unanchored byte count overflow")?;
                self.report.leading_unanchored_packets += 1;
                self.report.leading_unanchored_elementary_end = Some(self.report.elementary_bytes);
            } else {
                self.report.continuation_unanchored_bytes = self.report.continuation_unanchored_bytes
                    .checked_add(payload.len()).context("continuation unanchored byte count overflow")?;
                self.report.continuation_unanchored_packets += 1;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<DemuxReport> {
        if self.report.demux_error.is_none() { self.flush_pes()?; }
        // An absent secondary PID is returned as an empty report so callers
        // can record a video-probe failure without aborting audio diagnostics.
        Ok(self.report)
    }
}

/// Read the transport stream once and route packets for two PIDs to separate
/// elementary-stream writers. The PIDs must be distinct.
pub fn demux_two_pids_to_writers<R: Read, W1: Write, W2: Write>(
    mut reader: R,
    first_pid: u16,
    second_pid: u16,
    first_prefix: usize,
    second_prefix: usize,
    first_output: &mut W1,
    second_output: &mut W2,
) -> Result<(DemuxReport, DemuxReport)> {
    ensure!(first_pid <= 0x1fff && second_pid <= 0x1fff,
        "PIDs must be in 0..=0x1fff");
    ensure!(first_pid != second_pid, "two-PID demux requires distinct PIDs");
    let mut first = [0u8; 5];
    reader.read_exact(&mut first).context("reading initial transport packet bytes")?;
    let packet_size = if first[4] == 0x47 { 192 }
        else if first[0] == 0x47 { 188 }
        else { bail!("input is not aligned to 188-byte TS or 192-byte M2TS packets") };
    let sync_offset = if packet_size == 192 { 4 } else { 0 };
    let mut packet = vec![0u8; packet_size];
    packet[..5].copy_from_slice(&first);
    reader.read_exact(&mut packet[5..]).context("reading first transport packet")?;
    let mut first_state = MultiPidDemuxState::new(first_pid, first_prefix, first_output);
    let mut second_state = MultiPidDemuxState::new(second_pid, second_prefix, second_output);
    first_state.report.packet_size = packet_size;
    second_state.report.packet_size = packet_size;

    loop {
        let ts = &packet[sync_offset..sync_offset + 188];
        ensure!(ts[0] == 0x47, "TS sync byte missing during two-PID demux");
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == first_pid {
            first_state.push_packet(ts)?;
        } else if packet_pid == second_pid && second_state.report.demux_error.is_none() {
            if let Err(error) = second_state.push_packet(ts) {
                second_state.report.demux_error = Some(format!("{error:#}"));
                second_state.current_pes.clear();
                second_state.disabled = true;
            }
        }
        let mut first_byte = [0u8; 1];
        let first_read = loop {
            match reader.read(&mut first_byte) {
                Ok(count) => break count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("reading transport stream"),
            }
        };
        if first_read == 0 { break; }
        packet[0] = first_byte[0];
        reader.read_exact(&mut packet[1..])
            .context("reading transport packet after initial packet")?;
    }

    Ok((first_state.finish()?, second_state.finish()?))
}

pub fn demux_pid_from_reader<R: Read>(reader: R, pid: u16, pes_payload_prefix: usize) -> Result<(Vec<u8>, DemuxReport)> {
    let mut elementary = Vec::new();
    let report = demux_pid_to_writer(reader, pid, pes_payload_prefix, &mut elementary)?;
    Ok((elementary, report))
}

pub fn write_json<T: Serialize>(value: &T, path: &Path) -> Result<()> {
    let file = fs::File::create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, value)
        .with_context(|| format!("serializing {}", path.display()))?;
    writer.flush().with_context(|| format!("flushing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demuxes_a_single_pes_from_ts_pid() {
        let pid: u16 = 0x1100;
        let audio = [0xF8, 0x72, 0x6F, 0xBA];
        let mut pes = vec![0, 0, 1, 0xBD, 0, 7, 0x80, 0, 0];
        pes.extend_from_slice(&audio);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = 0x40 | ((pid >> 8) as u8 & 0x1f);
        packet[2] = pid as u8;
        packet[3] = 0x30;
        let adaptation_len = 183 - pes.len();
        packet[4] = adaptation_len as u8;
        packet[5] = 0;
        let payload_at = 5 + adaptation_len;
        packet[payload_at..payload_at + pes.len()].copy_from_slice(&pes);
        let (out, report) = demux_pid(&packet, pid, 0).unwrap();
        assert_eq!(out, audio);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.continuity_errors, 0);
        assert_eq!(report.pes_segments.len(), 1);
        assert_eq!(report.pes_segments[0].elementary_start, 0);
        assert_eq!(report.pes_segments[0].elementary_end, audio.len() as u64);
        assert_eq!(report.pes_segments[0].pts_90khz, None);
    }

    fn make_test_ts_packet(pid: u16, continuity_counter: u8, pusi: bool, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = (((pid >> 8) as u8) & 0x1f) | if pusi { 0x40 } else { 0 };
        packet[2] = pid as u8;
        if payload.len() == 184 {
            packet[3] = 0x10 | (continuity_counter & 0x0f);
            packet[4..].copy_from_slice(payload);
        } else {
            packet[3] = 0x30 | (continuity_counter & 0x0f);
            let adaptation_len = 183 - payload.len();
            packet[4] = adaptation_len as u8;
            if adaptation_len > 0 {
                packet[5] = 0;
            }
            let payload_at = 5 + adaptation_len;
            packet[payload_at..payload_at + payload.len()].copy_from_slice(payload);
        }
        packet
    }

    #[test]
    fn two_pid_demux_matches_independent_single_pid_demuxes() {
        let audio_pid = 0x1100;
        let video_pid = 0x1011;
        let audio_payload = [0xf8, 0x72, 0x6f, 0xba, 0x01, 0x02];
        let video_payload = [0x00, 0x00, 0x01, 0x65, 0xaa, 0xbb, 0xcc];
        let audio_pes = [
            0, 0, 1, 0xbd, 0, 9, 0x80, 0, 0,
            audio_payload[0], audio_payload[1], audio_payload[2],
            audio_payload[3], audio_payload[4], audio_payload[5],
        ];
        let video_pes = [
            0, 0, 1, 0xe0, 0, 10, 0x80, 0, 0,
            video_payload[0], video_payload[1], video_payload[2],
            video_payload[3], video_payload[4], video_payload[5], video_payload[6],
        ];
        let mut transport_stream = make_test_ts_packet(audio_pid, 0, true, &audio_pes);
        transport_stream.extend_from_slice(&make_test_ts_packet(video_pid, 0, true, &video_pes));

        let (expected_audio, expected_audio_report) =
            demux_pid(&transport_stream, audio_pid, 0).unwrap();
        let (expected_video, expected_video_report) =
            demux_pid(&transport_stream, video_pid, 0).unwrap();
        let mut actual_audio = Vec::new();
        let mut actual_video = Vec::new();
        let (actual_audio_report, actual_video_report) = demux_two_pids_to_writers(
            std::io::Cursor::new(transport_stream),
            audio_pid, video_pid, 0, 0, &mut actual_audio, &mut actual_video,
        ).unwrap();

        assert_eq!(actual_audio, expected_audio);
        assert_eq!(actual_video, expected_video);
        assert_eq!(
            serde_json::to_value(actual_audio_report).unwrap(),
            serde_json::to_value(expected_audio_report).unwrap()
        );
        assert_eq!(
            serde_json::to_value(actual_video_report).unwrap(),
            serde_json::to_value(expected_video_report).unwrap()
        );
    }

    #[test]
    fn single_and_multi_pid_reports_bound_pts_samples_without_losing_rollover_state() {
        fn encode_pts(pts: u64) -> [u8; 5] {
            [
                ((((pts >> 30) & 0x07) << 1) as u8) | 1,
                (pts >> 22) as u8,
                ((((pts >> 15) & 0x7f) << 1) as u8) | 1,
                (pts >> 7) as u8,
                (((pts & 0x7f) << 1) as u8) | 1,
            ]
        }
        fn pes_with_pts(pts: u64, payload: u8) -> Vec<u8> {
            let declared = 9usize;
            let mut pes = vec![
                0, 0, 1, 0xbd,
                (declared >> 8) as u8, declared as u8,
                0x80, 0x80, 5,
            ];
            pes.extend_from_slice(&encode_pts(pts));
            pes.push(payload);
            pes
        }
        fn assert_samples(report: &DemuxReport) {
            let modulus = crate::timing::PTS_MODULUS;
            assert_eq!(report.pes_packets, 20);
            assert_eq!(report.pes_segments.len(), 4);
            assert_eq!(report.pes_segments_omitted, 16);
            assert_eq!(report.pts_values_omitted, 16);
            assert_eq!(report.pts_90khz, vec![modulus - 10, modulus - 9, 8, 9]);
            assert_eq!(report.unwrapped_pts_90khz, vec![
                (modulus - 10) as i64, (modulus - 9) as i64,
                modulus as i64 + 8, modulus as i64 + 9,
            ]);
            assert_eq!(report.pes_segments[2].unwrapped_pts_90khz, Some(modulus as i64 + 8));
            assert_eq!(report.pes_segments[3].unwrapped_pts_90khz, Some(modulus as i64 + 9));
        }

        let audio_pid = 0x1106;
        let video_pid = 0x1012;
        let modulus = crate::timing::PTS_MODULUS;
        let mut transport = Vec::new();
        for index in 0..20u64 {
            let pts = (modulus - 10 + index) % modulus;
            transport.extend_from_slice(&make_test_ts_packet(
                audio_pid, index as u8, true, &pes_with_pts(pts, index as u8),
            ));
            transport.extend_from_slice(&make_test_ts_packet(
                video_pid, index as u8, true, &pes_with_pts(pts, index as u8),
            ));
        }

        let mut audio_output = Vec::new();
        let mut video_output = Vec::new();
        let (audio_multi, video_multi) = demux_two_pids_to_writers(
            std::io::Cursor::new(transport.clone()),
            audio_pid, video_pid, 0, 0, &mut audio_output, &mut video_output,
        ).unwrap();
        assert_samples(&audio_multi);
        assert_samples(&video_multi);

        let mut single_output = Vec::new();
        let audio_single = demux_pid_to_writer(
            std::io::Cursor::new(transport.clone()), audio_pid, 0, &mut single_output,
        ).unwrap();
        assert_samples(&audio_single);
        let mut single_output = Vec::new();
        let video_single = demux_pid_to_writer(
            std::io::Cursor::new(transport), video_pid, 0, &mut single_output,
        ).unwrap();
        assert_samples(&video_single);
    }

    #[test]
    fn streaming_demux_matches_slice_demux_for_ts_and_m2ts_packets() {
        let pid = 0x1100;
        let pes = [0, 0, 1, 0xbd, 0, 7, 0x80, 0, 0, 0xf8, 0x72, 0x6f, 0xba];
        let ts_packet = make_test_ts_packet(pid, 0, true, &pes);

        for packet_size in [188usize, 192usize] {
            let mut input = Vec::new();
            if packet_size == 192 {
                input.extend_from_slice(&[0, 0, 0, 0]);
            }
            input.extend_from_slice(&ts_packet);

            let (expected_bytes, expected_report) = demux_pid(&input, pid, 0).unwrap();
            let (actual_bytes, actual_report) =
                demux_pid_from_reader(std::io::Cursor::new(input), pid, 0).unwrap();

            assert_eq!(actual_bytes, expected_bytes);
            assert_eq!(
                serde_json::to_value(actual_report).unwrap(),
                serde_json::to_value(expected_report).unwrap()
            );
        }
    }

    #[test]
    fn writer_demux_matches_the_in_memory_compatibility_api() {
        let pid = 0x1100;
        let pes = [0, 0, 1, 0xbd, 0, 7, 0x80, 0, 0, 0xf8, 0x72, 0x6f, 0xba];
        let packet = make_test_ts_packet(pid, 0, true, &pes);
        let (expected, expected_report) = demux_pid(&packet, pid, 0).unwrap();
        let mut actual = Vec::new();
        let actual_report = demux_pid_to_writer(std::io::Cursor::new(packet), pid, 0, &mut actual).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(serde_json::to_value(actual_report).unwrap(), serde_json::to_value(expected_report).unwrap());
    }

    fn make_length_delimited_pes_with_following_unanchored_payload(pid: u16) -> (Vec<u8>, Vec<u8>) {
        let pes_payload = vec![0x35; 351];
        let declared_length = 3 + pes_payload.len();
        let mut pes = vec![
            0, 0, 1, 0xbd,
            (declared_length >> 8) as u8, declared_length as u8,
            0x80, 0, 0,
        ];
        pes.extend_from_slice(&pes_payload);

        let continuation = vec![0x79; 1441];
        let mut transport_stream = Vec::new();
        let mut continuity_counter = 0u8;
        for (index, chunk) in pes.chunks(184).enumerate() {
            transport_stream.extend_from_slice(&make_test_ts_packet(
                pid, continuity_counter, index == 0, chunk,
            ));
            continuity_counter = continuity_counter.wrapping_add(1);
        }
        for chunk in continuation.chunks(184) {
            transport_stream.extend_from_slice(&make_test_ts_packet(
                pid, continuity_counter, false, chunk,
            ));
            continuity_counter = continuity_counter.wrapping_add(1);
        }

        let mut expected = pes_payload;
        expected.extend_from_slice(&continuation);
        (transport_stream, expected)
    }

    #[test]
    fn segmented_demux_preserves_unanchored_payload_after_declared_pes_end() {
        let pid = 0x1100;
        let (transport_stream, expected) =
            make_length_delimited_pes_with_following_unanchored_payload(pid);
        // The first file ends after the length-delimited PES. The next file
        // starts with PUSI=0 payload that continues the codec access unit.
        let boundary = 2 * 188;
        let first_path = std::env::temp_dir().join(format!(
            "bd-thd-segmented-demux-{}-first.ts", std::process::id()
        ));
        let second_path = std::env::temp_dir().join(format!(
            "bd-thd-segmented-demux-{}-second.ts", std::process::id()
        ));
        std::fs::write(&first_path, &transport_stream[..boundary]).unwrap();
        std::fs::write(&second_path, &transport_stream[boundary..]).unwrap();

        let reader = SegmentedReader::new([first_path.as_path(), second_path.as_path()]);
        let mut actual = Vec::new();
        let report = demux_pid_to_writer(reader, pid, 0, &mut actual).unwrap();

        assert_eq!(actual, expected);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.elementary_bytes, expected.len() as u64);
        assert_eq!(report.continuation_unanchored_bytes, 1441);
        assert_eq!(report.continuation_unanchored_packets, 8);
        assert_eq!(report.pes_segments[0].elementary_end, 351);

        std::fs::remove_file(first_path).unwrap();
        std::fs::remove_file(second_path).unwrap();
    }

    #[test]
    fn two_pid_demux_preserves_unanchored_payload_after_declared_pes_end() {
        let audio_pid = 0x1100;
        let video_pid = 0x1011;
        let (transport_stream, expected) =
            make_length_delimited_pes_with_following_unanchored_payload(audio_pid);
        let mut actual_audio = Vec::new();
        let mut actual_video = Vec::new();
        let (audio_report, _video_report) = demux_two_pids_to_writers(
            std::io::Cursor::new(transport_stream),
            audio_pid, video_pid, 0, 0,
            &mut actual_audio, &mut actual_video,
        ).unwrap();

        assert_eq!(actual_audio, expected);
        assert_eq!(audio_report.continuation_unanchored_bytes, 1441);
        assert_eq!(audio_report.continuation_unanchored_packets, 8);
    }

    #[test]
    fn streaming_demux_rejects_a_truncated_transport_packet() {
        let pid = 0x1100;
        let packet = make_test_ts_packet(pid, 0, true, &[0, 0, 1, 0xbd, 0, 3, 0x80, 0, 0]);
        let truncated = &packet[..packet.len() - 1];
        assert!(demux_pid_from_reader(std::io::Cursor::new(truncated), pid, 0).is_err());
    }

    #[test]
    fn preserves_initial_pusi_zero_payload_and_recovers_truehd_access_units() {
        let pid = 0x1100;
        let fixture = truehd::process::EXAMPLE_DATA;
        let expected = inspect_truehd(fixture, "fixture", 0).unwrap();
        assert!(!expected.access_units.is_empty());

        let mut transport_stream = Vec::new();
        let mut continuity_counter = 0u8;
        for chunk in fixture.chunks(184) {
            transport_stream.extend_from_slice(&make_test_ts_packet(
                pid, continuity_counter, false, chunk,
            ));
            continuity_counter = continuity_counter.wrapping_add(1);
        }

        // The first actual PES start follows the unanchored prefix. An empty
        // PES payload is sufficient to close the transport-stream fixture.
        let pes_header = [0, 0, 1, 0xbd, 0, 3, 0x80, 0, 0];
        transport_stream.extend_from_slice(&make_test_ts_packet(
            pid, continuity_counter, true, &pes_header,
        ));

        let (elementary, report) = demux_pid(&transport_stream, pid, 0).unwrap();
        assert!(elementary.starts_with(fixture));
        assert_eq!(report.leading_unanchored_bytes, fixture.len());
        assert_eq!(report.leading_unanchored_packets, fixture.chunks(184).count());
        assert_eq!(report.leading_unanchored_elementary_start, Some(0));
        assert_eq!(report.leading_unanchored_elementary_end, Some(fixture.len() as u64));

        let recovered = inspect_truehd(&elementary, "demuxed-fixture", 0).unwrap();
        assert_eq!(recovered.access_units.len(), expected.access_units.len());
        assert_eq!(recovered.parse_errors, expected.parse_errors);
    }

    #[test]
    fn preserves_leading_pusi_zero_payload_when_clip_ends_before_first_pusi() {
        let pid = 0x1100;
        let fixture = truehd::process::EXAMPLE_DATA;
        let mut transport_stream = Vec::new();
        let mut continuity_counter = 0u8;
        for chunk in fixture.chunks(184) {
            transport_stream.extend_from_slice(&make_test_ts_packet(
                pid, continuity_counter, false, chunk,
            ));
            continuity_counter = continuity_counter.wrapping_add(1);
        }

        let (elementary, report) = demux_pid(&transport_stream, pid, 0).unwrap();
        assert_eq!(elementary, fixture);
        assert_eq!(report.pes_packets, 0);
        assert_eq!(report.leading_unanchored_bytes, fixture.len());
        assert_eq!(report.leading_unanchored_packets, fixture.chunks(184).count());
        assert_eq!(report.leading_unanchored_elementary_start, Some(0));
        assert_eq!(report.leading_unanchored_elementary_end, Some(fixture.len() as u64));
        assert_eq!(report.elementary_bytes, fixture.len() as u64);
    }

    #[test]
    fn upstream_truehd_fixture_can_be_extracted_and_decoded() {
        let report = inspect_truehd(truehd::process::EXAMPLE_DATA, "upstream-fixture", 0).unwrap();
        assert!(!report.access_units.is_empty());
        assert_eq!(report.parse_errors, 0);
    }

    #[test]
    fn incremental_validator_matches_whole_buffer_inspection_for_small_chunks() {
        let bytes = truehd::process::EXAMPLE_DATA;
        let expected = inspect_truehd(bytes, "upstream-fixture", 0).unwrap();
        let mut validator = TrueHdStreamValidator::new(0).unwrap();
        for chunk in bytes.chunks(7) {
            validator.push_bytes(chunk).unwrap();
        }
        let actual = validator.finish();
        assert_eq!(actual.access_units + actual.parse_errors as u64, expected.access_units.len() as u64);
        assert_eq!(actual.parse_errors, expected.parse_errors);
        assert_eq!(actual.decode_errors, expected.decode_errors);
        assert_eq!(actual.total_decoded_samples, expected.total_decoded_samples);
        assert_eq!(actual.sample_rate, expected.sample_rate);
    }

    #[test]
    fn rejects_bad_mpls_signature() {
        assert!(parse_mpls(b"not a playlist").is_err());
    }

    #[test]
    fn rejects_truncated_mpls() {
        assert!(parse_mpls(b"MPLS0100").is_err());
    }

    #[test]
    fn parses_minimal_playlist_item() {
        let mut b = vec![0u8; 40];
        b[0..4].copy_from_slice(b"MPLS");
        b[4..8].copy_from_slice(b"0100");
        b[8..12].copy_from_slice(&40u32.to_be_bytes());
        // Playlist section: length, reserved, playitem count, subpath count.
        let mut sec = Vec::new();
        sec.extend_from_slice(&0u32.to_be_bytes());
        sec.extend_from_slice(&[0, 0]);
        sec.extend_from_slice(&1u16.to_be_bytes());
        sec.extend_from_slice(&0u16.to_be_bytes());
        let mut item = Vec::new();
        item.extend_from_slice(b"00001");
        item.extend_from_slice(b"M2TS");
        item.extend_from_slice(&0x0005u16.to_be_bytes());
        item.push(0);
        item.extend_from_slice(&100u32.to_be_bytes());
        item.extend_from_slice(&90100u32.to_be_bytes());
        item.extend_from_slice(&[0u8; 8]);
        item.push(0);
        item.push(0);
        item.extend_from_slice(&0u16.to_be_bytes());
        item.extend_from_slice(&14u16.to_be_bytes());
        item.extend_from_slice(&[0u8; 14]);
        sec.extend_from_slice(&(item.len() as u16).to_be_bytes());
        sec.extend_from_slice(&item);
        let len = (sec.len() - 4) as u32;
        sec[0..4].copy_from_slice(&len.to_be_bytes());
        b.extend_from_slice(&sec);
        let parsed = parse_mpls(&b).unwrap();
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].clip_id, "00001");
        assert_eq!(parsed.items[0].duration_90khz, 180000);
        assert_eq!(parsed.items[0].connection_condition, 5);
        assert!(!parsed.items[0].is_multi_angle);
    }
}

#[cfg(test)]
mod lossless_audit_tests {
    use super::*;
    use truehd::structs::{
        block::Block,
        restart_header::{RestartHeader, RestartSyncWord},
        substream::SubstreamSegment,
    };

    fn restart(lossless_check: u8) -> RestartHeader {
        let mut header = RestartHeader::default();
        header.restart_sync_word = RestartSyncWord::A;
        header.lossless_check = lossless_check;
        header.max_matrix_chan = 0;
        header.ch_assign[0] = 0;
        header
    }

    #[test]
    fn repairs_a_synthetic_lossless_check_corruption_end_to_end() {
        let mut source = truehd::process::EXAMPLE_DATA.to_vec();
        let mut extractor = Extractor::default();
        extractor.push_bytes(&source);
        let frame = extractor.next().expect("example stream contains an access unit").unwrap();
        let mut parser = Parser::default();
        let au = parser.parse_recovering(&frame).expect("example access unit parses");
        let mut decoder = Decoder::default();
        let decoded = decoder.decode_presentations(&au, &[true; 4]).unwrap();

        let locations = crate::truehd_repair::locate_restart_headers(&frame.data).unwrap();
        let associated = associate_restart_headers(&au, &frame.data, &locations).unwrap();
        let mut states: [LosslessAuditState; 4] =
            std::array::from_fn(|_| LosslessAuditState::default());
        let mut selected = None;
        for presentation in 0..4 {
            if let Some(decoded_presentation) = decoded[presentation].as_ref() {
                let (_, accumulators) = states[presentation]
                    .consume_access_unit_with_accumulators(
                        &au, decoded_presentation, presentation, frame.index, false,
                    ).unwrap();
                if let Some((block_index, accumulator)) = accumulators.first().copied() {
                    selected = Some((presentation, block_index, accumulator));
                    break;
                }
            }
        }
        let (presentation, block_index, accumulator) =
            selected.expect("example access unit contains a restart header");
        let location = associated.iter()
            .find(|(p, b, _)| *p == presentation && *b == block_index)
            .map(|(_, _, location)| *location)
            .expect("restart header is associated with its parsed block");

        let mut corrupted = frame.data.to_vec();
        if au.substream_directory[presentation].crc_present {
            let envelopes = derive_substream_repair_envelopes(&au, &frame.data).unwrap();
            let envelope = envelopes.iter().find(|item| item.presentation == presentation).unwrap();
            crate::truehd_repair::patch_restart_integrity(
                &mut corrupted,
                crate::truehd_repair::RestartIntegrityLayout {
                    header: location.header,
                    lossless_check_bit: location.lossless_check_bit,
                    restart_crc_bit: location.restart_crc_bit,
                    substream_data: envelope.protected_data,
                    substream_parity_bit: envelope.parity_bit.unwrap(),
                    substream_crc_bit: envelope.crc_bit.unwrap(),
                },
                accumulator ^ 1,
            ).unwrap();
        } else {
            crate::truehd_repair::patch_restart_header_lossless(
                &mut corrupted, location, accumulator ^ 1,
            ).unwrap();
        }

        let start = frame.offset as usize;
        let end = start + corrupted.len();
        source[start..end].copy_from_slice(&corrupted);
        let temp = tempfile::NamedTempFile::new().unwrap();
        fs::write(temp.path(), &source).unwrap();

        let repaired = repair_truehd_file(temp.path()).unwrap();
        assert!(repaired.lossless_check_mismatches >= 1);
        assert!(repaired.restart_headers_patched >= 1);

        let mut validator = TrueHdStreamValidator::new_all_presentations().unwrap();
        validator.push_bytes(&fs::read(temp.path()).unwrap()).unwrap();
        let report = validator.finish();
        assert_eq!(report.parse_errors, 0);
        assert_eq!(report.decode_errors, 0);
        assert_eq!(report.lossless_check_mismatch_count, 0);
        assert_eq!(report.restart_header_integrity_errors, 0);
        assert_eq!(report.substream_parity_errors, 0);
        assert_eq!(report.substream_crc_errors, 0);
        assert_eq!(report.substream_layout_errors, 0);
    }

    #[test]
    fn readback_validator_honours_source_branch_restart_marker() {
        const OUTGOING_LEN: usize = 6404;
        let captured = include_bytes!("../tests/fixtures/truehd-branch-pair.thd");
        let incoming = &captured[OUTGOING_LEN..];
        let mut validator = TrueHdStreamValidator::new_all_presentations().unwrap();
        validator.mark_branch_restart_at_offset(0);
        validator.push_bytes(incoming).unwrap();
        let report = validator.finish();
        assert_eq!(report.parse_errors, 0);
        assert_eq!(report.decode_errors, 0);
        assert_eq!(report.lossless_check_mismatch_count, 0);
        assert!(report.lossless_checks_skipped_after_branch >= 3);
    }

    #[test]
    fn output_validator_detects_corrupt_truehd_integrity_fields() {
        let clean = truehd::process::EXAMPLE_DATA.to_vec();
        let mut extractor = Extractor::default();
        extractor.push_bytes(&clean);
        let frame = extractor.next().expect("fixture contains an access unit").unwrap();
        let mut parser = Parser::default();
        let au = parser.parse_recovering(&frame).expect("fixture access unit parses");
        let locations = crate::truehd_repair::locate_restart_headers(&frame.data).unwrap();
        let location = *locations.first().expect("fixture contains a restart header");
        let envelopes = derive_substream_repair_envelopes(&au, &frame.data).unwrap();
        let envelope = envelopes.iter()
            .find(|item| item.parity_bit.is_some() && item.crc_bit.is_some())
            .expect("fixture contains a CRC-protected substream");
        let base = frame.offset as usize;
        let parity_offset = base + envelope.parity_bit.unwrap() / 8;
        let crc_offset = base + envelope.crc_bit.unwrap() / 8;
        let restart_crc_offset = base + location.restart_crc_bit / 8;

        for (offset, expected) in [
            (parity_offset, "parity"),
            (crc_offset, "crc"),
            (restart_crc_offset, "restart"),
        ] {
            let mut damaged = clean.clone();
            damaged[offset] ^= 1;
            let mut validator = TrueHdStreamValidator::new_all_presentations().unwrap();
            validator.push_bytes(&damaged).unwrap();
            let report = validator.finish();
            match expected {
                "parity" => assert!(report.substream_parity_errors > 0 || report.parse_errors > 0),
                "crc" => assert!(report.substream_crc_errors > 0 || report.parse_errors > 0),
                "restart" => assert!(
                    report.restart_header_integrity_errors > 0 || report.parse_errors > 0
                ),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn derives_substream_crc_envelope_from_end_pointer() {
        let mut data = [0u8; 6];
        let protected = crate::truehd_repair::BitRange { start: 0, len: 32 };
        let parity = crate::truehd_repair::substream_parity(&data, protected).unwrap();
        crate::truehd_repair::write_bits(&mut data, 32, 8, u64::from(parity)).unwrap();
        let crc = crate::truehd_repair::substream_crc8(&data, protected).unwrap();
        crate::truehd_repair::write_bits(&mut data, 40, 8, u64::from(crc)).unwrap();

        let mut au = AccessUnit::default();
        au.substream_directory[0].substream_end_ptr = 3;
        au.substream_directory[0].crc_present = true;
        au.substream_segment[0].substream_parity = parity;
        au.substream_segment[0].substream_crc = crc;

        let envelopes = derive_substream_repair_envelopes(&au, &data).unwrap();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].protected_data, protected);
        assert_eq!(envelopes[0].parity_bit, Some(32));
        assert_eq!(envelopes[0].crc_bit, Some(40));
        assert_eq!(envelopes[0].end_bit, 48);
    }

    #[test]
    fn supplies_pre_branch_accumulator_for_branch_restart_repair() {
        let mut au = AccessUnit::default();
        let mut block = Block::default();
        block.restart_header = Some(restart(0x7f));
        au.substream_segment[0].block.push(block);

        let mut pcm = [[0; 16]; 8];
        for (index, sample) in pcm.iter_mut().enumerate() {
            sample[0] = (index + 1) as i32;
        }
        let decoded = DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 8,
            channel_count: 1,
            pcm_data: pcm.to_vec(),
            channel_labels: Vec::new(),
            oamd: Vec::new(),
            is_duplicate: false,
            substream_info_changed: false,
        };

        let mut state = LosslessAuditState::default();
        state.accumulator = 0x1234_5678;
        let (checks, restart_accumulators) = state
            .consume_access_unit_with_accumulators(&au, &decoded, 0, 9, true)
            .unwrap();

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, "not-compared-after-branch");
        assert_eq!(restart_accumulators, vec![(0, 0x1234_5678)],
            "the branch restart check must be rewritten for FFmpeg's pre-branch accumulator");
        assert_eq!(state.accumulator, 8,
            "the new stream's samples must still seed the following lossless check");
    }

    #[test]
    fn lossless_audit_includes_terminator_zero_samples_in_decoded_block_accumulator() {
        // The terminator makes only the first 12 samples valid output, but the
        // decoder accumulated all 16 decoded block samples before reading it.
        let mut first_au = AccessUnit::default();
        let mut first_block = Block::default();
        first_block.restart_header = Some(restart(0));
        let second_block = Block::default();
        first_au.substream_segment[0] = SubstreamSegment {
            block: vec![first_block, second_block],
            ..Default::default()
        };

        let mut pcm = [[0; 16]; 16];
        for (index, sample) in pcm.iter_mut().enumerate() {
            sample[0] = (index + 1) as i32;
        }
        let first_decoded = DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 12,
            channel_count: 1,
            pcm_data: pcm.to_vec(),
            channel_labels: Vec::new(),
            oamd: Vec::new(),
            is_duplicate: false,
            substream_info_changed: false,
        };

        let mut state = LosslessAuditState::default();
        state.consume_access_unit(&first_au, &first_decoded, 0, 10, false).unwrap();

        // The next AU's restart header checks the accumulator from all 16
        // samples, including samples 12..16 excluded from valid output PCM.
        let mut next_au = AccessUnit::default();
        let mut next_block = Block::default();
        next_block.restart_header = Some(restart(0));
        next_au.substream_segment[0].block.push(next_block);
        let next_decoded = DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 8,
            channel_count: 1,
            pcm_data: vec![[0; 16]; 8],
            channel_labels: Vec::new(),
            oamd: Vec::new(),
            is_duplicate: false,
            substream_info_changed: false,
        };

        let checks = state.consume_access_unit(&next_au, &next_decoded, 0, 11, false).unwrap();
        let expected_accumulator = (1u32..=16).fold(0, |acc, value| acc ^ value);
        assert_eq!(checks.len(), 1);
        assert_eq!(
            checks[0].calculated,
            crate::truehd_repair::fold_lossless_accumulator(expected_accumulator)
        );
        assert_eq!(checks[0].calculated, 16);
    }

    #[test]
    fn audits_pcm_accumulator_across_blocks_and_resets_at_restart() {
        let mut au = AccessUnit::default();
        let mut first = Block::default();
        first.restart_header = Some(restart(0));

        let mut second = Block::default();
        second.restart_header = Some(restart(8));
        au.substream_segment[0] = SubstreamSegment {
            block: vec![first, second],
            ..Default::default()
        };

        let mut pcm = [[0; 16]; 16];
        for (index, sample) in pcm.iter_mut().take(8).enumerate() {
            sample[0] = (index + 1) as i32;
        }
        let decoded = DecodedAccessUnit {
            sampling_frequency: 48000,
            sample_length: 16,
            channel_count: 1,
            pcm_data: pcm.to_vec(),
            channel_labels: Vec::new(),
            oamd: Vec::new(),
            is_duplicate: false,
            substream_info_changed: false,
        };

        let mut state = LosslessAuditState::default();
        let checks = state.consume_access_unit(&au, &decoded, 0, 7, false).unwrap();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].status, "passed");
        assert_eq!(checks[1].calculated, 8);
        assert_eq!(checks[1].status, "passed");
        assert_eq!(state.accumulator, 0);
    }
}

