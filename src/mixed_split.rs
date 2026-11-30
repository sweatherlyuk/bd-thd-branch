//! Conservative per-clip splitting of mixed TrueHD + AC-3 elementary payloads.
//!
//! This is not playlist reconstruction: it does not trim MPLS intervals or select
//! branch AUs. It only separates CRC-valid AC-3 syncframes from a fully accounted
//! TrueHD AU sequence, failing closed on unknown bytes or parser resynchronisation.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    audio_split::{find_ac3_candidates, Ac3Candidate, TrueHdRange},
    inspect_truehd, PesSegment,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixedClipSplitReport {
    pub truehd_access_units: Vec<TrueHdRange>,
    pub ac3_frames: Vec<Ac3Candidate>,
    pub extractor_errors: usize,
    pub truehd_parse_errors: usize,
    pub truehd_decode_errors: usize,
    pub timestamp_prefix_bytes: usize,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct MixedClipSplit {
    pub truehd_bytes: Vec<u8>,
    pub ac3_bytes: Vec<u8>,
    pub report: MixedClipSplitReport,
}

#[derive(Debug, Clone, Copy)]
struct KeptRun {
    filtered_start: usize,
    original_start: usize,
    length: usize,
}

fn pes_timing(segments: &[PesSegment], offset: usize) -> (Option<u64>, Option<i64>) {
    segments
        .iter()
        .find(|segment| {
            segment.elementary_start <= offset as u64
                && (offset as u64) < segment.elementary_end
        })
        .map(|segment| (segment.pts_90khz, segment.unwrapped_pts_90khz))
        .unwrap_or((None, None))
}

fn append_kept(
    source: &[u8],
    start: usize,
    end: usize,
    filtered: &mut Vec<u8>,
    runs: &mut Vec<KeptRun>,
) {
    if start >= end {
        return;
    }
    let filtered_start = filtered.len();
    filtered.extend_from_slice(&source[start..end]);
    runs.push(KeptRun {
        filtered_start,
        original_start: start,
        length: end - start,
    });
}

fn original_offset(runs: &[KeptRun], filtered_offset: usize) -> Option<usize> {
    runs.iter()
        .find(|run| {
            run.filtered_start <= filtered_offset
                && filtered_offset < run.filtered_start + run.length
        })
        .map(|run| run.original_start + filtered_offset - run.filtered_start)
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
    use truehd::process::extract::Extractor;

    let candidates = find_ac3_candidates(data, &[]);
    let mut valid_ac3: Vec<Ac3Candidate> = candidates
        .into_iter()
        .filter(Ac3Candidate::crc_valid)
        .collect();
    valid_ac3.sort_by_key(|candidate| candidate.offset);

    let mut filtered = Vec::with_capacity(data.len());
    let mut runs = Vec::new();
    let mut ac3_bytes = Vec::new();
    let mut ac3_frames = Vec::with_capacity(valid_ac3.len());
    let mut source_cursor = 0usize;

    for mut candidate in valid_ac3 {
        let end = candidate
            .offset
            .checked_add(candidate.header.frame_size_bytes)
            .context("AC-3 frame end overflow")?;
        ensure!(candidate.offset >= source_cursor, "overlapping AC-3 candidates");
        ensure!(end <= data.len(), "AC-3 candidate exceeds source payload");
        append_kept(data, source_cursor, candidate.offset, &mut filtered, &mut runs);
        let (pts, unwrapped) = pes_timing(pes_segments, candidate.offset);
        candidate.containing_pes_pts_90khz = pts;
        candidate.containing_pes_unwrapped_pts_90khz = unwrapped;
        ac3_bytes.extend_from_slice(&data[candidate.offset..end]);
        ac3_frames.push(candidate);
        source_cursor = end;
    }
    append_kept(data, source_cursor, data.len(), &mut filtered, &mut runs);

    let timestamp_prefix_bytes = if filtered.len() >= 16
        && filtered[0] == 0x01
        && filtered[1] == 0x10
        && filtered[14] == 0x80
        && filtered[15] == 0
    {
        16
    } else {
        0
    };

    let decoded = inspect_truehd(&filtered, "mixed-clip-filtered", 0)
        .context("inspecting the AC-3-filtered TrueHD payload")?;
    ensure!(
        decoded.parse_errors == 0,
        "TrueHD parser reported {} errors after AC-3 separation; refusing to write clip tracks",
        decoded.parse_errors
    );

    let mut decoded_units = Vec::new();
    let mut sample_cursor = 0u64;
    for au in &decoded.access_units {
        let sample_start = au.decoded_samples.map(|_| sample_cursor);
        if let Some(samples) = au.decoded_samples {
            sample_cursor = sample_cursor.saturating_add(samples as u64);
        }
        decoded_units.push((
            au.source_offset as usize,
            au.byte_len,
            au.decoded_samples,
            au.sample_rate,
            sample_start,
        ));
    }

    let mut extractor = Extractor::default();
    extractor.push_bytes(&filtered);
    let mut truehd_bytes = Vec::new();
    let mut truehd_access_units = Vec::new();
    let mut extractor_errors = 0usize;
    let mut expected_filtered_offset = timestamp_prefix_bytes;

    for extracted in extractor {
        let frame = match extracted {
            Ok(frame) => frame,
            Err(_) => {
                extractor_errors += 1;
                continue;
            }
        };
        let filtered_start = frame.offset as usize;
        let filtered_end = filtered_start
            .checked_add(frame.data.len())
            .context("TrueHD AU end overflow")?;
        ensure!(
            filtered_start == expected_filtered_offset,
            "unclassified bytes between TrueHD AUs at filtered offset {expected_filtered_offset}"
        );
        ensure!(filtered_end <= filtered.len(), "TrueHD AU exceeds filtered payload");

        let source_start = original_offset(&runs, filtered_start)
            .context("cannot map TrueHD AU start back to source payload")?;
        let source_last = original_offset(&runs, filtered_end - 1)
            .context("cannot map TrueHD AU end back to source payload")?;
        ensure!(
            source_last + 1 - source_start == frame.data.len(),
            "an AC-3 frame was removed from inside a TrueHD AU; refusing to split"
        );

        let (pts, unwrapped_pts) = pes_timing(pes_segments, source_start);
        let decoded_unit = decoded_units
            .iter()
            .find(|unit| unit.0 == filtered_start && unit.1 == frame.data.len());
        truehd_access_units.push(TrueHdRange {
            offset: source_start,
            length: frame.data.len(),
            major_sync: frame.is_major_sync(),
            containing_pes_pts_90khz: pts,
            containing_pes_unwrapped_pts_90khz: unwrapped_pts,
            decoded_samples: decoded_unit.and_then(|unit| unit.2),
            sample_rate_hz: decoded_unit.and_then(|unit| unit.3),
            presentation_sample_start: decoded_unit.and_then(|unit| unit.4),
        });
        truehd_bytes.extend_from_slice(&frame.data);
        expected_filtered_offset = filtered_end;
    }

    ensure!(extractor_errors == 0, "TrueHD extractor reported {extractor_errors} errors");
    ensure!(!truehd_access_units.is_empty(), "no TrueHD access units were extracted");
    ensure!(
        expected_filtered_offset == filtered.len(),
        "{} trailing/unclassified bytes remain after the final TrueHD AU",
        filtered.len().saturating_sub(expected_filtered_offset)
    );

    let truehd_ranges: Vec<(usize, usize)> = truehd_access_units
        .iter()
        .map(|au| (au.offset, au.offset + au.length))
        .collect();
    let valid_offsets: std::collections::HashSet<usize> =
        ac3_frames.iter().map(|frame| frame.offset).collect();
    let unresolved = find_ac3_candidates(data, &truehd_ranges)
        .into_iter()
        .filter(|candidate| !valid_offsets.contains(&candidate.offset))
        .collect::<Vec<_>>();
    ensure!(
        unresolved.is_empty(),
        "{} unclassified AC-3-like candidates remain outside the TrueHD AUs",
        unresolved.len()
    );

    Ok(MixedClipSplit {
        truehd_bytes,
        ac3_bytes,
        report: MixedClipSplitReport {
            truehd_access_units,
            ac3_frames,
            extractor_errors,
            truehd_parse_errors: decoded.parse_errors,
            truehd_decode_errors: decoded.decode_errors,
            timestamp_prefix_bytes,
            note: "per-clip elementary-stream separation only; not MPLS-trimmed or branch-corrected".to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn splits_synthetic_interleaved_core_without_losing_truehd_aus() {
        let source = truehd::process::EXAMPLE_DATA;
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&source[..100]);
        let ac3_offset = mixed.len();
        mixed.extend_from_slice(&valid_ac3_frame());
        mixed.extend_from_slice(&source[100..]);

        let segments = [PesSegment {
            elementary_start: 0,
            elementary_end: mixed.len() as u64,
            pts_90khz: Some(90_000),
            unwrapped_pts_90khz: Some(90_000),
        }];
        let split = split_mixed_clip(&mixed, &segments).unwrap();
        assert_eq!(split.truehd_bytes, source[16..]);
        assert_eq!(split.ac3_bytes, valid_ac3_frame());
        assert_eq!(split.report.truehd_access_units.len(), 2);
        assert_eq!(split.report.ac3_frames.len(), 1);
        assert_eq!(split.report.ac3_frames[0].offset, ac3_offset);
        assert_eq!(split.report.ac3_frames[0].containing_pes_pts_90khz, Some(90_000));
    }
}
