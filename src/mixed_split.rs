//! Conservative per-clip splitting of mixed TrueHD + AC-3 elementary payloads.
//!
//! This is not playlist reconstruction: it does not trim MPLS intervals or select
//! branch AUs. It only separates CRC-valid AC-3 syncframes from a fully accounted
//! TrueHD AU sequence, failing closed on unknown bytes or parser resynchronisation.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    audio_split::{find_ac3_candidates, Ac3Candidate, TrueHdRange},
    frame_duration_90khz_subticks, inspect_truehd, PesSegment,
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

fn assign_frame_pts(
    offsets: &[usize],
    durations: &[Option<i64>],
    segments: &[PesSegment],
    initial_prefix_bytes: usize,
) -> Result<Vec<Option<i64>>> {
    ensure!(offsets.len() == durations.len(), "frame offset/duration arrays differ in length");
    let mut result = Vec::with_capacity(offsets.len());
    let mut next_pts: Option<i128> = None;
    for (&offset, &duration) in offsets.iter().zip(durations) {
        if let Some(anchor) = segments.iter().find(|segment|
            (segment.elementary_start == offset as u64
                || (segment.elementary_start == 0
                    && initial_prefix_bytes > 0
                    && initial_prefix_bytes as u64 == offset as u64))
                && segment.unwrapped_pts_90khz.is_some()
        ) {
            next_pts = anchor.unwrapped_pts_90khz.map(|pts|
                i128::from(pts) * i128::from(crate::PTS_SUBTICKS_PER_TICK)
            );
        }
        let current = next_pts;
        result.push(match current {
            Some(value) => Some(i64::try_from(value)
                .map_err(|_| anyhow::anyhow!("frame PTS exceeds signed 64-bit sub-tick range"))?),
            None => None,
        });
        next_pts = match (current, duration) {
            (Some(value), Some(duration)) => Some(value + i128::from(duration)),
            _ => None,
        };
    }
    if let Some(first_anchor) = result.iter().position(Option::is_some) {
        for index in (0..first_anchor).rev() {
            let Some(next_pts) = result[index + 1] else { break };
            let Some(duration) = durations[index] else { break };
            let previous = i128::from(next_pts) - i128::from(duration);
            result[index] = Some(i64::try_from(previous)
                .map_err(|_| anyhow::anyhow!("back-propagated frame PTS exceeds signed 64-bit sub-tick range"))?);
        }
    }
    Ok(result)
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
            pts_90khz_subticks: None,
            duration_90khz_subticks: decoded_unit.and_then(|unit| match (unit.2, unit.3) {
                (Some(samples), Some(rate)) => frame_duration_90khz_subticks(samples as u32, rate).ok(),
                _ => None,
            }),
        });
        truehd_bytes.extend_from_slice(&frame.data);
        expected_filtered_offset = filtered_end;
    }

    ensure!(!truehd_access_units.is_empty(), "no TrueHD access units were extracted");
    ensure!(
        expected_filtered_offset == filtered.len(),
        "{} trailing/unclassified bytes remain after the final TrueHD AU",
        filtered.len().saturating_sub(expected_filtered_offset)
    );

    let truehd_offsets: Vec<usize> = truehd_access_units.iter().map(|frame| frame.offset).collect();
    let truehd_durations: Vec<Option<i64>> = truehd_access_units.iter()
        .map(|frame| frame.duration_90khz_subticks).collect();
    let truehd_pts = assign_frame_pts(&truehd_offsets, &truehd_durations, pes_segments, timestamp_prefix_bytes)?;
    for (frame, pts) in truehd_access_units.iter_mut().zip(truehd_pts) {
        frame.pts_90khz_subticks = pts;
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
    for (frame, pts) in ac3_frames.iter_mut().zip(ac3_pts) {
        frame.pts_90khz_subticks = pts;
    }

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
            note: "per-clip separation only; PTS is anchored only when a frame starts exactly at a PES payload boundary (or the recognized initial TrueHD timestamp prefix), then propagated forward/backward by exact frame duration; conflicting anchors are rejected by the timeline builder; not MPLS-trimmed or branch-corrected".to_string(),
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
        ).unwrap();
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
        ).unwrap();
        assert_eq!(pts, vec![
            Some(90_000 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_075 * crate::PTS_SUBTICKS_PER_TICK),
            Some(90_150 * crate::PTS_SUBTICKS_PER_TICK),
        ]);
    }

    #[test]
    fn leaves_unanchored_frames_without_guessed_timestamps() {
        let pts = assign_frame_pts(&[10, 20], &[Some(100), Some(100)], &[], 0).unwrap();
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
        assert_eq!(split.truehd_bytes, &source[16..]);
        assert_eq!(split.ac3_bytes, valid_ac3_frame());
        assert_eq!(split.report.truehd_access_units.len(), 1);
        assert_eq!(split.report.ac3_frames.len(), 1);
        assert_eq!(split.report.ac3_frames[0].offset, ac3_offset);
        assert_eq!(split.report.truehd_access_units[0].pts_90khz_subticks, Some(90_000 * crate::PTS_SUBTICKS_PER_TICK));
        assert_eq!(split.report.ac3_frames[0].containing_pes_pts_90khz, Some(90_000));
    }
}
