//! Conservative per-clip splitting of mixed TrueHD + AC-3 elementary payloads.
//!
//! This is not playlist reconstruction: it does not trim MPLS intervals or select
//! branch AUs. It only separates CRC-valid AC-3 syncframes from a fully accounted
//! TrueHD AU sequence, failing closed on unknown bytes or parser resynchronisation.

use anyhow::{ensure, Context, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use serde::{Deserialize, Serialize};

use crate::{
    audio_split::{find_ac3_candidates, Ac3Candidate, Ac3StreamScanner, TrueHdRange, TrueHdTimelineFrame},
    frame_duration_90khz_subticks, PesSegment,
};
use truehd::process::{decode::Decoder, parse::Parser};
use truehd::utils::errors::ExtractError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixedClipSplitReport {
    /// Legacy full diagnostic records; empty on the bounded playlist path.
    pub truehd_access_units: Vec<TrueHdRange>,
    /// Compact per-AU timeline metadata retained for playlist construction.
    pub truehd_timeline_frames: Vec<TrueHdTimelineFrame>,
    /// PCM/statistics for only the AUs surrounding the trimmed IN/OUT edges.
    #[serde(skip)]
    pub truehd_pcm_edge_evidence: Vec<TrueHdPcmEdgeEvidence>,
    pub ac3_frames: Vec<Ac3Candidate>,
    pub extractor_errors: usize,
    pub truehd_parse_errors: usize,
    pub truehd_decode_errors: usize,
    pub timestamp_prefix_bytes: usize,
    pub note: String,
}

#[derive(Debug)]
pub struct MixedClipSplit {
    pub truehd_bytes: Vec<u8>,
    pub ac3_bytes: Vec<u8>,
    /// PCM retained only for the four AUs surrounding a PlayItem IN/OUT splice.
    /// In PlayItem-aware splits this is aligned with report.truehd_access_units;
    /// generic per-clip splits leave the vector empty.
    pub truehd_pcm_samples: Vec<Option<Vec<[i32; 16]>>>,
    /// Per-AU internal-clock/parser diagnostics streamed to a temporary JSONL spool.
    pub truehd_diagnostics_spool: Option<tempfile::NamedTempFile>,
    pub report: MixedClipSplitReport,
}


/// Metadata and source-offset map produced while filtering the demux stream.
#[derive(Debug, Clone)]
pub struct MixedClipStreamIndex {
    source_len: usize,
    filtered_len: usize,
    runs: Vec<KeptRun>,
    candidates: Vec<Ac3Candidate>,
}

impl MixedClipStreamIndex {
    pub fn source_len(&self) -> usize { self.source_len }
    pub fn filtered_len(&self) -> usize { self.filtered_len }
}

/// A demux sink that removes only complete, CRC-valid AC-3 frames as bytes arrive.
/// All other bytes are written directly to the filtered TrueHD spool. The scanner
/// retains only its undecided suffix; source payload bytes are never accumulated.
pub struct MixedClipStreamWriter<W: Write> {
    output: W,
    source_output: Option<Box<dyn Write>>,
    scanner: Ac3StreamScanner,
    candidates: Vec<Ac3Candidate>,
    runs: Vec<KeptRun>,
    source_len: usize,
    filtered_len: usize,
}

impl<W: Write> MixedClipStreamWriter<W> {
    pub fn new(output: W) -> Self {
        Self {
            output, source_output: None, scanner: Ac3StreamScanner::new(), candidates: Vec::new(),
            runs: Vec::new(), source_len: 0, filtered_len: 0,
        }
    }

    pub fn with_source_spool(output: W, source_output: impl Write + 'static) -> Self {
        let mut writer = Self::new(output);
        writer.source_output = Some(Box::new(source_output));
        writer
    }

    fn accept_scan(&mut self, scan: crate::audio_split::Ac3StreamScanOutput) -> std::io::Result<()> {
        self.candidates.extend(scan.candidates);
        for (source_offset, bytes) in scan.payload_runs {
            if bytes.is_empty() { continue; }
            let original_start = usize::try_from(source_offset)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "source offset exceeds addressable range"))?;
            let filtered_start = self.filtered_len;
            self.output.write_all(&bytes)?;
            self.filtered_len = self.filtered_len.checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "filtered payload length overflow"))?;
            if let Some(previous) = self.runs.last_mut() {
                if previous.original_start.checked_add(previous.length) == Some(original_start)
                    && previous.filtered_start.checked_add(previous.length) == Some(filtered_start)
                {
                    previous.length = previous.length.checked_add(bytes.len())
                        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "kept-run length overflow"))?;
                    continue;
                }
            }
            self.runs.push(KeptRun { filtered_start, original_start, length: bytes.len() });
        }
        Ok(())
    }

    /// Finish at logical elementary-stream EOF, after all physical M2TS segments.
    pub fn finish(mut self) -> Result<(W, MixedClipStreamIndex)> {
        let final_scan = self.scanner.finish();
        self.accept_scan(final_scan).context("writing final filtered TrueHD suffix")?;
        self.output.flush().context("flushing incremental filtered TrueHD spool")?;
        if let Some(source) = self.source_output.as_mut() {
            source.flush().context("flushing original elementary-stream spool")?;
        }
        drop(self.source_output.take());
        Ok((self.output, MixedClipStreamIndex {
            source_len: self.source_len,
            filtered_len: self.filtered_len,
            runs: self.runs,
            candidates: self.candidates,
        }))
    }
}

impl<W: Write> Write for MixedClipStreamWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(source) = self.source_output.as_mut() { source.write_all(bytes)?; }
        let scan = self.scanner.push_bytes(bytes);
        self.accept_scan(scan)?;
        self.source_len = self.source_len.checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "source payload length overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> { self.output.flush() }
}

#[derive(Debug, Clone, Copy)]
struct KeptRun {
    filtered_start: usize,
    original_start: usize,
    length: usize,
}

fn pes_timing(segments: &[PesSegment], offset: usize) -> (Option<u64>, Option<i64>) {
    // PES ranges are emitted in elementary-stream order. Binary-search the
    // last range whose start is <= offset instead of scanning every PES.
    let index = segments.partition_point(|segment| segment.elementary_start <= offset as u64);
    index.checked_sub(1)
        .and_then(|index| segments.get(index))
        .filter(|segment| (offset as u64) < segment.elementary_end)
        .map(|segment| (segment.pts_90khz, segment.unwrapped_pts_90khz))
        .unwrap_or((None, None))
}

#[derive(Debug, Clone, Default)]
struct FramePtsAssignment {
    pts_90khz_subticks: Option<i64>,
    provenance: Option<String>,
    anchor_pes_index: Option<usize>,
    anchor_elementary_offset: Option<u64>,
    anchor_unwrapped_pts_90khz: Option<i64>,
    anchor_frame_delta: Option<i64>,
}

fn assign_frame_pts(
    offsets: &[usize],
    durations: &[Option<i64>],
    segments: &[PesSegment],
    initial_prefix_bytes: usize,
) -> Result<Vec<FramePtsAssignment>> {
    ensure!(offsets.len() == durations.len(), "frame offset/duration arrays differ in length");
    let mut result = vec![FramePtsAssignment::default(); offsets.len()];
    let mut next_pts: Option<i128> = None;
    let mut active_anchor: Option<(usize, usize, i64, &'static str)> = None;

    for (frame_index, (&offset, &duration)) in offsets.iter().zip(durations).enumerate() {
        let prefix_anchor = (initial_prefix_bytes > 0 && initial_prefix_bytes == offset)
            .then(|| segments.first().map(|segment| (0usize, segment)))
            .flatten()
            .filter(|(_, segment)| segment.elementary_start == 0 && segment.unwrapped_pts_90khz.is_some());
        let exact_index = segments.partition_point(|segment| segment.elementary_start < offset as u64);
        let exact_anchor = segments.get(exact_index)
            .filter(|segment| segment.elementary_start == offset as u64 && segment.unwrapped_pts_90khz.is_some())
            .map(|segment| (exact_index, segment));
        if let Some((pes_index, anchor)) = prefix_anchor.or(exact_anchor) {
            let anchor_pts = anchor.unwrapped_pts_90khz.expect("filtered above");
            next_pts = Some(i128::from(anchor_pts) * i128::from(crate::PTS_SUBTICKS_PER_TICK));
            active_anchor = Some((frame_index, pes_index, anchor_pts,
                if prefix_anchor.is_some() { "initial_timestamp_prefix" } else { "pes_payload_start" }));
        }

        if let Some(value) = next_pts {
            result[frame_index].pts_90khz_subticks = Some(i64::try_from(value)
                .map_err(|_| anyhow::anyhow!("frame PTS exceeds signed 64-bit sub-tick range"))?);
            if let Some((anchor_frame, pes_index, anchor_pts, kind)) = active_anchor {
                result[frame_index].provenance = Some(if frame_index == anchor_frame {
                    kind.to_string()
                } else {
                    "forward_propagated_from_anchor".to_string()
                });
                result[frame_index].anchor_pes_index = Some(pes_index);
                result[frame_index].anchor_elementary_offset = Some(segments[pes_index].elementary_start);
                result[frame_index].anchor_unwrapped_pts_90khz = Some(anchor_pts);
                result[frame_index].anchor_frame_delta = Some(frame_index as i64 - anchor_frame as i64);
            }
        }
        next_pts = match (next_pts, duration) {
            (Some(value), Some(duration)) => Some(value + i128::from(duration)),
            _ => None,
        };
        if duration.is_none() { active_anchor = None; }
    }

    // If the first usable anchor occurs after the first AU, back-propagate only
    // across a contiguous run with known decoded durations and retain its provenance.
    if let Some(first_anchor) = result.iter().position(|assignment| assignment.pts_90khz_subticks.is_some()) {
        let anchor_meta = result[first_anchor].clone();
        for index in (0..first_anchor).rev() {
            let Some(next_pts) = result[index + 1].pts_90khz_subticks else { break };
            let Some(duration) = durations[index] else { break };
            let previous = i128::from(next_pts) - i128::from(duration);
            result[index].pts_90khz_subticks = Some(i64::try_from(previous)
                .map_err(|_| anyhow::anyhow!("back-propagated frame PTS exceeds signed 64-bit sub-tick range"))?);
            result[index].provenance = Some("back_propagated_from_anchor".into());
            result[index].anchor_pes_index = anchor_meta.anchor_pes_index;
            result[index].anchor_elementary_offset = anchor_meta.anchor_elementary_offset;
            result[index].anchor_unwrapped_pts_90khz = anchor_meta.anchor_unwrapped_pts_90khz;
            result[index].anchor_frame_delta = Some(index as i64 - first_anchor as i64
                + anchor_meta.anchor_frame_delta.unwrap_or(0));
        }
    }
    Ok(result)
}

fn pcm_local_stats(samples: &[[i32; 16]], channels: usize) -> (Option<i64>, Option<u64>, usize) {
    let mut peak = 0i64;
    let mut sum_squares = 0u64;
    let mut count = 0usize;
    for pair in samples.windows(2) {
        for channel in 0..channels.min(16) {
            let delta = i64::from(pair[1][channel]) - i64::from(pair[0][channel]);
            peak = peak.max(delta.saturating_abs());
            let square = (delta as i128 * delta as i128).min(i128::from(u64::MAX)) as u64;
            sum_squares = sum_squares.saturating_add(square);
            count += 1;
        }
    }
    if count == 0 { (None, None, 0) } else { (Some(peak), Some(sum_squares), count) }
}

/// Return only decoded PCM samples, excluding the decoder buffer's unused capacity.
fn valid_pcm_samples(pcm_data: &[[i32; 16]], sample_length: usize) -> Result<&[[i32; 16]]> {
    ensure!(
        sample_length <= pcm_data.len(),
        "decoded sample_length {} exceeds PCM buffer capacity {}",
        sample_length,
        pcm_data.len()
    );
    Ok(&pcm_data[..sample_length])
}

fn append_kept<W: Write>(
    source: &[u8],
    start: usize,
    end: usize,
    filtered: &mut W,
    filtered_len: &mut usize,
    runs: &mut Vec<KeptRun>,
) -> Result<()> {
    if start >= end {
        return Ok(());
    }
    let filtered_start = *filtered_len;
    filtered.write_all(&source[start..end])
        .context("writing filtered TrueHD payload spool")?;
    *filtered_len = (*filtered_len).checked_add(end - start)
        .context("filtered TrueHD payload length overflow")?;
    runs.push(KeptRun {
        filtered_start,
        original_start: start,
        length: end - start,
    });
    Ok(())
}

fn spool_pcm_samples(file: &mut std::fs::File, samples: &[[i32; 16]]) -> Result<(u64, usize)> {
    let offset = file.seek(SeekFrom::End(0)).context("seeking pending PCM spool")?;
    for sample in samples {
        for value in sample {
            file.write_all(&value.to_le_bytes()).context("writing pending PCM spool")?;
        }
    }
    Ok((offset, samples.len()))
}

fn load_pcm_samples(file: &mut std::fs::File, offset: u64, sample_count: usize) -> Result<Vec<[i32; 16]>> {
    file.seek(SeekFrom::Start(offset)).context("seeking pending PCM spool for readback")?;
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let mut sample = [0i32; 16];
        for value in &mut sample {
            let mut bytes = [0u8; 4];
            file.read_exact(&mut bytes).context("reading pending PCM spool")?;
            *value = i32::from_le_bytes(bytes);
        }
        samples.push(sample);
    }
    Ok(samples)
}

fn original_offset(runs: &[KeptRun], filtered_offset: usize) -> Option<usize> {
    // Kept runs are appended in filtered-stream order.
    let index = runs.partition_point(|run| run.filtered_start <= filtered_offset);
    index.checked_sub(1)
        .and_then(|index| runs.get(index))
        .filter(|run| filtered_offset < run.filtered_start + run.length)
        .map(|run| run.original_start + filtered_offset - run.filtered_start)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdPcmEdgeEvidence {
    pub frame_index: usize, pub source_offset: u64,
    pub sample_rate_hz: Option<u32>, pub channel_count: Option<usize>,
    pub first_sample: Option<[i32; 16]>, pub last_sample: Option<[i32; 16]>,
    pub head_local_peak_abs_delta: Option<i64>, pub head_local_sum_squares: Option<u64>,
    pub head_local_delta_count: usize, pub tail_local_peak_abs_delta: Option<i64>,
    pub tail_local_sum_squares: Option<u64>, pub tail_local_delta_count: usize,
    pub pcm_samples: Option<Vec<[i32; 16]>>,
}
#[derive(Debug, Clone, Default)]
struct TrueHdPcmEdgeMetadata {
    sample_rate_hz: Option<u32>, channel_count: Option<usize>,
    first_sample: Option<[i32; 16]>, last_sample: Option<[i32; 16]>,
    head_local_peak_abs_delta: Option<i64>, head_local_sum_squares: Option<u64>,
    head_local_delta_count: usize, tail_local_peak_abs_delta: Option<i64>,
    tail_local_sum_squares: Option<u64>, tail_local_delta_count: usize,
}
#[derive(Debug, Clone)]
struct CapturedPcmAu {
    frame_index: usize, source_offset: u64,
    metadata: TrueHdPcmEdgeMetadata, samples: Option<Vec<[i32; 16]>>,
}
#[derive(Debug)]
struct PcmBoundaryCapture {
    in_pts_subticks: i128, out_pts_subticks: i128,
    first_two: Vec<CapturedPcmAu>, start: Option<CapturedPcmAu>,
    start_next: Option<CapturedPcmAu>, end_previous: Option<CapturedPcmAu>,
    end_last: Option<CapturedPcmAu>,
}
impl PcmBoundaryCapture {
    fn new(in_time_45khz: u64, out_time_45khz: u64) -> Self {
        Self {
            in_pts_subticks: i128::from(in_time_45khz) * 2 * i128::from(crate::PTS_SUBTICKS_PER_TICK),
            out_pts_subticks: i128::from(out_time_45khz) * 2 * i128::from(crate::PTS_SUBTICKS_PER_TICK),
            first_two: Vec::with_capacity(2), start: None, start_next: None,
            end_previous: None, end_last: None,
        }
    }
    fn observe(&mut self, frame_index: usize, source_offset: usize, pts: i64,
        metadata: TrueHdPcmEdgeMetadata, samples: Option<Vec<[i32; 16]>>) {
        let entry = CapturedPcmAu { frame_index, source_offset: source_offset as u64, metadata, samples };
        if self.first_two.len() < 2 { self.first_two.push(entry.clone()); }
        let pts = i128::from(pts);
        if pts <= self.in_pts_subticks {
            self.start = Some(entry.clone()); self.start_next = None;
        } else if self.start.as_ref().is_some_and(|start|
            frame_index == start.frame_index + 1) && self.start_next.is_none() {
            self.start_next = Some(entry.clone());
        }
        if pts <= self.out_pts_subticks {
            self.end_previous = self.end_last.take(); self.end_last = Some(entry);
        }
    }
    fn finish(self) -> Vec<TrueHdPcmEdgeEvidence> {
        let start = self.start.or_else(|| self.first_two.first().cloned());
        let end = self.end_last.or_else(|| self.first_two.first().cloned());
        let (Some(start), Some(end)) = (start, end) else { return Vec::new() };
        let start_index = start.frame_index; let end_index = end.frame_index;
        let mut selected = vec![start];
        if start_index < end_index {
            if let Some(next) = self.start_next.filter(|e| e.frame_index == start_index + 1 && e.frame_index <= end_index) {
                selected.push(next);
            } else if let Some(next) = self.first_two.iter().find(|e| e.frame_index == start_index + 1).cloned() {
                selected.push(next);
            }
        }
        if end_index > start_index {
            if let Some(previous) = self.end_previous.filter(|e| e.frame_index + 1 == end_index && e.frame_index >= start_index) {
                selected.push(previous);
            }
        }
        selected.push(end);
        selected.sort_by_key(|e| e.frame_index); selected.dedup_by_key(|e| e.frame_index);
        selected.into_iter().map(|e| TrueHdPcmEdgeEvidence {
            frame_index: e.frame_index, source_offset: e.source_offset,
            sample_rate_hz: e.metadata.sample_rate_hz, channel_count: e.metadata.channel_count,
            first_sample: e.metadata.first_sample, last_sample: e.metadata.last_sample,
            head_local_peak_abs_delta: e.metadata.head_local_peak_abs_delta,
            head_local_sum_squares: e.metadata.head_local_sum_squares,
            head_local_delta_count: e.metadata.head_local_delta_count,
            tail_local_peak_abs_delta: e.metadata.tail_local_peak_abs_delta,
            tail_local_sum_squares: e.metadata.tail_local_sum_squares,
            tail_local_delta_count: e.metadata.tail_local_delta_count, pcm_samples: e.samples,
        }).collect()
    }
}

/// Split one already-demultiplexed PID payload into per-clip TrueHD and AC-3 streams.
///
/// Only complete AC-3 frames passing both CRC regions are removed. The remaining
/// payload must be a contiguous sequence of extractor-validated TrueHD AUs, apart
/// from an optional 16-byte SMPTE timestamp prefix. PES PTS is attached to the AU
/// start / AC-3 frame only as containing-PES provenance, not as an exact AU timestamp.
///
/// This function intentionally does not make a corrected playlist track: it does not
/// trim PlayItem IN/OUT points, apply seamless-branch selection, or repair restart
/// headers/lossless checks. Callers must not concatenate its per-clip outputs.
pub fn split_mixed_clip(data: &[u8], pes_segments: &[PesSegment]) -> Result<MixedClipSplit> {
    split_mixed_clip_internal(data, pes_segments, None, true, true, false, None)
}

/// Split a PlayItem payload and retain full PCM only for the two AUs at each
/// trimmed IN/OUT edge. The capture uses the same PTS anchoring and trimming
/// rules as playlist timeline construction.
pub fn split_mixed_clip_for_playitem(
    data: &[u8],
    pes_segments: &[PesSegment],
    in_time_45khz: u64,
    out_time_45khz: u64,
) -> Result<MixedClipSplit> {
    ensure!(out_time_45khz > in_time_45khz, "PlayItem OUT must be after IN");
    split_mixed_clip_internal(data, pes_segments, Some((in_time_45khz, out_time_45khz)), true, true, false, None)
}

/// PlayItem split variant for production. Compressed payload bytes remain in
/// the source spool and are addressed by source offsets; only metadata and edge
/// PCM evidence are retained in memory.
pub fn split_mixed_clip_for_playitem_bounded(data: &[u8], pes_segments: &[PesSegment], in_time_45khz: u64, out_time_45khz: u64) -> Result<MixedClipSplit> {
    ensure!(out_time_45khz > in_time_45khz, "PlayItem OUT must be after IN");
    split_mixed_clip_internal(data, pes_segments, Some((in_time_45khz, out_time_45khz)), false, false, false, None)
}


/// Stream heavy per-AU parser/restart diagnostics to a temporary JSONL file.
pub fn split_mixed_clip_for_playitem_diagnostics(data: &[u8], pes_segments: &[PesSegment], in_time_45khz: u64, out_time_45khz: u64) -> Result<MixedClipSplit> {
    ensure!(out_time_45khz > in_time_45khz, "PlayItem OUT must be after IN");
    split_mixed_clip_internal(data, pes_segments, Some((in_time_45khz, out_time_45khz)), false, false, true, None)
}

/// Bounded playlist split using the already-filtered spool produced during demux.
pub fn split_mixed_clip_for_playitem_bounded_stream<R: Read + Seek>(
    filtered_file: R, pes_segments: &[PesSegment], in_time_45khz: u64, out_time_45khz: u64,
    index: MixedClipStreamIndex,
) -> Result<MixedClipSplit> {
    ensure!(out_time_45khz > in_time_45khz, "PlayItem OUT must be after IN");
    split_mixed_clip_from_filtered(filtered_file, index, pes_segments, Some((in_time_45khz, out_time_45khz)), false, false, false)
}

/// Diagnostic split using the already-filtered spool produced during demux.
pub fn split_mixed_clip_for_playitem_diagnostics_stream<R: Read + Seek>(
    filtered_file: R, pes_segments: &[PesSegment], in_time_45khz: u64, out_time_45khz: u64,
    index: MixedClipStreamIndex,
) -> Result<MixedClipSplit> {
    ensure!(out_time_45khz > in_time_45khz, "PlayItem OUT must be after IN");
    split_mixed_clip_from_filtered(filtered_file, index, pes_segments, Some((in_time_45khz, out_time_45khz)), false, false, true)
}

fn split_mixed_clip_internal(
    data: &[u8],
    pes_segments: &[PesSegment],
    pcm_window: Option<(u64, u64)>,
    retain_payload_bytes: bool,
    retain_access_unit_metadata: bool,
    stream_diagnostics: bool,
    precomputed_candidates: Option<Vec<Ac3Candidate>>,
) -> Result<MixedClipSplit> {
    use truehd::process::extract::Extractor;

    // Scan the source once, then partition candidate ownership. CRC-valid
    // frames become the retained AC-3 index; only invalid candidates remain for
    // the final unclassified-byte check. The scanner emits source order.
    let candidates = precomputed_candidates.unwrap_or_else(|| find_ac3_candidates(data, &[]));
    let scanned_ac3_candidate_count = candidates.len();
    let (valid_ac3, unresolved_candidates): (Vec<Ac3Candidate>, Vec<Ac3Candidate>) =
        candidates.into_iter().partition(Ac3Candidate::crc_valid);
    let valid_ac3_candidate_count = valid_ac3.len();

    let mut filtered_file = tempfile::tempfile().context("creating filtered TrueHD payload spool")?;
    let mut filtered_len = 0usize;
    let mut runs = Vec::new();
    let mut ac3_bytes = Vec::new();
    let mut ac3_frames = valid_ac3;
    let mut source_cursor = 0usize;

    for candidate in &mut ac3_frames {
        let end = candidate
            .offset
            .checked_add(candidate.header.frame_size_bytes)
            .context("AC-3 frame end overflow")?;
        ensure!(candidate.offset >= source_cursor, "overlapping AC-3 candidates");
        ensure!(end <= data.len(), "AC-3 candidate exceeds source payload");
        append_kept(data, source_cursor, candidate.offset, &mut filtered_file, &mut filtered_len, &mut runs)?;
        let (pts, unwrapped) = pes_timing(pes_segments, candidate.offset);
        candidate.containing_pes_pts_90khz = pts;
        candidate.containing_pes_unwrapped_pts_90khz = unwrapped;
        if retain_payload_bytes { ac3_bytes.extend_from_slice(&data[candidate.offset..end]); }
        source_cursor = end;
    }
    append_kept(data, source_cursor, data.len(), &mut filtered_file, &mut filtered_len, &mut runs)?;

    filtered_file.flush().context("flushing filtered TrueHD payload spool")?;
    let timestamp_prefix_bytes = if filtered_len >= 16 {
        filtered_file.seek(SeekFrom::Start(0)).context("rewinding filtered TrueHD payload spool")?;
        let mut prefix = [0u8; 16];
        filtered_file.read_exact(&mut prefix).context("reading filtered TrueHD timestamp prefix")?;
        if prefix[0] == 0x01 && prefix[1] == 0x10 && prefix[14] == 0x80 && prefix[15] == 0 { 16 } else { 0 }
    } else { 0 };
    filtered_file.seek(SeekFrom::Start(0)).context("rewinding filtered TrueHD payload spool for extraction")?;

    // Extract, parse and decode in one pass. Previously inspect_truehd()
    // traversed and decoded the whole filtered stream, then a second Extractor
    // pass repeated the AU framing work. Keeping the same Parser/Decoder state
    // here preserves the diagnostic checks while avoiding that duplicate pass.
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();
    // Feed fixed-size chunks; the extractor retains only a partial AU and sync-search tail.
    let mut truehd_bytes = Vec::new();
    let mut truehd_access_units = Vec::new();
    let mut truehd_timeline_frames = Vec::new();
    let mut truehd_diagnostics_spool = if stream_diagnostics {
        Some(tempfile::NamedTempFile::new().context("creating TrueHD diagnostics spool")?)
    } else { None };
    let mut pcm_capture = pcm_window.map(|(in_time, out_time)|
        PcmBoundaryCapture::new(in_time, out_time));
    // PCM preceding the first usable PTS anchor is needed for backward
    // propagation, but may span a long prefix. Keep those samples on disk and
    // retain only offsets/lengths in RAM until the anchor is found.
    let mut pending_pcm_file = tempfile::tempfile().context("creating pending PCM spool")?;
    let mut pending_pcm_aus: Vec<(usize, usize, Option<i64>, Option<(u64, usize)>, TrueHdPcmEdgeMetadata)> = Vec::new();
    let mut first_pts_anchor_seen = false;
    let mut next_pts_subticks: Option<i128> = None;
    let mut extractor_errors = 0usize;
    let mut truehd_parse_errors = 0usize;
    let mut truehd_decode_errors = 0usize;
    let mut sample_cursor = 0u64;
    let mut expected_filtered_offset = timestamp_prefix_bytes;
    // When the demuxed clip starts in the middle of a PES, the first bytes
    // before the first PES payload range are unanchored. They may also begin
    // in the middle of a TrueHD AU, which cannot be reconstructed. Permit the
    // extractor to resynchronise only within that leading prefix; gaps after
    // the first complete AU remain a hard error.
    let leading_unanchored_end = pes_segments.first()
        .filter(|segment| segment.elementary_start > 0)
        .map(|segment| segment.elementary_start as usize)
        .unwrap_or(0);

    let mut filtered_reader = filtered_file;
    let mut filtered_read = 0usize;
    let mut input_buffer = [0u8; 64 * 1024];
    loop {
        let count = filtered_reader.read(&mut input_buffer).context("reading filtered TrueHD payload spool")?;
        if count == 0 { break; }
        filtered_read = filtered_read.checked_add(count).context("filtered TrueHD input byte count overflow")?;
        extractor.push_bytes(&input_buffer[..count]);
        loop {
            let frame = match extractor.next() {
                Some(Ok(frame)) => frame,
                Some(Err(ExtractError::InsufficientData)) => {
                    if filtered_read == filtered_len { extractor_errors += 1; }
                    break;
                }
                Some(Err(_)) => { extractor_errors += 1; continue; }
                None => break,
            };
        let filtered_start = frame.offset as usize;
        let filtered_end = filtered_start
            .checked_add(frame.data.len())
            .context("TrueHD AU end overflow")?;
        ensure!(filtered_end <= filtered_len, "TrueHD AU exceeds filtered payload");
        let source_start = original_offset(&runs, filtered_start)
            .context("cannot map TrueHD AU start back to source payload")?;
        if truehd_timeline_frames.is_empty() && filtered_start > expected_filtered_offset {
            ensure!(leading_unanchored_end > 0,
                "unclassified bytes before the first TrueHD AU are outside a leading unanchored PES prefix");
            expected_filtered_offset = filtered_start;
        }
        ensure!(
            filtered_start == expected_filtered_offset,
            "unclassified bytes between TrueHD AUs at filtered offset {expected_filtered_offset}"
        );

        let source_last = original_offset(&runs, filtered_end - 1)
            .context("cannot map TrueHD AU end back to source payload")?;
        ensure!(
            source_last + 1 - source_start == frame.data.len(),
            "an AC-3 frame was removed from inside a TrueHD AU; refusing to split"
        );

        let (pts, unwrapped_pts) = pes_timing(pes_segments, source_start);
        let mut input_timing_16 = frame.data.get(2..4)
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
        let mut restart_output_timings = Vec::new();
        let mut parser_branch_advance_samples = None;
        let mut parser_branch_valid = None;
        let mut parser_branch_failed_conditions = Vec::new();
        let mut decoded_samples = None;
        let mut sample_rate_hz = None;
        let mut presentation_sample_start = None;
        let mut pcm_first_sample = None;
        let mut pcm_last_sample = None;
        let mut pcm_head_local_peak_abs_delta = None;
        let mut pcm_head_local_sum_squares = None;
        let mut pcm_head_local_delta_count = 0usize;
        let mut pcm_tail_local_peak_abs_delta = None;
        let mut pcm_tail_local_sum_squares = None;
        let mut pcm_tail_local_delta_count = 0usize;
        let mut pcm_channel_count = None;
        let mut pcm_samples = None;
        match parser.parse_recovering(&frame) {
            Some(au) => {
                input_timing_16 = Some(au.input_timing);
                if let Some(branch) = parser.branches().last().filter(|branch| branch.byte_offset == frame.offset) {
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
                for (presentation_index, segment) in au.substream_segment.iter().enumerate() {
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
                match decoder.decode_presentation(&au, 0) {
                Ok(decoded) => {
                    decoded_samples = Some(decoded.sample_length);
                    sample_rate_hz = Some(decoded.sampling_frequency);
                    presentation_sample_start = Some(sample_cursor);
                    pcm_channel_count = Some(decoded.channel_count);
                    const PCM_EDGE_SAMPLES: usize = 16;
                    // The decoder's PCM array is a fixed-capacity buffer. Only
                    // sample_length entries contain decoded audio; the remainder
                    // is padding and must not be used for edge diagnostics.
                    let valid_pcm = valid_pcm_samples(&decoded.pcm_data, decoded.sample_length)?;
                    if pcm_capture.is_some() {
                        pcm_samples = Some(valid_pcm.to_vec());
                    }
                    pcm_first_sample = valid_pcm.first().copied();
                    pcm_last_sample = valid_pcm.last().copied();
                    let head_end = valid_pcm.len().min(PCM_EDGE_SAMPLES);
                    let tail_start = valid_pcm.len().saturating_sub(PCM_EDGE_SAMPLES);
                    (pcm_head_local_peak_abs_delta, pcm_head_local_sum_squares, pcm_head_local_delta_count) =
                        pcm_local_stats(&valid_pcm[..head_end], decoded.channel_count);
                    (pcm_tail_local_peak_abs_delta, pcm_tail_local_sum_squares, pcm_tail_local_delta_count) =
                        pcm_local_stats(&valid_pcm[tail_start..], decoded.channel_count);
                    sample_cursor = sample_cursor.saturating_add(decoded.sample_length as u64);
                }
                Err(_) => truehd_decode_errors += 1,
                }
            }
            None => {
                truehd_parse_errors += 1;
                decoder.reset_for_next_major_sync();
            }
        }
        let duration = match (decoded_samples, sample_rate_hz) {
            (Some(samples), Some(rate)) =>
                Some(frame_duration_90khz_subticks(samples as u32, rate)?),
            _ => None,
        };
        if let Some(capture) = pcm_capture.as_mut() {
            let prefix_anchor = (timestamp_prefix_bytes > 0 && timestamp_prefix_bytes == source_start)
                .then(|| pes_segments.first().map(|segment| (0usize, segment)))
                .flatten()
                .filter(|(_, segment)| segment.elementary_start == 0 && segment.unwrapped_pts_90khz.is_some());
            let exact_index = pes_segments.partition_point(|segment| segment.elementary_start < source_start as u64);
            let exact_anchor = pes_segments.get(exact_index)
                .filter(|segment| segment.elementary_start == source_start as u64 && segment.unwrapped_pts_90khz.is_some())
                .map(|segment| (exact_index, segment));
            if let Some((_, anchor)) = prefix_anchor.or(exact_anchor) {
                let anchor_pts = anchor.unwrapped_pts_90khz.expect("filtered above");
                next_pts_subticks = Some(i128::from(anchor_pts) * i128::from(crate::PTS_SUBTICKS_PER_TICK));
            }
            let frame_pts = next_pts_subticks.map(|value| i64::try_from(value)
                .map_err(|_| anyhow::anyhow!("PCM diagnostic frame PTS exceeds signed 64-bit range")))
                .transpose()?;
            let frame_index = truehd_timeline_frames.len();
            if let Some(pts) = frame_pts {
                if !first_pts_anchor_seen {
                    let mut back_pts = i128::from(pts);
                    let mut backfilled = Vec::new();
                    for (pending_index, pending_source_offset, pending_duration, pending_pcm_ref, pending_metadata) in pending_pcm_aus.drain(..).rev() {
                        let Some(pending_duration) = pending_duration else { break };
                        back_pts -= i128::from(pending_duration);
                        let pending_pts = i64::try_from(back_pts)
                            .map_err(|_| anyhow::anyhow!("back-propagated PCM diagnostic PTS exceeds signed 64-bit range"))?;
                        backfilled.push((pending_index, pending_source_offset, pending_pts, pending_pcm_ref, pending_metadata));
                    }
                    for (pending_index, pending_source_offset, pending_pts, pending_pcm_ref, pending_metadata) in backfilled.into_iter().rev() {
                        let pending_samples = pending_pcm_ref
                            .map(|(offset, count)| load_pcm_samples(&mut pending_pcm_file, offset, count))
                            .transpose()?;
                        capture.observe(pending_index, pending_source_offset, pending_pts, pending_metadata, pending_samples);
                    }
                    first_pts_anchor_seen = true;
                }
                capture.observe(frame_index, source_start, pts, TrueHdPcmEdgeMetadata {
                    sample_rate_hz, channel_count: pcm_channel_count, first_sample: pcm_first_sample,
                    last_sample: pcm_last_sample, head_local_peak_abs_delta: pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: pcm_head_local_sum_squares, head_local_delta_count: pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: pcm_tail_local_peak_abs_delta, tail_local_sum_squares: pcm_tail_local_sum_squares,
                    tail_local_delta_count: pcm_tail_local_delta_count,
                }, pcm_samples.take());
            } else if !first_pts_anchor_seen {
                let pending_pcm_ref = pcm_samples.take()
                    .map(|samples| spool_pcm_samples(&mut pending_pcm_file, &samples))
                    .transpose()?;
                pending_pcm_aus.push((frame_index, source_start, duration, pending_pcm_ref, TrueHdPcmEdgeMetadata {
                    sample_rate_hz, channel_count: pcm_channel_count, first_sample: pcm_first_sample,
                    last_sample: pcm_last_sample, head_local_peak_abs_delta: pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: pcm_head_local_sum_squares, head_local_delta_count: pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: pcm_tail_local_peak_abs_delta, tail_local_sum_squares: pcm_tail_local_sum_squares,
                    tail_local_delta_count: pcm_tail_local_delta_count,
                }));
            }
            next_pts_subticks = match (next_pts_subticks, duration) {
                (Some(value), Some(duration)) => Some(value + i128::from(duration)),
                _ => None,
            };
        }
        let range = TrueHdRange {
            offset: source_start, length: frame.data.len(), major_sync: frame.is_major_sync(),
            input_timing_16, restart_output_timings, parser_branch_advance_samples,
            parser_branch_valid, parser_branch_failed_conditions,
            containing_pes_pts_90khz: pts, containing_pes_unwrapped_pts_90khz: unwrapped_pts,
            decoded_samples, sample_rate_hz, presentation_sample_start,
            pts_90khz_subticks: None, duration_90khz_subticks: duration,
            pts_provenance: None, pts_anchor_pes_index: None, pts_anchor_elementary_offset: None,
            pts_anchor_unwrapped_90khz: None, pts_anchor_frame_delta: None,
            pcm_first_sample, pcm_last_sample, pcm_head_local_peak_abs_delta,
            pcm_head_local_sum_squares, pcm_head_local_delta_count, pcm_tail_local_peak_abs_delta,
            pcm_tail_local_sum_squares, pcm_tail_local_delta_count, pcm_channel_count,
        };
        truehd_timeline_frames.push(TrueHdTimelineFrame {
            offset: source_start, length: frame.data.len(), major_sync: range.major_sync,
            containing_pes_pts_90khz: pts, containing_pes_unwrapped_pts_90khz: unwrapped_pts,
            pts_90khz_subticks: None, duration_90khz_subticks: duration,
            pts_provenance: None, pts_anchor_pes_index: None, pts_anchor_elementary_offset: None,
            pts_anchor_unwrapped_90khz: None, pts_anchor_frame_delta: None,
        });
        if retain_access_unit_metadata { truehd_access_units.push(range.clone()); }
        if let Some(spool) = truehd_diagnostics_spool.as_mut() {
            serde_json::to_writer(spool.as_file_mut(), &range).context("serializing TrueHD AU diagnostics to spool")?;
            spool.as_file_mut().write_all(b"\n").context("terminating TrueHD AU diagnostics spool record")?;
        }
        if retain_payload_bytes { truehd_bytes.extend_from_slice(&frame.data); }
        expected_filtered_offset = filtered_end;
        }
    }

    ensure!(!truehd_timeline_frames.is_empty(), "no TrueHD access units were extracted");
    if expected_filtered_offset != filtered_len {
        let trailing_bytes = filtered_len.saturating_sub(expected_filtered_offset);
        let preview_len = trailing_bytes.min(32);
        let mut tail_preview = [0u8; 32];
        filtered_reader.seek(SeekFrom::Start(expected_filtered_offset as u64))
            .context("seeking to unclassified TrueHD tail for diagnostics")?;
        filtered_reader.read_exact(&mut tail_preview[..preview_len])
            .context("reading unclassified TrueHD tail preview")?;
        let tail_preview_hex = tail_preview[..preview_len].iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let trailing_source_start = original_offset(&runs, expected_filtered_offset);
        let last_au = truehd_timeline_frames.last()
            .map(|frame| format!("offset {} length {}", frame.offset, frame.length))
            .unwrap_or_else(|| "none".to_string());
        anyhow::bail!(
            "{trailing_bytes} trailing/unclassified bytes remain after the final TrueHD AU; \
             source payload {} bytes, filtered payload {} bytes, accounted through filtered offset {}; \
             last TrueHD AU {last_au}; trailing source offset {:?}; \
             CRC-valid AC-3 frames removed {}, AC-3 candidates scanned {}; \
             first {} trailing bytes (hex): {}",
            data.len(), filtered_len, expected_filtered_offset, trailing_source_start,
            valid_ac3_candidate_count, scanned_ac3_candidate_count, preview_len, tail_preview_hex
        );
    }

    let truehd_offsets: Vec<usize> = truehd_timeline_frames.iter().map(|frame| frame.offset).collect();
    let truehd_durations: Vec<Option<i64>> = truehd_timeline_frames.iter().map(|frame| frame.duration_90khz_subticks).collect();
    let truehd_pts = assign_frame_pts(&truehd_offsets, &truehd_durations, pes_segments, timestamp_prefix_bytes)?;
    for (index, assignment) in truehd_pts.into_iter().enumerate() {
        let frame = &mut truehd_timeline_frames[index];
        frame.pts_90khz_subticks = assignment.pts_90khz_subticks;
        frame.pts_provenance = assignment.provenance.clone();
        frame.pts_anchor_pes_index = assignment.anchor_pes_index;
        frame.pts_anchor_elementary_offset = assignment.anchor_elementary_offset;
        frame.pts_anchor_unwrapped_90khz = assignment.anchor_unwrapped_pts_90khz;
        frame.pts_anchor_frame_delta = assignment.anchor_frame_delta;
        if let Some(full) = truehd_access_units.get_mut(index) {
            full.pts_90khz_subticks = assignment.pts_90khz_subticks;
            full.pts_provenance = assignment.provenance;
            full.pts_anchor_pes_index = assignment.anchor_pes_index;
            full.pts_anchor_elementary_offset = assignment.anchor_elementary_offset;
            full.pts_anchor_unwrapped_90khz = assignment.anchor_unwrapped_pts_90khz;
            full.pts_anchor_frame_delta = assignment.anchor_frame_delta;
        }
    }

    for frame in &mut ac3_frames {
        frame.duration_90khz_subticks = Some(frame_duration_90khz_subticks(
            u32::from(frame.header.samples_per_frame),
            frame.header.sample_rate_hz,
        )?);
    }
    let ac3_offsets: Vec<usize> = ac3_frames.iter().map(|frame| frame.offset).collect();
    let ac3_durations: Vec<Option<i64>> = ac3_frames.iter()
        .map(|frame| frame.duration_90khz_subticks).collect();
    let ac3_pts = assign_frame_pts(&ac3_offsets, &ac3_durations, pes_segments, 0)?;
    for (frame, assignment) in ac3_frames.iter_mut().zip(ac3_pts) {
        frame.pts_90khz_subticks = assignment.pts_90khz_subticks;
    }

    // Only CRC-invalid candidates remain to be classified. Compare them with
    // the already ordered TrueHD AU records directly; avoid materialising a
    // second (start, end) index and a set of valid AC-3 offsets.
    let unresolved = unresolved_candidates.into_iter().filter(|candidate| {
        let candidate_end = candidate.offset.saturating_add(candidate.header.frame_size_bytes);
        let range_index = truehd_timeline_frames.partition_point(|au|
            au.offset.saturating_add(au.length) <= candidate.offset);
        !truehd_timeline_frames.get(range_index).is_some_and(|au|
            candidate.offset < au.offset.saturating_add(au.length) && candidate_end > au.offset)
    }).count();
    ensure!(
        unresolved == 0,
        "{unresolved} unclassified AC-3-like candidates remain outside the TrueHD AUs"
    );

    let truehd_pcm_edge_evidence = pcm_capture.map(PcmBoundaryCapture::finish).unwrap_or_default();
    let mut truehd_pcm_samples = if retain_access_unit_metadata && pcm_window.is_some() { vec![None; truehd_timeline_frames.len()] } else { Vec::new() };
    if retain_access_unit_metadata && pcm_window.is_some() {
        for edge in &truehd_pcm_edge_evidence {
            if let Some(slot) = truehd_pcm_samples.get_mut(edge.frame_index) { *slot = edge.pcm_samples.clone(); }
        }
    }
    if let Some(spool) = truehd_diagnostics_spool.as_mut() {
        spool.as_file_mut().flush().context("flushing TrueHD diagnostics spool")?;
    }
    Ok(MixedClipSplit {
        truehd_bytes, ac3_bytes, truehd_pcm_samples, truehd_diagnostics_spool,
        report: MixedClipSplitReport {
            truehd_access_units, truehd_timeline_frames, truehd_pcm_edge_evidence,
            ac3_frames,
            extractor_errors,
            truehd_parse_errors,
            truehd_decode_errors,
            timestamp_prefix_bytes,
            note: "per-clip separation only; PTS is anchored only when a frame starts exactly at a PES payload boundary (or the recognized initial TrueHD timestamp prefix), then propagated forward/backward by exact frame duration; conflicting anchors are rejected by the timeline builder; not MPLS-trimmed or branch-corrected".to_string(),
        },
    })
}


/// Consume a filtered TrueHD spool and its source-offset map. AU extraction and
/// decoding are still chunk-fed by the existing extractor loop; importantly, the
/// source ES and AC-3 frames are no longer retained or memory-mapped here.
fn split_mixed_clip_from_filtered<R: Read + Seek>(
    mut filtered_file: R,
    index: MixedClipStreamIndex,
    pes_segments: &[PesSegment],
    pcm_window: Option<(u64, u64)>,
    retain_payload_bytes: bool,
    retain_access_unit_metadata: bool,
    stream_diagnostics: bool,
) -> Result<MixedClipSplit> {
    use truehd::process::extract::Extractor;
    let source_len = index.source_len;
    let filtered_len = index.filtered_len;
    let runs = index.runs;
    let scanned_ac3_candidate_count = index.candidates.len();
    let (valid_ac3, unresolved_candidates): (Vec<Ac3Candidate>, Vec<Ac3Candidate>) =
        index.candidates.into_iter().partition(Ac3Candidate::crc_valid);
    let valid_ac3_candidate_count = valid_ac3.len();
    let mut ac3_frames = valid_ac3;
    let mut ac3_bytes = Vec::new();
    for frame in &mut ac3_frames {
        let (pts, unwrapped) = pes_timing(pes_segments, frame.offset);
        frame.containing_pes_pts_90khz = pts;
        frame.containing_pes_unwrapped_pts_90khz = unwrapped;
    }
    let timestamp_prefix_bytes = if filtered_len >= 16 {
        filtered_file.seek(SeekFrom::Start(0)).context("rewinding filtered TrueHD payload spool")?;
        let mut prefix = [0u8; 16];
        filtered_file.read_exact(&mut prefix).context("reading filtered TrueHD timestamp prefix")?;
        if prefix[0] == 0x01 && prefix[1] == 0x10 && prefix[14] == 0x80 && prefix[15] == 0 { 16 } else { 0 }
    } else { 0 };
    filtered_file.seek(SeekFrom::Start(0)).context("rewinding filtered TrueHD payload spool for extraction")?;

    // Extract, parse and decode in one pass. Previously inspect_truehd()
    // traversed and decoded the whole filtered stream, then a second Extractor
    // pass repeated the AU framing work. Keeping the same Parser/Decoder state
    // here preserves the diagnostic checks while avoiding that duplicate pass.
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();
    // Feed fixed-size chunks; the extractor retains only a partial AU and sync-search tail.
    let mut truehd_bytes = Vec::new();
    let mut truehd_access_units = Vec::new();
    let mut truehd_timeline_frames = Vec::new();
    let mut truehd_diagnostics_spool = if stream_diagnostics {
        Some(tempfile::NamedTempFile::new().context("creating TrueHD diagnostics spool")?)
    } else { None };
    let mut pcm_capture = pcm_window.map(|(in_time, out_time)|
        PcmBoundaryCapture::new(in_time, out_time));
    // PCM preceding the first usable PTS anchor is needed for backward
    // propagation, but may span a long prefix. Keep those samples on disk and
    // retain only offsets/lengths in RAM until the anchor is found.
    let mut pending_pcm_file = tempfile::tempfile().context("creating pending PCM spool")?;
    let mut pending_pcm_aus: Vec<(usize, usize, Option<i64>, Option<(u64, usize)>, TrueHdPcmEdgeMetadata)> = Vec::new();
    let mut first_pts_anchor_seen = false;
    let mut next_pts_subticks: Option<i128> = None;
    let mut extractor_errors = 0usize;
    let mut truehd_parse_errors = 0usize;
    let mut truehd_decode_errors = 0usize;
    let mut sample_cursor = 0u64;
    let mut expected_filtered_offset = timestamp_prefix_bytes;
    // When the demuxed clip starts in the middle of a PES, the first bytes
    // before the first PES payload range are unanchored. They may also begin
    // in the middle of a TrueHD AU, which cannot be reconstructed. Permit the
    // extractor to resynchronise only within that leading prefix; gaps after
    // the first complete AU remain a hard error.
    let leading_unanchored_end = pes_segments.first()
        .filter(|segment| segment.elementary_start > 0)
        .map(|segment| segment.elementary_start as usize)
        .unwrap_or(0);

    let mut filtered_reader = filtered_file;
    let mut filtered_read = 0usize;
    let mut input_buffer = [0u8; 64 * 1024];
    loop {
        let count = filtered_reader.read(&mut input_buffer).context("reading filtered TrueHD payload spool")?;
        if count == 0 { break; }
        filtered_read = filtered_read.checked_add(count).context("filtered TrueHD input byte count overflow")?;
        extractor.push_bytes(&input_buffer[..count]);
        loop {
            let frame = match extractor.next() {
                Some(Ok(frame)) => frame,
                Some(Err(ExtractError::InsufficientData)) => {
                    if filtered_read == filtered_len { extractor_errors += 1; }
                    break;
                }
                Some(Err(_)) => { extractor_errors += 1; continue; }
                None => break,
            };
        let filtered_start = frame.offset as usize;
        let filtered_end = filtered_start
            .checked_add(frame.data.len())
            .context("TrueHD AU end overflow")?;
        ensure!(filtered_end <= filtered_len, "TrueHD AU exceeds filtered payload");
        let source_start = original_offset(&runs, filtered_start)
            .context("cannot map TrueHD AU start back to source payload")?;
        if truehd_timeline_frames.is_empty() && filtered_start > expected_filtered_offset {
            ensure!(leading_unanchored_end > 0,
                "unclassified bytes before the first TrueHD AU are outside a leading unanchored PES prefix");
            expected_filtered_offset = filtered_start;
        }
        ensure!(
            filtered_start == expected_filtered_offset,
            "unclassified bytes between TrueHD AUs at filtered offset {expected_filtered_offset}"
        );

        let source_last = original_offset(&runs, filtered_end - 1)
            .context("cannot map TrueHD AU end back to source payload")?;
        ensure!(
            source_last + 1 - source_start == frame.data.len(),
            "an AC-3 frame was removed from inside a TrueHD AU; refusing to split"
        );

        let (pts, unwrapped_pts) = pes_timing(pes_segments, source_start);
        let mut input_timing_16 = frame.data.get(2..4)
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
        let mut restart_output_timings = Vec::new();
        let mut parser_branch_advance_samples = None;
        let mut parser_branch_valid = None;
        let mut parser_branch_failed_conditions = Vec::new();
        let mut decoded_samples = None;
        let mut sample_rate_hz = None;
        let mut presentation_sample_start = None;
        let mut pcm_first_sample = None;
        let mut pcm_last_sample = None;
        let mut pcm_head_local_peak_abs_delta = None;
        let mut pcm_head_local_sum_squares = None;
        let mut pcm_head_local_delta_count = 0usize;
        let mut pcm_tail_local_peak_abs_delta = None;
        let mut pcm_tail_local_sum_squares = None;
        let mut pcm_tail_local_delta_count = 0usize;
        let mut pcm_channel_count = None;
        let mut pcm_samples = None;
        match parser.parse_recovering(&frame) {
            Some(au) => {
                input_timing_16 = Some(au.input_timing);
                if let Some(branch) = parser.branches().last().filter(|branch| branch.byte_offset == frame.offset) {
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
                for (presentation_index, segment) in au.substream_segment.iter().enumerate() {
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
                match decoder.decode_presentation(&au, 0) {
                Ok(decoded) => {
                    decoded_samples = Some(decoded.sample_length);
                    sample_rate_hz = Some(decoded.sampling_frequency);
                    presentation_sample_start = Some(sample_cursor);
                    pcm_channel_count = Some(decoded.channel_count);
                    const PCM_EDGE_SAMPLES: usize = 16;
                    // The decoder's PCM array is a fixed-capacity buffer. Only
                    // sample_length entries contain decoded audio; the remainder
                    // is padding and must not be used for edge diagnostics.
                    let valid_pcm = valid_pcm_samples(&decoded.pcm_data, decoded.sample_length)?;
                    if pcm_capture.is_some() {
                        pcm_samples = Some(valid_pcm.to_vec());
                    }
                    pcm_first_sample = valid_pcm.first().copied();
                    pcm_last_sample = valid_pcm.last().copied();
                    let head_end = valid_pcm.len().min(PCM_EDGE_SAMPLES);
                    let tail_start = valid_pcm.len().saturating_sub(PCM_EDGE_SAMPLES);
                    (pcm_head_local_peak_abs_delta, pcm_head_local_sum_squares, pcm_head_local_delta_count) =
                        pcm_local_stats(&valid_pcm[..head_end], decoded.channel_count);
                    (pcm_tail_local_peak_abs_delta, pcm_tail_local_sum_squares, pcm_tail_local_delta_count) =
                        pcm_local_stats(&valid_pcm[tail_start..], decoded.channel_count);
                    sample_cursor = sample_cursor.saturating_add(decoded.sample_length as u64);
                }
                Err(_) => truehd_decode_errors += 1,
                }
            }
            None => {
                truehd_parse_errors += 1;
                decoder.reset_for_next_major_sync();
            }
        }
        let duration = match (decoded_samples, sample_rate_hz) {
            (Some(samples), Some(rate)) =>
                Some(frame_duration_90khz_subticks(samples as u32, rate)?),
            _ => None,
        };
        if let Some(capture) = pcm_capture.as_mut() {
            let prefix_anchor = (timestamp_prefix_bytes > 0 && timestamp_prefix_bytes == source_start)
                .then(|| pes_segments.first().map(|segment| (0usize, segment)))
                .flatten()
                .filter(|(_, segment)| segment.elementary_start == 0 && segment.unwrapped_pts_90khz.is_some());
            let exact_index = pes_segments.partition_point(|segment| segment.elementary_start < source_start as u64);
            let exact_anchor = pes_segments.get(exact_index)
                .filter(|segment| segment.elementary_start == source_start as u64 && segment.unwrapped_pts_90khz.is_some())
                .map(|segment| (exact_index, segment));
            if let Some((_, anchor)) = prefix_anchor.or(exact_anchor) {
                let anchor_pts = anchor.unwrapped_pts_90khz.expect("filtered above");
                next_pts_subticks = Some(i128::from(anchor_pts) * i128::from(crate::PTS_SUBTICKS_PER_TICK));
            }
            let frame_pts = next_pts_subticks.map(|value| i64::try_from(value)
                .map_err(|_| anyhow::anyhow!("PCM diagnostic frame PTS exceeds signed 64-bit range")))
                .transpose()?;
            let frame_index = truehd_timeline_frames.len();
            if let Some(pts) = frame_pts {
                if !first_pts_anchor_seen {
                    let mut back_pts = i128::from(pts);
                    let mut backfilled = Vec::new();
                    for (pending_index, pending_source_offset, pending_duration, pending_pcm_ref, pending_metadata) in pending_pcm_aus.drain(..).rev() {
                        let Some(pending_duration) = pending_duration else { break };
                        back_pts -= i128::from(pending_duration);
                        let pending_pts = i64::try_from(back_pts)
                            .map_err(|_| anyhow::anyhow!("back-propagated PCM diagnostic PTS exceeds signed 64-bit range"))?;
                        backfilled.push((pending_index, pending_source_offset, pending_pts, pending_pcm_ref, pending_metadata));
                    }
                    for (pending_index, pending_source_offset, pending_pts, pending_pcm_ref, pending_metadata) in backfilled.into_iter().rev() {
                        let pending_samples = pending_pcm_ref
                            .map(|(offset, count)| load_pcm_samples(&mut pending_pcm_file, offset, count))
                            .transpose()?;
                        capture.observe(pending_index, pending_source_offset, pending_pts, pending_metadata, pending_samples);
                    }
                    first_pts_anchor_seen = true;
                }
                capture.observe(frame_index, source_start, pts, TrueHdPcmEdgeMetadata {
                    sample_rate_hz, channel_count: pcm_channel_count, first_sample: pcm_first_sample,
                    last_sample: pcm_last_sample, head_local_peak_abs_delta: pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: pcm_head_local_sum_squares, head_local_delta_count: pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: pcm_tail_local_peak_abs_delta, tail_local_sum_squares: pcm_tail_local_sum_squares,
                    tail_local_delta_count: pcm_tail_local_delta_count,
                }, pcm_samples.take());
            } else if !first_pts_anchor_seen {
                let pending_pcm_ref = pcm_samples.take()
                    .map(|samples| spool_pcm_samples(&mut pending_pcm_file, &samples))
                    .transpose()?;
                pending_pcm_aus.push((frame_index, source_start, duration, pending_pcm_ref, TrueHdPcmEdgeMetadata {
                    sample_rate_hz, channel_count: pcm_channel_count, first_sample: pcm_first_sample,
                    last_sample: pcm_last_sample, head_local_peak_abs_delta: pcm_head_local_peak_abs_delta,
                    head_local_sum_squares: pcm_head_local_sum_squares, head_local_delta_count: pcm_head_local_delta_count,
                    tail_local_peak_abs_delta: pcm_tail_local_peak_abs_delta, tail_local_sum_squares: pcm_tail_local_sum_squares,
                    tail_local_delta_count: pcm_tail_local_delta_count,
                }));
            }
            next_pts_subticks = match (next_pts_subticks, duration) {
                (Some(value), Some(duration)) => Some(value + i128::from(duration)),
                _ => None,
            };
        }
        let range = TrueHdRange {
            offset: source_start, length: frame.data.len(), major_sync: frame.is_major_sync(),
            input_timing_16, restart_output_timings, parser_branch_advance_samples,
            parser_branch_valid, parser_branch_failed_conditions,
            containing_pes_pts_90khz: pts, containing_pes_unwrapped_pts_90khz: unwrapped_pts,
            decoded_samples, sample_rate_hz, presentation_sample_start,
            pts_90khz_subticks: None, duration_90khz_subticks: duration,
            pts_provenance: None, pts_anchor_pes_index: None, pts_anchor_elementary_offset: None,
            pts_anchor_unwrapped_90khz: None, pts_anchor_frame_delta: None,
            pcm_first_sample, pcm_last_sample, pcm_head_local_peak_abs_delta,
            pcm_head_local_sum_squares, pcm_head_local_delta_count, pcm_tail_local_peak_abs_delta,
            pcm_tail_local_sum_squares, pcm_tail_local_delta_count, pcm_channel_count,
        };
        truehd_timeline_frames.push(TrueHdTimelineFrame {
            offset: source_start, length: frame.data.len(), major_sync: range.major_sync,
            containing_pes_pts_90khz: pts, containing_pes_unwrapped_pts_90khz: unwrapped_pts,
            pts_90khz_subticks: None, duration_90khz_subticks: duration,
            pts_provenance: None, pts_anchor_pes_index: None, pts_anchor_elementary_offset: None,
            pts_anchor_unwrapped_90khz: None, pts_anchor_frame_delta: None,
        });
        if retain_access_unit_metadata { truehd_access_units.push(range.clone()); }
        if let Some(spool) = truehd_diagnostics_spool.as_mut() {
            serde_json::to_writer(spool.as_file_mut(), &range).context("serializing TrueHD AU diagnostics to spool")?;
            spool.as_file_mut().write_all(b"\n").context("terminating TrueHD AU diagnostics spool record")?;
        }
        if retain_payload_bytes { truehd_bytes.extend_from_slice(&frame.data); }
        expected_filtered_offset = filtered_end;
        }
    }

    ensure!(!truehd_timeline_frames.is_empty(), "no TrueHD access units were extracted");
    if expected_filtered_offset != filtered_len {
        let trailing_bytes = filtered_len.saturating_sub(expected_filtered_offset);
        let preview_len = trailing_bytes.min(32);
        let mut tail_preview = [0u8; 32];
        filtered_reader.seek(SeekFrom::Start(expected_filtered_offset as u64))
            .context("seeking to unclassified TrueHD tail for diagnostics")?;
        filtered_reader.read_exact(&mut tail_preview[..preview_len])
            .context("reading unclassified TrueHD tail preview")?;
        let tail_preview_hex = tail_preview[..preview_len].iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let trailing_source_start = original_offset(&runs, expected_filtered_offset);
        let last_au = truehd_timeline_frames.last()
            .map(|frame| format!("offset {} length {}", frame.offset, frame.length))
            .unwrap_or_else(|| "none".to_string());
        anyhow::bail!(
            "{trailing_bytes} trailing/unclassified bytes remain after the final TrueHD AU; \
             source payload {} bytes, filtered payload {} bytes, accounted through filtered offset {}; \
             last TrueHD AU {last_au}; trailing source offset {:?}; \
             CRC-valid AC-3 frames removed {}, AC-3 candidates scanned {}; \
             first {} trailing bytes (hex): {}",
            source_len, filtered_len, expected_filtered_offset, trailing_source_start,
            valid_ac3_candidate_count, scanned_ac3_candidate_count, preview_len, tail_preview_hex
        );
    }

    let truehd_offsets: Vec<usize> = truehd_timeline_frames.iter().map(|frame| frame.offset).collect();
    let truehd_durations: Vec<Option<i64>> = truehd_timeline_frames.iter().map(|frame| frame.duration_90khz_subticks).collect();
    let truehd_pts = assign_frame_pts(&truehd_offsets, &truehd_durations, pes_segments, timestamp_prefix_bytes)?;
    for (index, assignment) in truehd_pts.into_iter().enumerate() {
        let frame = &mut truehd_timeline_frames[index];
        frame.pts_90khz_subticks = assignment.pts_90khz_subticks;
        frame.pts_provenance = assignment.provenance.clone();
        frame.pts_anchor_pes_index = assignment.anchor_pes_index;
        frame.pts_anchor_elementary_offset = assignment.anchor_elementary_offset;
        frame.pts_anchor_unwrapped_90khz = assignment.anchor_unwrapped_pts_90khz;
        frame.pts_anchor_frame_delta = assignment.anchor_frame_delta;
        if let Some(full) = truehd_access_units.get_mut(index) {
            full.pts_90khz_subticks = assignment.pts_90khz_subticks;
            full.pts_provenance = assignment.provenance;
            full.pts_anchor_pes_index = assignment.anchor_pes_index;
            full.pts_anchor_elementary_offset = assignment.anchor_elementary_offset;
            full.pts_anchor_unwrapped_90khz = assignment.anchor_unwrapped_pts_90khz;
            full.pts_anchor_frame_delta = assignment.anchor_frame_delta;
        }
    }

    for frame in &mut ac3_frames {
        frame.duration_90khz_subticks = Some(frame_duration_90khz_subticks(
            u32::from(frame.header.samples_per_frame),
            frame.header.sample_rate_hz,
        )?);
    }
    let ac3_offsets: Vec<usize> = ac3_frames.iter().map(|frame| frame.offset).collect();
    let ac3_durations: Vec<Option<i64>> = ac3_frames.iter()
        .map(|frame| frame.duration_90khz_subticks).collect();
    let ac3_pts = assign_frame_pts(&ac3_offsets, &ac3_durations, pes_segments, 0)?;
    for (frame, assignment) in ac3_frames.iter_mut().zip(ac3_pts) {
        frame.pts_90khz_subticks = assignment.pts_90khz_subticks;
    }

    // Only CRC-invalid candidates remain to be classified. Compare them with
    // the already ordered TrueHD AU records directly; avoid materialising a
    // second (start, end) index and a set of valid AC-3 offsets.
    let unresolved = unresolved_candidates.into_iter().filter(|candidate| {
        let candidate_end = candidate.offset.saturating_add(candidate.header.frame_size_bytes);
        let range_index = truehd_timeline_frames.partition_point(|au|
            au.offset.saturating_add(au.length) <= candidate.offset);
        !truehd_timeline_frames.get(range_index).is_some_and(|au|
            candidate.offset < au.offset.saturating_add(au.length) && candidate_end > au.offset)
    }).count();
    ensure!(
        unresolved == 0,
        "{unresolved} unclassified AC-3-like candidates remain outside the TrueHD AUs"
    );

    let truehd_pcm_edge_evidence = pcm_capture.map(PcmBoundaryCapture::finish).unwrap_or_default();
    let mut truehd_pcm_samples = if retain_access_unit_metadata && pcm_window.is_some() { vec![None; truehd_timeline_frames.len()] } else { Vec::new() };
    if retain_access_unit_metadata && pcm_window.is_some() {
        for edge in &truehd_pcm_edge_evidence {
            if let Some(slot) = truehd_pcm_samples.get_mut(edge.frame_index) { *slot = edge.pcm_samples.clone(); }
        }
    }
    if let Some(spool) = truehd_diagnostics_spool.as_mut() {
        spool.as_file_mut().flush().context("flushing TrueHD diagnostics spool")?;
    }
    Ok(MixedClipSplit {
        truehd_bytes, ac3_bytes, truehd_pcm_samples, truehd_diagnostics_spool,
        report: MixedClipSplitReport {
            truehd_access_units, truehd_timeline_frames, truehd_pcm_edge_evidence,
            ac3_frames,
            extractor_errors,
            truehd_parse_errors,
            truehd_decode_errors,
            timestamp_prefix_bytes,
            note: "per-clip separation only; PTS is anchored only when a frame starts exactly at a PES payload boundary (or the recognized initial TrueHD timestamp prefix), then propagated forward/backward by exact frame duration; conflicting anchors are rejected by the timeline builder; not MPLS-trimmed or branch-corrected".to_string(),
        },
    })
}




#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_mixed_writer_filters_only_crc_valid_ac3_and_tracks_source_offsets() {
        let mut source = vec![0x55; 19];
        source.extend_from_slice(&valid_ac3_frame());
        source.extend_from_slice(&[0x33; 27]);
        let expected_candidates = find_ac3_candidates(&source, &[]);
        let expected_filtered = [&source[..19], &source[19 + 128..]].concat();
        let mut writer = MixedClipStreamWriter::new(Vec::new());
        for byte in &source {
            writer.write_all(std::slice::from_ref(byte)).unwrap();
        }
        let (filtered, index) = writer.finish().unwrap();
        assert_eq!(filtered, expected_filtered);
        assert_eq!(index.source_len(), source.len());
        assert_eq!(index.filtered_len(), expected_filtered.len());
        assert_eq!(index.candidates, expected_candidates);
        assert_eq!(index.candidates.iter().filter(|candidate| candidate.crc_valid()).count(), 1);
        assert_eq!(index.runs.len(), 2);
        assert_eq!(index.runs[0].original_start, 0);
        assert_eq!(index.runs[0].length, 19);
        assert_eq!(index.runs[1].original_start, 147);
        assert_eq!(index.runs[1].length, 27);
    }

    #[test]
    fn incremental_writer_preserves_crc_invalid_and_truncated_ac3_candidates() {
        let mut invalid = valid_ac3_frame();
        invalid[40] ^= 0x80;
        let mut source = vec![0x19; 11];
        source.extend_from_slice(&invalid);
        let mut writer = MixedClipStreamWriter::new(Vec::new());
        for chunk in source.chunks(3) { writer.write_all(chunk).unwrap(); }
        let (filtered, index) = writer.finish().unwrap();
        assert_eq!(filtered, source);
        assert_eq!(index.candidates.len(), 1);
        assert!(!index.candidates[0].crc_valid());

        let truncated = valid_ac3_frame()[..23].to_vec();
        let mut writer = MixedClipStreamWriter::new(Vec::new());
        for chunk in truncated.chunks(2) { writer.write_all(chunk).unwrap(); }
        let (filtered, index) = writer.finish().unwrap();
        assert_eq!(filtered, truncated);
        assert_eq!(index.candidates.len(), 1);
        assert!(!index.candidates[0].complete);
    }

    #[test]
    fn incremental_writer_retains_original_source_only_in_disk_spool() {
        let source = [vec![0x22; 31], valid_ac3_frame(), vec![0x44; 23]].concat();
        let source_writer = tempfile::tempfile().unwrap();
        let mut source_reader = source_writer.try_clone().unwrap();
        let mut writer = MixedClipStreamWriter::with_source_spool(Vec::new(), source_writer);
        for chunk in source.chunks(7) { writer.write_all(chunk).unwrap(); }
        let (filtered, index) = writer.finish().unwrap();
        assert_eq!(filtered, [&source[..31], &source[31 + 128..]].concat());
        source_reader.seek(SeekFrom::Start(0)).unwrap();
        let mut recovered = Vec::new();
        source_reader.read_to_end(&mut recovered).unwrap();
        assert_eq!(recovered, source);
        assert_eq!(index.source_len(), source.len());
    }

    #[test]
    fn pending_pcm_spool_round_trips_full_width_samples() {
        let mut file = tempfile::tempfile().unwrap();
        let samples = vec![[i32::MIN, -1, 0, 1, i32::MAX, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]; 3];
        let (offset, count) = spool_pcm_samples(&mut file, &samples).unwrap();
        let recovered = load_pcm_samples(&mut file, offset, count).unwrap();
        assert_eq!(recovered, samples);
    }

    #[test]
    fn bounded_playitem_split_matches_legacy_analysis_without_payload_copies() {
        let source = truehd::process::EXAMPLE_DATA;
        let segments: [PesSegment; 0] = [];
        let expected = split_mixed_clip_for_playitem(source, &segments, 0, 100).unwrap();
        let actual = split_mixed_clip_for_playitem_bounded(source, &segments, 0, 100).unwrap();
        let mut stream_writer = MixedClipStreamWriter::new(Vec::new());
        for chunk in source.chunks(13) { stream_writer.write_all(chunk).unwrap(); }
        let (filtered, stream_index) = stream_writer.finish().unwrap();
        let streamed = split_mixed_clip_for_playitem_bounded_stream(
            std::io::Cursor::new(filtered), &segments, 0, 100, stream_index,
        ).unwrap();
        assert_eq!(streamed.report.truehd_timeline_frames, actual.report.truehd_timeline_frames);
        assert_eq!(streamed.report.truehd_pcm_edge_evidence, actual.report.truehd_pcm_edge_evidence);
        assert_eq!(streamed.report.ac3_frames, actual.report.ac3_frames);
        assert_eq!(actual.report.truehd_timeline_frames, expected.report.truehd_timeline_frames);
        assert_eq!(actual.report.truehd_pcm_edge_evidence, expected.report.truehd_pcm_edge_evidence);
        assert_eq!(actual.report.ac3_frames, expected.report.ac3_frames);
        assert!(actual.report.truehd_access_units.is_empty());
        assert!(actual.truehd_pcm_samples.is_empty());
        assert!(actual.truehd_bytes.is_empty());
        assert!(actual.ac3_bytes.is_empty());

        let diagnostic = split_mixed_clip_for_playitem_diagnostics(source, &segments, 0, 100).unwrap();
        let spool = diagnostic.truehd_diagnostics_spool.as_ref().unwrap();
        let reader = std::io::BufReader::new(spool.reopen().unwrap());
        let streamed: Vec<TrueHdRange> = std::io::BufRead::lines(reader)
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(streamed.len(), expected.report.truehd_access_units.len());
        for (actual, expected) in streamed.iter().zip(&expected.report.truehd_access_units) {
            assert_eq!(actual.offset, expected.offset);
            assert_eq!(actual.length, expected.length);
            assert_eq!(actual.major_sync, expected.major_sync);
            assert_eq!(actual.input_timing_16, expected.input_timing_16);
            assert_eq!(actual.restart_output_timings, expected.restart_output_timings);
            assert_eq!(actual.parser_branch_advance_samples, expected.parser_branch_advance_samples);
            assert_eq!(actual.parser_branch_valid, expected.parser_branch_valid);
            assert_eq!(actual.parser_branch_failed_conditions, expected.parser_branch_failed_conditions);
        }
    }

    #[test]
    fn resynchronises_after_a_truncated_truehd_au_in_leading_unanchored_prefix() {
        let source = truehd::process::EXAMPLE_DATA;
        assert!(source.len() > 1);
        // Simulate a clip whose first PUSI=0 payload begins one byte into an
        // AU and whose first PES start follows that one-byte prefix.
        let clipped = &source[1..];
        let pes_start = 1u64;
        let segments = [PesSegment {
            elementary_start: pes_start,
            elementary_end: clipped.len() as u64,
            pts_90khz: None,
            unwrapped_pts_90khz: None,
        }];

        let split = split_mixed_clip(clipped, &segments).unwrap();
        assert!(!split.report.truehd_access_units.is_empty());
        assert!(split.report.truehd_access_units[0].offset > 0);
        let first = &split.report.truehd_access_units[0];
        assert_eq!(
            &split.truehd_bytes[..first.length],
            &clipped[first.offset..first.offset + first.length]
        );
    }

    #[test]
    fn pcm_edge_diagnostics_ignore_unused_decoder_buffer_capacity() {
        let mut pcm = vec![[0i32;  16]; 160];
        // Populate a 40-sample decoded AU; slots 40..160 remain zero padding.
        for index in 0..40 {
            pcm[index][0] = index as i32 * 10;
            pcm[index][1] = -(index as i32) * 5;
        }
        let valid = valid_pcm_samples(&pcm, 40).unwrap();
        assert_eq!(valid.len(), 40);
        assert_eq!(valid.first().copied(), Some([0; 16]));
        assert_eq!(valid.last().unwrap()[0], 390);
        assert_eq!(valid.last().unwrap()[1], -195);

        let tail_start = valid.len() - 16;
        let (peak, _, count) = pcm_local_stats(&valid[tail_start..], 2);
        assert_eq!(peak, Some(10));
        assert_eq!(count, 15 * 2);

        // The old full-capacity tail ended in padding and reported a false zero.
        assert_eq!(pcm.last().unwrap(), &[0; 16]);
    }

    #[test]
    fn rejects_sample_length_larger_than_decoder_buffer() {
        let pcm = vec![[0i32; 16]; 8];
        assert!(valid_pcm_samples(&pcm, 9).is_err());
    }

    #[test]
    fn records_exact_pes_anchor_and_forward_propagation_provenance() {
        let scale = crate::PTS_SUBTICKS_PER_TICK;
        let segments = vec![
            PesSegment { elementary_start: 0, elementary_end: 100, pts_90khz: Some(100), unwrapped_pts_90khz: Some(100) },
            PesSegment { elementary_start: 200, elementary_end: 300, pts_90khz: Some(110), unwrapped_pts_90khz: Some(110) },
        ];
        let assigned = assign_frame_pts(&[0, 100, 200], &[Some(10 * scale); 3], &segments, 0).unwrap();
        assert_eq!(assigned[0].pts_90khz_subticks, Some(100 * scale));
        assert_eq!(assigned[0].provenance.as_deref(), Some("pes_payload_start"));
        assert_eq!(assigned[1].pts_90khz_subticks, Some(110 * scale));
        assert_eq!(assigned[1].provenance.as_deref(), Some("forward_propagated_from_anchor"));
        assert_eq!(assigned[1].anchor_pes_index, Some(0));
        assert_eq!(assigned[1].anchor_frame_delta, Some(1));
        assert_eq!(assigned[2].pts_90khz_subticks, Some(110 * scale));
        assert_eq!(assigned[2].provenance.as_deref(), Some("pes_payload_start"));
        assert_eq!(assigned[2].anchor_pes_index, Some(1));
    }

    #[test]
    fn records_back_propagated_pts_as_distinct_from_exact_anchors() {
        let scale = crate::PTS_SUBTICKS_PER_TICK;
        let segments = vec![
            PesSegment { elementary_start: 100, elementary_end: 200, pts_90khz: Some(200), unwrapped_pts_90khz: Some(200) },
        ];
        let assigned = assign_frame_pts(&[0, 100], &[Some(10 * scale); 2], &segments, 0).unwrap();
        assert_eq!(assigned[0].pts_90khz_subticks, Some(190 * scale));
        assert_eq!(assigned[0].provenance.as_deref(), Some("back_propagated_from_anchor"));
        assert_eq!(assigned[0].anchor_frame_delta, Some(-1));
        assert_eq!(assigned[1].provenance.as_deref(), Some("pes_payload_start"));
    }

    fn crc16(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &byte in data {
            crc ^= (byte as u16) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn valid_ac3_frame() -> Vec<u8> {
        let mut frame = vec![0u8; 128];
        frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 0, 0, 8 << 3, 0, 0]);
        for value in 0..=u16::MAX {
            frame[2..4].copy_from_slice(&value.to_be_bytes());
            if crc16(&frame[2..80]) == 0 {
                break;
            }
        }
        let crc2 = crc16(&frame[80..126]);
        frame[126..128].copy_from_slice(&crc2.to_be_bytes());
        frame
    }

    #[test]
    fn propagates_exact_pes_pts_anchor_using_frame_duration() {
        let segments = [PesSegment {
            elementary_start: 100,
            elementary_end: 400,
            pts_90khz: Some(90_000),
            unwrapped_pts_90khz: Some(90_000),
        }];
        let pts = assign_frame_pts(
            &[100, 184, 268],
            &[
                Some(75 * crate::PTS_SUBTICKS_PER_TICK),
                Some(75 * crate::PTS_SUBTICKS_PER_TICK),
                Some(75 * crate::PTS_SUBTICKS_PER_TICK),
            ],
            &segments,
            0,
        ).unwrap().into_iter()
            .map(|assignment| assignment.pts_90khz_subticks).collect::<Vec<_>>();
        assert_eq!(pts, vec![
            Some(90_000 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_075 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_150 * crate::PTS_SUBTICKS_PER_TICK),
        ]);
    }

    #[test]
    fn back_propagates_from_first_exact_pes_anchor() {
        let segments = [PesSegment {
            elementary_start: 168,
            elementary_end: 300,
            pts_90khz: Some(90_150),
            unwrapped_pts_90khz: Some(90_150),
        }];
        let duration = 75 * crate::PTS_SUBTICKS_PER_TICK;
        let pts = assign_frame_pts(
            &[0, 84, 168],
            &[Some(duration), Some(duration), Some(duration)],
            &segments,
            0,
        ).unwrap().into_iter()
            .map(|assignment| assignment.pts_90khz_subticks).collect::<Vec<_>>();
        assert_eq!(pts, vec![
            Some(90_000 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_075 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_150 * crate::PTS_SUBTICKS_PER_TICK),
        ]);
    }

    #[test]
    fn leaves_unanchored_frames_without_guessed_timestamps() {
        let pts = assign_frame_pts(&[10, 20], &[Some(100), Some(100)], &[], 0).unwrap().into_iter()
            .map(|assignment| assignment.pts_90khz_subticks).collect::<Vec<_>>();
        assert_eq!(pts, vec![None, None]);
    }

    #[test]
    fn splits_synthetic_interleaved_core_without_losing_truehd_aus() {
        let source = &truehd::process::EXAMPLE_DATA[..100];
        let mut mixed = Vec::new();
        mixed.extend_from_slice(source);
        let ac3_offset = mixed.len();
        mixed.extend_from_slice(&valid_ac3_frame());

        let segments = [PesSegment {
            elementary_start: 0,
            elementary_end: mixed.len() as u64,
            pts_90khz: Some(90_000),
            unwrapped_pts_90khz: Some(90_000),
        }];
        let split = split_mixed_clip(&mixed, &segments).unwrap();
        let mut stream_writer = MixedClipStreamWriter::new(Vec::new());
        for chunk in mixed.chunks(17) { stream_writer.write_all(chunk).unwrap(); }
        let (filtered, stream_index) = stream_writer.finish().unwrap();
        let streamed = split_mixed_clip_for_playitem_bounded_stream(
            std::io::Cursor::new(filtered), &segments, 45_000, 45_001, stream_index,
        ).unwrap();
        assert_eq!(streamed.report.truehd_timeline_frames, split.report.truehd_timeline_frames);
        assert_eq!(streamed.report.ac3_frames, split.report.ac3_frames);
        assert_eq!(streamed.report.ac3_frames[0].containing_pes_pts_90khz, Some(90_000));
        assert_eq!(split.truehd_bytes, &source[16..]);
        assert_eq!(split.ac3_bytes, valid_ac3_frame());
        assert_eq!(split.report.truehd_access_units.len(), 1);
        assert_eq!(split.report.ac3_frames.len(), 1);
        assert_eq!(split.report.ac3_frames[0].offset, ac3_offset);
        assert_eq!(split.report.truehd_access_units[0].pts_90khz_subticks, Some(90_000 * crate::PTS_SUBTICKS_PER_TICK));
        assert_eq!(split.report.ac3_frames[0].containing_pes_pts_90khz, Some(90_000));

        let playitem_split = split_mixed_clip_for_playitem(&mixed, &segments, 45_000, 45_001).unwrap();
        assert_eq!(playitem_split.truehd_pcm_samples.len(), 1);
        let captured = playitem_split.truehd_pcm_samples[0].as_ref().unwrap();
        assert_eq!(captured.len(), playitem_split.report.truehd_access_units[0].decoded_samples.unwrap());
    }

    #[test]
    fn pcm_capture_retains_two_trimmed_aus_at_each_edge_independent_of_selection() {
        let scale = 2 * crate::PTS_SUBTICKS_PER_TICK;
        let mut capture = PcmBoundaryCapture::new(10, 30);
        for (index, tick) in [0i64, 10, 20, 30, 40].into_iter().enumerate() {
            capture.observe(index, index * 10, tick * scale, TrueHdPcmEdgeMetadata::default(),
                Some(vec![[index as i32; 16]]));
        }
        let pcm = capture.finish();
        assert_eq!(pcm.iter().map(|edge| edge.frame_index).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(pcm[0].pcm_samples.as_ref().unwrap()[0][0], 1);
        assert_eq!(pcm[1].pcm_samples.as_ref().unwrap()[0][0], 2);
        assert_eq!(pcm[2].pcm_samples.as_ref().unwrap()[0][0], 3);
    }

    #[test]
    fn pcm_capture_falls_back_to_first_au_when_trim_points_precede_clip() {
        let scale = 2 * crate::PTS_SUBTICKS_PER_TICK;
        let mut capture = PcmBoundaryCapture::new(10, 20);
        capture.observe(0, 0, 30 * scale, TrueHdPcmEdgeMetadata::default(), Some(vec![[7; 16]]));
        capture.observe(1, 10, 40 * scale, TrueHdPcmEdgeMetadata::default(), Some(vec![[8; 16]]));
        let pcm = capture.finish();
        assert_eq!(pcm.len(), 1);
        assert_eq!(pcm[0].frame_index, 0);
        assert_eq!(pcm[0].pcm_samples.as_ref().unwrap()[0][0], 7);
    }
}
