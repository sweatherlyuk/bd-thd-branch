//! Conservative AC-3 syncframe header parsing for mixed TrueHD/core diagnostics.
//!
//! This module deliberately does not claim playlist reconstruction or corrected
//! stream output. AC-3 frame-size parsing is one prerequisite for that work.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

const BITRATES_KBPS: [u32; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];
const WORDS_44100: [usize; 19] = [
    69, 87, 104, 121, 139, 174, 208, 243, 278, 348, 417, 487, 557, 696, 835, 975, 1114, 1253, 1393,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ac3FrameHeader {
    pub sample_rate_hz: u32,
    pub bitrate_kbps: u32,
    pub frame_size_bytes: usize,
    pub samples_per_frame: u16,
    pub bsid: u8,
}

/// Parse the fixed AC-3 sync/header fields and derive the exact syncframe size.
/// E-AC-3 (bsid >= 11), reserved sample-rate codes and reserved frame-size codes
/// are rejected. This does not by itself validate AC-3 CRCs or full BSI syntax.
pub fn parse_ac3_header(data: &[u8]) -> Result<Ac3FrameHeader> {
    ensure!(data.len() >= 7, "AC-3 header requires at least 7 bytes");
    ensure!(data[0] == 0x0b && data[1] == 0x77, "AC-3 syncword not found");
    let fscod = data[4] >> 6;
    let frmsizecod = data[4] & 0x3f;
    ensure!(fscod != 3, "reserved AC-3 fscod");
    ensure!(frmsizecod <= 37, "reserved AC-3 frmsizecod {frmsizecod}");
    let bsid = data[5] >> 3;
    ensure!(bsid <= 10, "bsid {bsid} identifies E-AC-3 or an unsupported syntax");
    let rate_index = (frmsizecod / 2) as usize;
    let bitrate = BITRATES_KBPS[rate_index];
    let frame_size = match fscod {
        0 => (bitrate * 4) as usize,
        1 => 2 * (WORDS_44100[rate_index] + (frmsizecod as usize & 1)),
        2 => (bitrate * 6) as usize,
        _ => unreachable!(),
    };
    Ok(Ac3FrameHeader {
        sample_rate_hz: [48_000, 44_100, 32_000][fscod as usize],
        bitrate_kbps: bitrate,
        frame_size_bytes: frame_size,
        samples_per_frame: 1536,
        bsid,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ac3Candidate {
    pub offset: usize,
    pub header: Ac3FrameHeader,
    pub complete: bool,
    pub crc1_valid: Option<bool>,
    pub crc2_valid: Option<bool>,
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    pub pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: Option<i64>,
}

impl Ac3Candidate {
    /// True only when the complete frame passes both embedded AC-3 CRC checks.
    pub fn crc_valid(&self) -> bool {
        self.complete && self.crc1_valid == Some(true) && self.crc2_valid == Some(true)
    }
}

fn ac3_crc16(data: &[u8]) -> u16 {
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

fn validate_ac3_crc(frame: &[u8], frame_size: usize) -> (bool, bool) {
    let words = frame_size / 2;
    let first_five_eighths = ((words >> 1) + (words >> 3)) * 2;
    let crc1_valid = ac3_crc16(&frame[2..first_five_eighths]) == 0;
    let stored_crc2 = u16::from_be_bytes([frame[frame_size - 2], frame[frame_size - 1]]);
    let crc2_valid = ac3_crc16(&frame[first_five_eighths..frame_size - 2]) == stored_crc2;
    (crc1_valid, crc2_valid)
}

/// Find AC-3 candidates without treating a syncword alone as a frame. Complete candidates include both CRC results.
/// Candidates overlapping known TrueHD AU ranges are ignored. The ranges are
/// sorted once, then traversed with a moving cursor so each byte is checked
/// against at most one relevant range rather than rescanning every AU.
pub fn find_ac3_candidates(data: &[u8], truehd_ranges: &[(usize, usize)]) -> Vec<Ac3Candidate> {
    let mut found = Vec::new();

    // The extractor normally emits ranges in stream order, but this function is
    // public and accepts caller-provided ranges too. Normalize once for a
    // predictable linear scan, and ignore empty/reversed ranges.
    let mut ranges: Vec<(usize, usize)> = truehd_ranges
        .iter()
        .copied()
        .filter(|(start, end)| start < end)
        .collect();
    ranges.sort_unstable_by_key(|(start, end)| (*start, *end));

    let mut range_index = 0usize;
    let mut pos = 0usize;
    while pos + 7 <= data.len() {
        // Retire ranges that have ended before the current scan position.
        while range_index < ranges.len() && ranges[range_index].1 <= pos {
            range_index += 1;
        }

        let current_range = ranges.get(range_index).copied();
        let syncword_overlaps_truehd = current_range
            .map(|(start, end)| pos < end && pos + 2 > start)
            .unwrap_or(false);

        // AC-3 syncwords are only two bytes. Avoid parsing a header at every
        // byte offset; only inspect positions carrying the actual syncword.
        if !syncword_overlaps_truehd && data[pos] == 0x0b && data[pos + 1] == 0x77 {
            if let Ok(header) = parse_ac3_header(&data[pos..]) {
                let end = pos.saturating_add(header.frame_size_bytes);
                let frame_overlaps_truehd = current_range
                    .map(|(start, stop)| pos < stop && end > start)
                    .unwrap_or(false);
                if !frame_overlaps_truehd {
                    let complete = end <= data.len();
                    let (crc1_valid, crc2_valid) = if complete {
                        validate_ac3_crc(&data[pos..end], header.frame_size_bytes)
                    } else {
                        (false, false)
                    };
                    let candidate = Ac3Candidate {
                        offset: pos,
                        header,
                        complete,
                        crc1_valid: complete.then_some(crc1_valid),
                        crc2_valid: complete.then_some(crc2_valid),
                        containing_pes_pts_90khz: None,
                        containing_pes_unwrapped_pts_90khz: None,
                        pts_90khz_subticks: None,
                        duration_90khz_subticks: None,
                    };
                    let crc_valid = candidate.crc_valid();
                    found.push(candidate);
                    if crc_valid {
                        pos = end.max(pos + 1);
                        continue;
                    }
                }
            }
        }
        pos += 1;
    }
    found
}



/// Bytes and CRC-valid AC-3 frames released by the incremental scanner.
/// Payload runs retain their original elementary-stream offsets; AC-3 frames
/// are reported separately and are never silently discarded by the scanner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ac3StreamScanOutput {
    pub payload_runs: Vec<(u64, Vec<u8>)>,
    pub ac3_frames: Vec<Ac3Candidate>,
    /// Complete CRC-valid AC-3 frame bytes, released with their metadata so a
    /// streaming consumer can decode/emit them without rereading a source spool.
    /// This collection is bounded by the current scanner push, not the stream.
    pub ac3_frame_payloads: Vec<(Ac3Candidate, Vec<u8>)>,
    pub candidates: Vec<Ac3Candidate>,
}

/// Incremental AC-3 scanner. It retains only the undecided suffix (at most one
/// maximum-size AC-3 frame plus the sync/header look-behind), so callers may
/// feed arbitrary chunk sizes, including individual bytes.
///
/// A syncword is not enough to classify a frame: the complete frame must be
/// present and both CRC regions must validate. Invalid/incomplete candidates
/// remain in payload_runs and are also exposed in candidates for diagnostics.
#[derive(Debug, Default)]
pub struct Ac3StreamScanner {
    pending: Vec<u8>,
    pending_offset: u64,
}

impl Ac3StreamScanner {
    pub fn new() -> Self { Self::default() }

    /// Earliest source offset still retained for AC-3 classification. Bytes
    /// before this frontier have been irrevocably emitted as payload or frames.
    pub fn pending_offset(&self) -> u64 {
        self.pending_offset
    }

    /// Exclusive source offset of all bytes supplied so far.
    pub fn input_end_offset(&self) -> u64 {
        self.pending_offset.saturating_add(self.pending.len() as u64)
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Ac3StreamScanOutput {
        self.pending.extend_from_slice(bytes);
        self.scan(false, true, false)
    }

    /// As `push_bytes`, but also returns the complete compressed bytes for each
    /// CRC-valid AC-3 frame. The returned payloads are bounded by this push.
    pub fn push_bytes_with_frame_payloads(&mut self, bytes: &[u8]) -> Ac3StreamScanOutput {
        self.pending.extend_from_slice(bytes);
        self.scan(false, true, true)
    }

    /// Classification-only path for streaming sinks that do not need copied
    /// non-AC-3 payload runs. This avoids copying every demux chunk a second time.
    pub fn push_candidates(&mut self, bytes: &[u8]) -> Ac3StreamScanOutput {
        self.pending.extend_from_slice(bytes);
        self.scan(false, false, false)
    }

    /// Mark the logical stream EOF. Any truncated syncframe candidate is
    /// surfaced as incomplete and its bytes remain in the payload output.
    pub fn finish(&mut self) -> Ac3StreamScanOutput {
        self.scan(true, true, false)
    }

    /// Finish and also return any complete CRC-valid AC-3 frame payloads.
    pub fn finish_with_frame_payloads(&mut self) -> Ac3StreamScanOutput {
        self.scan(true, true, true)
    }

    /// Finish classification without materialising payload-run copies.
    pub fn finish_candidates(&mut self) -> Ac3StreamScanOutput {
        self.scan(true, false, false)
    }

    /// Describe a recognised AC-3 frame whose header is present but whose
    /// complete frame has not arrived yet. The scanner retains these bytes so
    /// a caller with overlapping PlayItem look-ahead can defer finalisation.
    pub fn pending_incomplete_candidate(&self) -> Option<Ac3Candidate> {
        if self.pending.len() < 7 || self.pending[0] != 0x0b || self.pending[1] != 0x77 {
            return None;
        }
        let header = parse_ac3_header(&self.pending).ok()?;
        if self.pending.len() >= header.frame_size_bytes {
            return None;
        }
        Some(Ac3Candidate {
            offset: usize::try_from(self.pending_offset).ok()?,
            header,
            complete: false,
            crc1_valid: None,
            crc2_valid: None,
            containing_pes_pts_90khz: None,
            containing_pes_unwrapped_pts_90khz: None,
            pts_90khz_subticks: None,
            duration_90khz_subticks: None,
        })
    }

    fn scan(&mut self, eof: bool, emit_payload: bool, emit_frame_payloads: bool) -> Ac3StreamScanOutput {
        let mut output = Ac3StreamScanOutput::default();
        let mut cursor = 0usize;
        let mut pos = 0usize;
        let mut incomplete_at = None;

        while pos + 7 <= self.pending.len() {
            if self.pending[pos] != 0x0b || self.pending[pos + 1] != 0x77 {
                pos += 1;
                continue;
            }
            let header = match parse_ac3_header(&self.pending[pos..]) {
                Ok(header) => header,
                Err(_) => { pos += 1; continue; }
            };
            let end = pos.saturating_add(header.frame_size_bytes);
            let complete = end <= self.pending.len();
            if !complete && !eof {
                incomplete_at = Some(pos);
                break;
            }
            let (crc1_valid, crc2_valid) = if complete {
                validate_ac3_crc(&self.pending[pos..end], header.frame_size_bytes)
            } else {
                (false, false)
            };
            let candidate = Ac3Candidate {
                offset: self.pending_offset.saturating_add(pos as u64) as usize,
                header,
                complete,
                crc1_valid: complete.then_some(crc1_valid),
                crc2_valid: complete.then_some(crc2_valid),
                containing_pes_pts_90khz: None,
                containing_pes_unwrapped_pts_90khz: None,
                pts_90khz_subticks: None,
                duration_90khz_subticks: None,
            };
            output.candidates.push(candidate.clone());
            if candidate.crc_valid() {
                if emit_frame_payloads {
                    output.ac3_frame_payloads.push((candidate.clone(), self.pending[pos..end].to_vec()));
                }
                if emit_payload && cursor < pos {
                    output.payload_runs.push((
                        self.pending_offset.saturating_add(cursor as u64),
                        self.pending[cursor..pos].to_vec(),
                    ));
                }
                output.ac3_frames.push(candidate);
                cursor = end;
                pos = end;
            } else {
                pos += 1;
            }
        }

        let emit_end = if eof {
            self.pending.len()
        } else if let Some(incomplete) = incomplete_at {
            incomplete
        } else {
            self.pending.len().saturating_sub(6)
        };
        let emit_end = emit_end.max(cursor).min(self.pending.len());
        if emit_payload && cursor < emit_end {
            output.payload_runs.push((
                self.pending_offset.saturating_add(cursor as u64),
                self.pending[cursor..emit_end].to_vec(),
            ));
        }
        if emit_end > 0 {
            self.pending.drain(..emit_end);
            self.pending_offset = self.pending_offset.saturating_add(emit_end as u64);
        }
        output
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdRestartTiming {
    pub presentation_index: usize,
    pub block_index: usize,
    pub restart_sync_word: u16,
    pub output_timing_16: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdRange {
    pub offset: usize,
    pub length: usize,
    pub major_sync: bool,
    /// 16-bit TrueHD AU input clock, read directly from the AU header.
    #[serde(default)]
    pub input_timing_16: Option<u16>,
    /// Parsed output-clock values carried by restart headers in this AU.
    #[serde(default)]
    pub restart_output_timings: Vec<TrueHdRestartTiming>,
    /// Branch point reported by truehdd's own parser, when it identifies one.
    #[serde(default)]
    pub parser_branch_advance_samples: Option<usize>,
    #[serde(default)]
    pub parser_branch_valid: Option<bool>,
    #[serde(default)]
    pub parser_branch_failed_conditions: Vec<String>,
    /// PTS of the PES payload containing the AU's first byte; not an AU-level PTS.
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    /// Decoded sample duration for presentation 0, when the AU parses and decodes.
    pub decoded_samples: Option<usize>,
    pub sample_rate_hz: Option<u32>,
    /// Cumulative decoded sample position in this extracted clip, not playlist time.
    pub presentation_sample_start: Option<u64>,
    pub pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: Option<i64>,
    /// How the AU timestamp was obtained: exact PES payload anchor or duration propagation.
    #[serde(default)]
    pub pts_provenance: Option<String>,
    #[serde(default)]
    pub pts_anchor_pes_index: Option<usize>,
    #[serde(default)]
    pub pts_anchor_elementary_offset: Option<u64>,
    #[serde(default)]
    pub pts_anchor_unwrapped_90khz: Option<i64>,
    /// Signed AU distance from the anchor AU (negative means back-propagated).
    #[serde(default)]
    pub pts_anchor_frame_delta: Option<i64>,
    /// Actual decoded first/last sample vectors and compact 64-sample local statistics.
    /// Kept in memory for selected splice diagnostics, omitted from split JSON.
    #[serde(skip)]
    pub pcm_first_sample: Option<[i32; 16]>,
    #[serde(skip)]
    pub pcm_last_sample: Option<[i32; 16]>,
    #[serde(skip)]
    pub pcm_head_local_peak_abs_delta: Option<i64>,
    #[serde(skip)]
    pub pcm_head_local_sum_squares: Option<u64>,
    #[serde(skip)]
    pub pcm_head_local_delta_count: usize,
    #[serde(skip)]
    pub pcm_tail_local_peak_abs_delta: Option<i64>,
    #[serde(skip)]
    pub pcm_tail_local_sum_squares: Option<u64>,
    #[serde(skip)]
    pub pcm_tail_local_delta_count: usize,
    #[serde(skip)]
    pub pcm_channel_count: Option<usize>,
}

/// Compact TrueHD metadata required to construct the playlist timeline and protect major-sync edges.
/// Parser/restart diagnostics are streamed separately and are not retained per AU in memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdTimelineFrame {
    pub offset: usize,
    pub length: usize,
    pub major_sync: bool,
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    pub pts_90khz_subticks: Option<i64>,
    pub duration_90khz_subticks: Option<i64>,
    pub pts_provenance: Option<String>,
    pub pts_anchor_pes_index: Option<usize>,
    pub pts_anchor_elementary_offset: Option<u64>,
    pub pts_anchor_unwrapped_90khz: Option<i64>,
    pub pts_anchor_frame_delta: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixedAudioInspection {
    pub truehd_access_units: Vec<TrueHdRange>,
    pub ac3_candidates: Vec<Ac3Candidate>,
    pub extractor_errors: usize,
    pub truehd_parse_errors: usize,
    pub truehd_decode_errors: usize,
    pub note: String,
}

/// Inspect a combined PID elementary payload using truehdd's validated AU extractor,
/// then look for header/length-valid AC-3 candidates outside those AU ranges.
///
/// This is deliberately an inspection API, not a corrected-track writer: the AC-3
/// candidate parser does not validate both AC-3 CRC regions, and the extractor's
/// AU sequence alone does not establish playlist splice selection or PTS timing.
pub fn inspect_mixed_payload(data: &[u8]) -> MixedAudioInspection {
    inspect_mixed_payload_with_pts(data, &[])
}

/// As above, additionally associates each AU start with the PTS of its containing PES.
pub fn inspect_mixed_payload_with_pts(data: &[u8], pes_segments: &[crate::PesSegment]) -> MixedAudioInspection {
    use truehd::process::extract::Extractor;

    let decoded_report = crate::inspect_truehd(data, "mixed-payload", 0).ok();
    let truehd_parse_errors = decoded_report.as_ref().map(|report| report.parse_errors).unwrap_or(0);
    let truehd_decode_errors = decoded_report.as_ref().map(|report| report.decode_errors).unwrap_or(0);
    let mut decoded_units = Vec::new();
    let mut sample_cursor = 0u64;
    if let Some(report) = decoded_report {
        for au in report.access_units {
            let start = sample_cursor;
            let sample_start = au.decoded_samples.map(|_| start);
            if let Some(samples) = au.decoded_samples {
                sample_cursor = sample_cursor.saturating_add(samples as u64);
            }
            decoded_units.push((au.source_offset, au.byte_len, au.decoded_samples, au.sample_rate, sample_start));
        }
    }

    let mut extractor = Extractor::default();
    extractor.push_bytes(data);
    let mut truehd_access_units = Vec::new();
    let mut extractor_errors = 0usize;
    for frame in extractor {
        match frame {
            Ok(frame) => truehd_access_units.push(TrueHdRange {
                offset: frame.offset as usize,
                length: frame.data.len(),
                major_sync: frame.is_major_sync(),
                input_timing_16: frame.data.get(2..4)
                    .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]])),
                restart_output_timings: Vec::new(),
                parser_branch_advance_samples: None,
                parser_branch_valid: None,
                parser_branch_failed_conditions: Vec::new(),
                containing_pes_pts_90khz: pes_segments.iter().find(|segment|
                    segment.elementary_start <= frame.offset && frame.offset < segment.elementary_end
                ).and_then(|segment| segment.pts_90khz),
                containing_pes_unwrapped_pts_90khz: pes_segments.iter().find(|segment|
                    segment.elementary_start <= frame.offset && frame.offset < segment.elementary_end
                ).and_then(|segment| segment.unwrapped_pts_90khz),
                decoded_samples: decoded_units.iter().find(|unit|
                    unit.0 == frame.offset && unit.1 == frame.data.len()
                ).and_then(|unit| unit.2),
                sample_rate_hz: decoded_units.iter().find(|unit|
                    unit.0 == frame.offset && unit.1 == frame.data.len()
                ).and_then(|unit| unit.3),
                presentation_sample_start: decoded_units.iter().find(|unit|
                    unit.0 == frame.offset && unit.1 == frame.data.len()
                ).and_then(|unit| unit.4),
                pts_90khz_subticks: None,
                duration_90khz_subticks: decoded_units.iter().find(|unit|
                    unit.0 == frame.offset && unit.1 == frame.data.len()
                ).and_then(|unit| match (unit.2, unit.3) {
                    (Some(samples), Some(rate)) => crate::frame_duration_90khz_subticks(samples as u32, rate).ok(),
                    _ => None,
                }),
                pts_provenance: None,
                pts_anchor_pes_index: None,
                pts_anchor_elementary_offset: None,
                pts_anchor_unwrapped_90khz: None,
                pts_anchor_frame_delta: None,
                pcm_first_sample: None,
                pcm_last_sample: None,
                pcm_head_local_peak_abs_delta: None,
                pcm_head_local_sum_squares: None,
                pcm_head_local_delta_count: 0,
                pcm_tail_local_peak_abs_delta: None,
                pcm_tail_local_sum_squares: None,
                pcm_tail_local_delta_count: 0,
                pcm_channel_count: None,
            }),
            Err(_) => extractor_errors += 1,
        }
    }
    let ranges: Vec<(usize, usize)> = truehd_access_units
        .iter()
        .map(|frame| (frame.offset, frame.offset.saturating_add(frame.length)))
        .collect();
    let ac3_candidates = find_ac3_candidates(data, &ranges);
    MixedAudioInspection {
        truehd_access_units,
        ac3_candidates,
        extractor_errors,
        truehd_parse_errors,
        truehd_decode_errors,
        note: "diagnostic only: mixed-stream resynchronisation may skip AUs; exact AU timestamps, playlist trimming and branch selection are not validated".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(fscod: u8, code: u8, bsid: u8) -> [u8; 8] {
        [0x0b, 0x77, 0, 0, (fscod << 6) | code, bsid << 3, 0, 0]
    }

    #[test]
    fn inspects_upstream_truehd_fixture_without_inventing_ac3_frames() {
        let report = inspect_mixed_payload(truehd::process::EXAMPLE_DATA);
        assert!(!report.truehd_access_units.is_empty());
        assert!(report.ac3_candidates.is_empty());
    }

    #[test]
    fn maps_au_to_containing_pes_pts_without_claiming_au_pts() {
        let segments = [crate::PesSegment {
            elementary_start: 0,
            elementary_end: truehd::process::EXAMPLE_DATA.len() as u64,
            pts_90khz: Some(90_000),
            unwrapped_pts_90khz: Some(90_000),
        }];
        let report = inspect_mixed_payload_with_pts(truehd::process::EXAMPLE_DATA, &segments);
        assert!(!report.truehd_access_units.is_empty());
        assert!(report.truehd_access_units.iter().all(|au|
            au.containing_pes_pts_90khz == Some(90_000)
                && au.containing_pes_unwrapped_pts_90khz == Some(90_000)
        ));
    }

    #[test]
    fn validates_ac3_crc_regions() {
        let mut frame = vec![0u8; 128];
        frame[..8].copy_from_slice(&header(0, 0, 8));
        let first_five_eighths = 80usize;
        let mut found_crc1 = false;
        for value in 0..=u16::MAX {
            frame[2..4].copy_from_slice(&value.to_be_bytes());
            if ac3_crc16(&frame[2..first_five_eighths]) == 0 {
                found_crc1 = true;
                break;
            }
        }
        assert!(found_crc1);
        let crc2 = ac3_crc16(&frame[first_five_eighths..126]);
        frame[126..128].copy_from_slice(&crc2.to_be_bytes());
        assert_eq!(validate_ac3_crc(&frame, 128), (true, true));
        frame[90] ^= 1;
        assert_eq!(validate_ac3_crc(&frame, 128).1, false);
    }

    #[test]
    fn parses_48khz_frame_size() {
        let h = parse_ac3_header(&header(0, 0, 8)).unwrap();
        assert_eq!(h.sample_rate_hz, 48_000);
        assert_eq!(h.frame_size_bytes, 128);
        assert_eq!(h.samples_per_frame, 1536);
    }

    #[test]
    fn parses_alternating_44100_frame_sizes() {
        assert_eq!(parse_ac3_header(&header(1, 8, 8)).unwrap().frame_size_bytes, 278);
        assert_eq!(parse_ac3_header(&header(1, 9, 8)).unwrap().frame_size_bytes, 280);
    }

    #[test]
    fn parses_32khz_frame_size() {
        let h = parse_ac3_header(&header(2, 0, 8)).unwrap();
        assert_eq!(h.sample_rate_hz, 32_000);
        assert_eq!(h.frame_size_bytes, 192);
    }

    #[test]
    fn rejects_reserved_and_eac3_headers() {
        assert!(parse_ac3_header(&header(3, 0, 8)).is_err());
        assert!(parse_ac3_header(&header(0, 38, 8)).is_err());
        assert!(parse_ac3_header(&header(0, 0, 11)).is_err());
    }

    #[test]
    fn ignores_candidates_inside_truehd_ranges() {
        let h = header(0, 0, 8);
        let mut bytes = vec![0u8; 256];
        bytes[32..40].copy_from_slice(&h);
        let candidates = find_ac3_candidates(&bytes, &[(0, 128)]);
        assert!(candidates.is_empty());
    }

    #[test]
    fn finds_only_complete_header_sized_candidate() {
        let h = header(0, 0, 8);
        let mut bytes = vec![0u8; 160];
        bytes[16..24].copy_from_slice(&h);
        let candidates = find_ac3_candidates(&bytes, &[]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].offset, 16);
        assert!(candidates[0].complete);
        assert!(!candidates[0].crc_valid());
    }

    #[test]
    fn ignores_candidate_whose_frame_overlaps_a_later_truehd_range() {
        let h = header(0, 0, 8);
        let mut bytes = vec![0u8; 256];
        bytes[16..24].copy_from_slice(&h);
        // The candidate starts before the AU, but its 128-byte frame would
        // overlap this AU. The range cursor must catch this too.
        let candidates = find_ac3_candidates(&bytes, &[(64, 96)]);
        assert!(candidates.is_empty());
    }

    #[test]
    fn handles_unsorted_truehd_ranges() {
        let h = header(0, 0, 8);
        let mut bytes = vec![0u8; 640];
        bytes[16..24].copy_from_slice(&h);
        bytes[400..408].copy_from_slice(&h);
        // The ranges are intentionally unsorted. Neither overlaps the
        // candidate frame at offset 400.
        let candidates = find_ac3_candidates(&bytes, &[(240, 280), (0, 128)]);
        assert_eq!(candidates.iter().map(|candidate| candidate.offset).collect::<Vec<_>>(), vec![400]);
    }
}


#[cfg(test)]
mod ac3_stream_scanner_tests {
    use super::*;

    fn valid_frame() -> Vec<u8> {
        let mut frame = vec![0u8; 128];
        frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 0, 0, 8 << 3, 0, 0]);
        let first_five_eighths = 80usize;
        let mut found = false;
        for value in 0..=u16::MAX {
            frame[2..4].copy_from_slice(&value.to_be_bytes());
            if ac3_crc16(&frame[2..first_five_eighths]) == 0 {
                found = true;
                break;
            }
        }
        assert!(found);
        let crc2 = ac3_crc16(&frame[first_five_eighths..126]);
        frame[126..128].copy_from_slice(&crc2.to_be_bytes());
        assert_eq!(validate_ac3_crc(&frame, 128), (true, true));
        frame
    }

    fn collect(mut scanner: Ac3StreamScanner, input: &[u8], chunk_size: usize)
        -> (Vec<(u64, Vec<u8>)>, Vec<Ac3Candidate>, Vec<Ac3Candidate>)
    {
        let mut runs = Vec::new();
        let mut frames = Vec::new();
        let mut candidates = Vec::new();
        for chunk in input.chunks(chunk_size) {
            let output = scanner.push_bytes(chunk);
            runs.extend(output.payload_runs);
            frames.extend(output.ac3_frames);
            candidates.extend(output.candidates);
        }
        let output = scanner.finish();
        runs.extend(output.payload_runs);
        frames.extend(output.ac3_frames);
        candidates.extend(output.candidates);
        let mut coalesced: Vec<(u64, Vec<u8>)> = Vec::new();
        for (offset, bytes) in runs {
            if let Some((previous_offset, previous_bytes)) = coalesced.last_mut() {
                if previous_offset.saturating_add(previous_bytes.len() as u64) == offset {
                    previous_bytes.extend_from_slice(&bytes);
                    continue;
                }
            }
            coalesced.push((offset, bytes));
        }
        (coalesced, frames, candidates)
    }

    #[test]
    fn scanner_releases_crc_valid_frame_bytes_incrementally() {
        let mut input = vec![0x55; 19];
        let frame = valid_frame();
        input.extend_from_slice(&frame);
        let mut scanner = Ac3StreamScanner::new();
        let output = scanner.push_bytes_with_frame_payloads(&input);
        assert_eq!(output.ac3_frame_payloads.len(), 1);
        assert_eq!(output.ac3_frame_payloads[0].0.offset, 19);
        assert_eq!(output.ac3_frame_payloads[0].1, frame);
        assert_eq!(output.ac3_frame_payloads[0].0.crc_valid(), true);
    }

    #[test]
    fn classification_is_independent_of_input_chunk_size_including_one_byte() {
        let mut input = vec![0x55; 19];
        let frame = valid_frame();
        input.extend_from_slice(&frame);
        input.extend_from_slice(&[0x33; 23]);

        let expected = collect(Ac3StreamScanner::new(), &input, input.len());
        for chunk_size in [1, 2, 7, 187, 4096] {
            let actual = collect(Ac3StreamScanner::new(), &input, chunk_size);
            assert_eq!(actual, expected, "different result for chunk size {chunk_size}");
        }
        assert_eq!(expected.1.len(), 1);
        assert_eq!(expected.1[0].offset, 19);
        assert!(expected.1[0].crc_valid());
        assert_eq!(expected.0, vec![(0, vec![0x55; 19]), (147, vec![0x33; 23])]);
    }

    #[test]
    fn incomplete_candidate_is_reported_and_its_bytes_are_preserved_at_eof() {
        let mut input = vec![0x44; 11];
        let frame = valid_frame();
        input.extend_from_slice(&frame[..37]);
        let (runs, frames, candidates) = collect(Ac3StreamScanner::new(), &input, 5);
        assert!(frames.is_empty());
        assert_eq!(candidates.len(), 1);
        assert!(!candidates[0].complete);
        assert_eq!(candidates[0].offset, 11);
        let recovered: Vec<u8> = runs.into_iter().flat_map(|(_, bytes)| bytes).collect();
        assert_eq!(recovered, input);
    }
}
