//! Diagnostics for the internal 16-bit TrueHD input/output clocks.
//!
//! This module reports parsed bitstream clock values and modular arithmetic only.
//! It does not change playlist AU selection or rewrite any TrueHD timing field.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, io::{BufRead, BufWriter, Write}, path::Path};

use crate::{audio_split::TrueHdRange, DiscPlayItemReport, PlayItemAudioTimeline, PlaylistFrameSelectionPlan};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdInternalAuTiming {
    pub play_item_index: usize,
    pub clip_id: String,
    pub access_unit_index: usize,
    pub source_offset: usize,
    pub byte_length: usize,
    pub major_sync: bool,
    pub input_timing_16: Option<u16>,
    pub input_delta_mod_65536: Option<u16>,
    pub expected_input_delta_samples: Option<usize>,
    pub input_delta_minus_expected_samples: Option<i32>,
    pub decoded_samples: Option<usize>,
    pub sample_rate_hz: Option<u32>,
    pub major_sync_output_timing_16: Option<u16>,
    pub samples_since_major_sync: Option<u64>,
    pub expected_output_timing_16: Option<u16>,
    /// Whether the effective clock is explicit in a restart header or inferred from the preceding major-sync AU.
    pub effective_output_timing_source: String,
    pub expected_output_minus_input_mod_65536: Option<u16>,
    pub restart_output_timings: Vec<crate::audio_split::TrueHdRestartTiming>,
    pub restart_output_delta_mod_65536: Vec<Option<u16>>,
    pub restart_output_delta_from_expected: Vec<Option<i32>>,
    pub parser_branch_advance_samples: Option<usize>,
    pub parser_branch_valid: Option<bool>,
    pub parser_branch_failed_conditions: Vec<String>,
    pub branch_point_candidate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdInternalPlayItemTiming {
    pub play_item_index: usize,
    pub clip_id: String,
    pub access_units: Vec<TrueHdInternalAuTiming>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdInternalBoundaryTiming {
    pub outgoing_play_item: usize,
    pub incoming_play_item: usize,
    pub outgoing_clip_id: String,
    pub incoming_clip_id: String,
    pub outgoing_previous_au_index: Option<usize>,
    pub outgoing_previous_input_timing_16: Option<u16>,
    pub outgoing_previous_expected_output_timing_16: Option<u16>,
    pub previous_offset_samples_mod_65536: Option<u16>,
    pub outgoing_last_au_index: Option<usize>,
    pub outgoing_last_input_timing_16: Option<u16>,
    pub outgoing_last_output_timing_16: Option<u16>,
    pub outgoing_last_duration_samples: Option<usize>,
    pub incoming_first_au_index: Option<usize>,
    pub incoming_first_input_timing_16: Option<u16>,
    /// Explicit restart-header value, if the incoming AU contains one.
    pub incoming_first_output_timing_16: Option<u16>,
    /// Effective output clock, including inference for minor-sync AUs.
    pub incoming_first_effective_output_timing_16: Option<u16>,
    pub incoming_first_duration_samples: Option<usize>,
    pub input_timing_delta_mod_65536: Option<u16>,
    /// Signed modular distance from outgoing to incoming output-clock start.
    pub output_start_delta_samples_signed: Option<i32>,
    /// Number of decoded samples covered by both output intervals.
    pub output_interval_overlap_samples: Option<usize>,
    /// Candidate relation only; never an AU-selection decision.
    pub output_interval_relation: String,
    pub incoming_offset_samples: Option<i64>,
    pub previous_minus_incoming_offset_samples: Option<i64>,
    pub estimated_carried_bytes: Option<u64>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdInternalTimingReport {
    pub note: String,
    pub clock_width_bits: u8,
    pub play_items: Vec<TrueHdInternalPlayItemTiming>,
    pub boundaries: Vec<TrueHdInternalBoundaryTiming>,
}

fn signed_modular_delta(actual: u16, expected: u16) -> i32 {
    i32::from(actual.wrapping_sub(expected) as i16)
}

/// Compare two short sample intervals on the 16-bit TrueHD output-clock ring.
/// This is deliberately a diagnostic relation, not proof that the clips share
/// a clock epoch and not a duplicate-content decision.
fn compare_output_intervals(
    outgoing: Option<&TrueHdInternalAuTiming>,
    incoming: Option<&TrueHdInternalAuTiming>,
) -> (Option<i32>, Option<usize>, String) {
    let (Some(outgoing), Some(incoming)) = (outgoing, incoming) else {
        return (None, None, "boundary_au_unavailable".to_owned());
    };
    let consistent = |au: &TrueHdInternalAuTiming| {
        au.restart_output_timings.iter().all(|header|
            Some(header.output_timing_16) == au.expected_output_timing_16)
    };
    if !consistent(outgoing) || !consistent(incoming) {
        return (None, None, "restart_output_timing_inconsistent".to_owned());
    }
    let (Some(out_start), Some(in_start)) =
        (outgoing.expected_output_timing_16, incoming.expected_output_timing_16)
    else {
        return (None, None, "output_clock_unavailable".to_owned());
    };
    let (Some(out_rate), Some(in_rate)) =
        (outgoing.sample_rate_hz, incoming.sample_rate_hz)
    else {
        return (None, None, "sample_rate_unavailable".to_owned());
    };
    if out_rate != in_rate {
        return (None, None, "sample_rate_mismatch".to_owned());
    }
    let (Some(out_duration), Some(in_duration)) =
        (outgoing.decoded_samples, incoming.decoded_samples)
    else {
        return (None, None, "decoded_duration_unavailable".to_owned());
    };
    // A 16-bit modular clock cannot establish interval direction at or beyond
    // half its range. Real TrueHD AUs should be much shorter than this bound.
    if out_duration >= 32768 || in_duration >= 32768 {
        return (None, None, "duration_exceeds_unambiguous_clock_range".to_owned());
    }
    let delta = signed_modular_delta(in_start, out_start);
    if delta == -32768 {
        return (None, None, "output_clock_delta_ambiguous_half_wrap".to_owned());
    }
    let overlap = if delta >= 0 {
        out_duration.saturating_sub(delta as usize).min(in_duration)
    } else {
        in_duration.saturating_sub((-delta) as usize).min(out_duration)
    };
    let relation = if delta == 0 && out_duration == in_duration {
        "same_output_interval"
    } else if delta == 0 {
        "same_output_start_different_duration"
    } else if overlap > 0 {
        "partial_output_interval_overlap"
    } else {
        "disjoint_output_intervals"
    };
    (Some(delta), Some(overlap), relation.to_owned())
}

#[derive(Default)]
struct ClockState {
    previous_input: Option<u16>,
    previous_samples: Option<usize>,
    major_sync_output: Option<u16>,
    samples_since_major_sync: Option<u64>,
}

/// Streaming compact-mode capture. Clock progression sees every extracted AU,
/// while only the first/last two AUs that survive the exact IN/OUT window are
/// retained for the boundary report. This replaces the per-AU scratch spool
/// used by the normal --truehd-internal-timing mode.
#[derive(Default)]
struct ItemEdgeCapture {
    start_candidate: Option<TrueHdInternalAuTiming>,
    started: bool,
    ended: bool,
    first: Vec<TrueHdInternalAuTiming>,
    last: VecDeque<TrueHdInternalAuTiming>,
}

impl ItemEdgeCapture {
    fn push_eligible(&mut self, record: TrueHdInternalAuTiming) {
        if self.first.len() < 2 { self.first.push(record.clone()); }
        if self.last.len() == 2 { self.last.pop_front(); }
        self.last.push_back(record);
    }

    fn into_records(self) -> Vec<TrueHdInternalAuTiming> {
        let mut records = self.first;
        for record in self.last {
            if !records.iter().any(|existing| existing.access_unit_index == record.access_unit_index) {
                records.push(record);
            }
        }
        records.sort_by_key(|record| record.access_unit_index);
        records
    }
}

pub struct TrueHdInternalTimingCapture {
    states: Vec<ClockState>,
    items: Vec<ItemEdgeCapture>,
}

impl TrueHdInternalTimingCapture {
    pub fn new(item_count: usize) -> Self {
        Self {
            states: (0..item_count).map(|_| ClockState::default()).collect(),
            items: (0..item_count).map(|_| ItemEdgeCapture::default()).collect(),
        }
    }

    /// Observe every AU in extraction order. local_pts uses the same PlayItem-
    /// local clock as the playlist writer's IN/OUT window, allowing the capture
    /// to mirror its start-candidate and end-of-window rules without retaining
    /// the untrimmed prefix/suffix metadata.
    pub fn observe(
        &mut self,
        item: &DiscPlayItemReport,
        au_index: usize,
        au: TrueHdRange,
        local_pts: i64,
    ) -> Result<()> {
        let slot = item.index.checked_sub(1).context("invalid one-based PlayItem index for TrueHD timing capture")?;
        let state = self.states.get_mut(slot).context("TrueHD timing capture PlayItem is out of range")?;
        let edges = self.items.get_mut(slot).context("TrueHD timing edge capture PlayItem is out of range")?;
        let record = build_au_timing(item, au_index, au, state);
        let in_pts = i128::from(item.in_time_45khz) * 2 * i128::from(crate::PTS_SUBTICKS_PER_TICK);
        let out_pts = i128::from(item.out_time_45khz) * 2 * i128::from(crate::PTS_SUBTICKS_PER_TICK);
        let pts = i128::from(local_pts);

        if !edges.started {
            if pts <= in_pts {
                // The playlist writer replaces this candidate with each later
                // frame at/before IN; only the final such AU is retained.
                edges.start_candidate = Some(record);
            } else {
                edges.started = true;
                if let Some(candidate) = edges.start_candidate.take() {
                    edges.push_eligible(candidate);
                }
                if pts <= out_pts {
                    edges.push_eligible(record);
                } else {
                    edges.ended = true;
                }
            }
        } else if !edges.ended {
            if pts <= out_pts {
                edges.push_eligible(record);
            } else {
                edges.ended = true;
            }
        }
        Ok(())
    }

    pub fn into_edge_records(self) -> Vec<Vec<TrueHdInternalAuTiming>> {
        self.items.into_iter().map(ItemEdgeCapture::into_records).collect()
    }
}

fn build_au_timing(
    item: &DiscPlayItemReport,
    index: usize,
    au: TrueHdRange,
    state: &mut ClockState,
) -> TrueHdInternalAuTiming {
    let input_delta = au.input_timing_16.zip(state.previous_input)
        .map(|(current, previous)| current.wrapping_sub(previous));
    let input_delta_minus_expected = input_delta.zip(state.previous_samples)
        .map(|(actual, expected)| signed_modular_delta(actual, expected as u16));

    if au.major_sync {
        state.major_sync_output = au.restart_output_timings.first().map(|value| value.output_timing_16);
        state.samples_since_major_sync = Some(0);
    }

    let expected_output = state.major_sync_output.zip(state.samples_since_major_sync)
        .map(|(base, elapsed)| base.wrapping_add(elapsed as u16));
    let output_minus_input = expected_output.zip(au.input_timing_16)
        .map(|(output, input)| output.wrapping_sub(input));
    let restart_deltas_mod: Vec<Option<u16>> = au.restart_output_timings.iter()
        .map(|value| expected_output.map(|expected| value.output_timing_16.wrapping_sub(expected)))
        .collect();
    let restart_deltas: Vec<Option<i32>> = restart_deltas_mod.iter()
        .map(|delta| delta.map(|value| i32::from(value as i16)))
        .collect();
    let branch_point_candidate = restart_deltas_mod.iter().flatten().any(|delta| *delta != 0);

    let record = TrueHdInternalAuTiming {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        access_unit_index: index,
        source_offset: au.offset,
        byte_length: au.length,
        major_sync: au.major_sync,
        input_timing_16: au.input_timing_16,
        input_delta_mod_65536: input_delta,
        expected_input_delta_samples: state.previous_samples,
        input_delta_minus_expected_samples: input_delta_minus_expected,
        decoded_samples: au.decoded_samples,
        sample_rate_hz: au.sample_rate_hz,
        major_sync_output_timing_16: state.major_sync_output,
        samples_since_major_sync: state.samples_since_major_sync,
        expected_output_timing_16: expected_output,
        effective_output_timing_source: if expected_output.is_none() {
            "unavailable".to_owned()
        } else if au.major_sync && !au.restart_output_timings.is_empty() {
            "explicit_restart_header".to_owned()
        } else {
            "inferred_from_preceding_major_sync".to_owned()
        },
        expected_output_minus_input_mod_65536: output_minus_input,
        restart_output_timings: au.restart_output_timings,
        restart_output_delta_mod_65536: restart_deltas_mod,
        restart_output_delta_from_expected: restart_deltas,
        parser_branch_advance_samples: au.parser_branch_advance_samples,
        parser_branch_valid: au.parser_branch_valid,
        parser_branch_failed_conditions: au.parser_branch_failed_conditions,
        branch_point_candidate,
    };

    state.previous_input = au.input_timing_16;
    state.previous_samples = au.decoded_samples;
    if state.samples_since_major_sync.is_some() {
        if let Some(samples) = au.decoded_samples {
            if let Some(elapsed) = state.samples_since_major_sync.as_mut() {
                *elapsed = elapsed.saturating_add(samples as u64);
            }
        } else {
            // Without this AU's decoded duration, the sample clock cannot be
            // advanced reliably until the next major sync establishes a base.
            state.samples_since_major_sync = None;
        }
    }
    record
}

fn build_item(
    item: &DiscPlayItemReport,
    ranges: Vec<TrueHdRange>,
) -> TrueHdInternalPlayItemTiming {
    let mut state = ClockState::default();
    let access_units = ranges.into_iter().enumerate()
        .map(|(index, au)| build_au_timing(item, index, au, &mut state))
        .collect();
    TrueHdInternalPlayItemTiming {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        access_units,
    }
}

fn find_au<'a>(
    item: &'a TrueHdInternalPlayItemTiming,
    timeline: &PlayItemAudioTimeline,
    frame_index: usize,
) -> Option<&'a TrueHdInternalAuTiming> {
    let source_offset = timeline.frames.get(frame_index)?.source_offset;
    item.access_units.iter().find(|au| au.source_offset as u64 == source_offset)
}

fn build_boundary(
    outgoing: &TrueHdInternalPlayItemTiming,
    incoming: &TrueHdInternalPlayItemTiming,
    outgoing_timeline: &PlayItemAudioTimeline,
    incoming_timeline: &PlayItemAudioTimeline,
    outgoing_index: usize,
    incoming_index: usize,
) -> TrueHdInternalBoundaryTiming {
    let outgoing_previous_index = outgoing_timeline.frames.len().checked_sub(2);
    let outgoing_previous = outgoing_previous_index
        .and_then(|index| find_au(outgoing, outgoing_timeline, index));
    let outgoing_last_index = outgoing_timeline.frames.len().checked_sub(1);
    let outgoing_last = outgoing_last_index
        .and_then(|index| find_au(outgoing, outgoing_timeline, index));
    let incoming_first = (!incoming_timeline.frames.is_empty())
        .then(|| find_au(incoming, incoming_timeline, 0))
        .flatten();

    let previous_offset = outgoing_previous
        .and_then(|au| au.expected_output_minus_input_mod_65536);
    let incoming_input = incoming_first.and_then(|au| au.input_timing_16);
    let incoming_output = incoming_first
        .and_then(|au| au.restart_output_timings.first())
        .map(|header| header.output_timing_16);
    let incoming_samples = incoming_first.and_then(|au| au.decoded_samples);
    let incoming_effective_output = incoming_first.and_then(|au| au.expected_output_timing_16);
    let outgoing_effective_output = outgoing_last.and_then(|au| au.expected_output_timing_16);
    let input_delta = outgoing_last.and_then(|out| out.input_timing_16)
        .zip(incoming_input)
        .map(|(out, input)| input.wrapping_sub(out));
    let (output_delta, output_overlap, output_relation) =
        compare_output_intervals(outgoing_last, incoming_first);
    // Media3's MAT-packer analysis expresses this as
    // (branch output clock - one AU duration - branch input clock).
    // Subtracting input from output in the 16-bit clock domain first preserves
    // rollover; the AU duration is then removed in the unwrapped sample domain.
    let incoming_offset = incoming_output.zip(incoming_input).zip(incoming_samples)
        .map(|((output, input), samples)| i64::from(output.wrapping_sub(input)) - samples as i64);
    let difference = previous_offset.zip(incoming_offset)
        .map(|(previous, incoming)| i64::from(previous) - incoming);
    let carried_bytes = difference.map(|value| value.max(0) as u64 * 64);

    let status = if outgoing_previous.is_none() || incoming_first.is_none() {
        "insufficient_boundary_aus"
    } else if previous_offset.is_none() || incoming_offset.is_none() {
        "internal_clock_fields_unavailable"
    } else {
        "measured_modular_clock_offsets"
    };

    TrueHdInternalBoundaryTiming {
        outgoing_play_item: outgoing_index + 1,
        incoming_play_item: incoming_index + 1,
        outgoing_clip_id: outgoing.clip_id.clone(),
        incoming_clip_id: incoming.clip_id.clone(),
        outgoing_previous_au_index: outgoing_previous.map(|au| au.access_unit_index),
        outgoing_previous_input_timing_16: outgoing_previous.and_then(|au| au.input_timing_16),
        outgoing_previous_expected_output_timing_16: outgoing_previous.and_then(|au| au.expected_output_timing_16),
        previous_offset_samples_mod_65536: previous_offset,
        outgoing_last_au_index: outgoing_last.map(|au| au.access_unit_index),
        outgoing_last_input_timing_16: outgoing_last.and_then(|au| au.input_timing_16),
        outgoing_last_output_timing_16: outgoing_effective_output,
        outgoing_last_duration_samples: outgoing_last.and_then(|au| au.decoded_samples),
        incoming_first_au_index: incoming_first.map(|au| au.access_unit_index),
        incoming_first_input_timing_16: incoming_input,
        incoming_first_output_timing_16: incoming_output,
        incoming_first_effective_output_timing_16: incoming_effective_output,
        incoming_first_duration_samples: incoming_samples,
        input_timing_delta_mod_65536: input_delta,
        output_start_delta_samples_signed: output_delta,
        output_interval_overlap_samples: output_overlap,
        output_interval_relation: output_relation,
        incoming_offset_samples: incoming_offset,
        previous_minus_incoming_offset_samples: difference,
        estimated_carried_bytes: carried_bytes,
        status: status.to_owned(),
    }
}

pub fn build(
    items: &[DiscPlayItemReport],
    ranges: Vec<Vec<TrueHdRange>>,
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
) -> Result<TrueHdInternalTimingReport> {
    anyhow::ensure!(items.len() == ranges.len(), "TrueHD internal timing item/range counts differ");
    anyhow::ensure!(items.len() == timelines.len(), "TrueHD internal timing item/timeline counts differ");
    let play_items: Vec<_> = items.iter().zip(ranges)
        .map(|(item, values)| build_item(item, values)).collect();

    let mut boundaries = Vec::with_capacity(plan.connections.len());
    for connection in &plan.connections {
        let outgoing_index = connection.outgoing_play_item.checked_sub(1)
            .context("invalid outgoing PlayItem in TrueHD internal timing connection")?;
        let incoming_index = connection.incoming_play_item.checked_sub(1)
            .context("invalid incoming PlayItem in TrueHD internal timing connection")?;
        boundaries.push(build_boundary(
            play_items.get(outgoing_index).context("outgoing internal timing item missing")?,
            play_items.get(incoming_index).context("incoming internal timing item missing")?,
            timelines.get(outgoing_index).context("outgoing internal timing timeline missing")?,
            timelines.get(incoming_index).context("incoming internal timing timeline missing")?,
            outgoing_index,
            incoming_index,
        ));
    }

    Ok(TrueHdInternalTimingReport {
        note: "Raw 16-bit TrueHD AU input_timing and restart-header output_timing values, with modular deltas and decoded-sample progression since each clip's preceding major sync. Minor-sync output clocks are inferred from the preceding major-sync output clock plus decoded samples. Boundary output intervals compare the outgoing final AU with the incoming first AU on the 16-bit modular clock; this is only a candidate relation because independently encoded clip clock epochs may not be comparable. Same/overlapping output intervals do not prove duplicate PCM and never control AU selection. The truehdd parser's own branch-point advance and buffer-condition results are recorded separately. The legacy boundary offsets implement the observed Media3 MAT-packer diagnostic arithmetic and are not a normative Blu-ray or Dolby requirement.".to_owned(),
        clock_width_bits: 16,
        play_items,
        boundaries,
    })
}

const INTERNAL_TIMING_NOTE: &str = "Raw 16-bit TrueHD AU input_timing and restart-header output_timing values, with minor-sync output clocks inferred from major-sync output clock plus decoded samples. Boundary output intervals compare the outgoing final AU with the incoming first AU on the 16-bit modular clock; this is only a candidate relation because independently encoded clip clock epochs may not be comparable. Same/overlapping output intervals do not prove duplicate PCM and never control AU selection. The truehdd parser's own branch-point advance and buffer-condition results are recorded separately. Legacy boundary offsets implement observed Media3 MAT-packer diagnostic arithmetic, not a normative Blu-ray or Dolby requirement.";

fn csv_json_field<T: Serialize>(value: &T) -> Result<String> {
    let json = serde_json::to_string(value)?;
    Ok(format!("\"{}\"", json.replace('"', "\"\"")))
}

/// Emit one CSV row per access unit. Restart headers are represented as JSON
/// arrays in dedicated columns so a major-sync AU with several restart headers
/// does not appear as several duplicate AU rows.
fn write_au_csv_row(writer: &mut impl Write, au: &TrueHdInternalAuTiming) -> Result<()> {
    let fields = vec![
        au.play_item_index.to_string(),
        au.clip_id.clone(),
        au.access_unit_index.to_string(),
        au.source_offset.to_string(),
        au.byte_length.to_string(),
        au.major_sync.to_string(),
        opt(au.input_timing_16),
        opt(au.input_delta_mod_65536),
        opt(au.expected_input_delta_samples),
        opt(au.input_delta_minus_expected_samples),
        opt(au.decoded_samples),
        opt(au.sample_rate_hz),
        opt(au.major_sync_output_timing_16),
        opt(au.samples_since_major_sync),
        opt(au.expected_output_timing_16),
        au.effective_output_timing_source.clone(),
        opt(au.expected_output_minus_input_mod_65536),
        csv_json_field(&au.restart_output_timings)?,
        csv_json_field(&au.restart_output_delta_mod_65536)?,
        csv_json_field(&au.restart_output_delta_from_expected)?,
        opt(au.parser_branch_advance_samples),
        opt(au.parser_branch_valid),
        csv_json_field(&au.parser_branch_failed_conditions)?,
        au.branch_point_candidate.to_string(),
    ];
    writeln!(writer, "{}", fields.join(","))?;
    Ok(())
}

fn write_boundary_csv_rows(rows: &[TrueHdInternalBoundaryTiming], path: &Path) -> Result<()> {
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "outgoing_play_item,incoming_play_item,outgoing_clip_id,incoming_clip_id,outgoing_previous_au_index,outgoing_previous_input_timing_16,outgoing_previous_expected_output_timing_16,previous_offset_samples_mod_65536,outgoing_last_au_index,outgoing_last_input_timing_16,outgoing_last_output_timing_16,outgoing_last_duration_samples,incoming_first_au_index,incoming_first_input_timing_16,incoming_first_output_timing_16,incoming_first_effective_output_timing_16,incoming_first_duration_samples,input_timing_delta_mod_65536,output_start_delta_samples_signed,output_interval_overlap_samples,output_interval_relation,incoming_offset_samples,previous_minus_incoming_offset_samples,estimated_carried_bytes,status")?;
    for row in rows {
        writeln!(writer, "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            row.outgoing_play_item, row.incoming_play_item, row.outgoing_clip_id, row.incoming_clip_id,
            opt(row.outgoing_previous_au_index), opt(row.outgoing_previous_input_timing_16),
            opt(row.outgoing_previous_expected_output_timing_16), opt(row.previous_offset_samples_mod_65536),
            opt(row.outgoing_last_au_index), opt(row.outgoing_last_input_timing_16),
            opt(row.outgoing_last_output_timing_16), opt(row.outgoing_last_duration_samples),
            opt(row.incoming_first_au_index), opt(row.incoming_first_input_timing_16),
            opt(row.incoming_first_output_timing_16), opt(row.incoming_first_effective_output_timing_16),
            opt(row.incoming_first_duration_samples), opt(row.input_timing_delta_mod_65536),
            opt(row.output_start_delta_samples_signed), opt(row.output_interval_overlap_samples),
            row.output_interval_relation, opt(row.incoming_offset_samples),
            opt(row.previous_minus_incoming_offset_samples), opt(row.estimated_carried_bytes), row.status)?;
    }
    writer.flush().with_context(|| format!("flushing {}", path.display()))
}

/// Stream boundary-only diagnostics by default; full per-AU output is opt-in.
/// Only the first two and final two records per PlayItem are retained
/// for the small cross-PlayItem boundary report.
pub struct TrueHdInternalTimingWriter {
    json: BufWriter<std::fs::File>,
    csv: BufWriter<std::fs::File>,
    boundary_items: Vec<TrueHdInternalPlayItemTiming>,
    items_written: usize,
    json_path: std::path::PathBuf,
    csv_path: std::path::PathBuf,
    boundaries_csv_path: std::path::PathBuf,
    full_report: bool,
}

impl TrueHdInternalTimingWriter {
    pub fn new(json_path: &Path, aus_csv_path: &Path, boundaries_csv_path: &Path, full_report: bool) -> Result<Self> {
        let json_file = std::fs::File::create(json_path)
            .with_context(|| format!("creating {}", json_path.display()))?;
        let mut json = BufWriter::new(json_file);
        write!(json, "{{\n  \"note\": {},\n  \"clock_width_bits\": 16,\n  \"play_items\": [",
            serde_json::to_string(INTERNAL_TIMING_NOTE)?)?;

        let csv_file = std::fs::File::create(aus_csv_path)
            .with_context(|| format!("creating {}", aus_csv_path.display()))?;
        let mut csv = BufWriter::new(csv_file);
        writeln!(csv, "play_item_index,clip_id,access_unit_index,source_offset,byte_length,major_sync,input_timing_16,input_delta_mod_65536,expected_input_delta_samples,input_delta_minus_expected_samples,decoded_samples,sample_rate_hz,major_sync_output_timing_16,samples_since_major_sync,expected_output_timing_16,expected_output_minus_input_mod_65536,restart_output_timings_json,restart_output_delta_mod_65536_json,restart_output_delta_signed_from_expected_json,parser_branch_advance_samples,parser_branch_valid,parser_branch_failed_conditions_json,branch_point_candidate")?;

        Ok(Self {
            json,
            csv,
            boundary_items: Vec::new(),
            items_written: 0,
            json_path: json_path.to_owned(),
            csv_path: aus_csv_path.to_owned(),
            boundaries_csv_path: boundaries_csv_path.to_owned(),
            full_report,
        })
    }

    pub fn write_item(
        &mut self,
        item: &DiscPlayItemReport,
        ranges: Vec<TrueHdRange>,
        timeline: &PlayItemAudioTimeline,
    ) -> Result<()> {
        if self.items_written > 0 { write!(self.json, ",")?; }
        write!(self.json, "\n    {{\"play_item_index\":{},\"clip_id\":{},\"access_units\":[",
            item.index, serde_json::to_string(&item.clip_id)?)?;

        let outgoing_previous_offset = timeline.frames.len().checked_sub(2)
            .and_then(|index| timeline.frames.get(index))
            .map(|frame| frame.source_offset);
        let outgoing_last_offset = timeline.frames.last().map(|frame| frame.source_offset);
        let incoming_first_offset = timeline.frames.first().map(|frame| frame.source_offset);
        let incoming_second_offset = timeline.frames.get(1).map(|frame| frame.source_offset);
        let mut boundary_item = TrueHdInternalPlayItemTiming {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            access_units: Vec::with_capacity(4),
        };
        let mut state = ClockState::default();
        let mut records_written = 0usize;

        for (au_index, au) in ranges.into_iter().enumerate() {
            let record = build_au_timing(item, au_index, au, &mut state);
            let source_offset = record.source_offset as u64;
            let is_boundary_au = outgoing_previous_offset == Some(source_offset)
                || outgoing_last_offset == Some(source_offset)
                || incoming_first_offset == Some(source_offset)
                || incoming_second_offset == Some(source_offset);
            if self.full_report || is_boundary_au {
                if records_written > 0 { write!(self.json, ",")?; }
                write!(self.json, "\n      ")?;
                serde_json::to_writer(&mut self.json, &record)
                    .with_context(|| format!("serializing TrueHD AU {} for PlayItem {}", au_index, item.index))?;
                write_au_csv_row(&mut self.csv, &record)?;
                records_written += 1;
            }
            if is_boundary_au {
                boundary_item.access_units.push(record);
            }
        }
        write!(self.json, "]}}")?;
        self.boundary_items.push(boundary_item);
        self.items_written += 1;
        Ok(())
    }

    /// Write the bounded set of already-calculated compact-mode edge records.
    pub fn write_item_from_records(
        &mut self,
        item: &DiscPlayItemReport,
        records: Vec<TrueHdInternalAuTiming>,
        timeline: &PlayItemAudioTimeline,
    ) -> Result<()> {
        if self.items_written > 0 { write!(self.json, ",")?; }
        write!(self.json, "\n    {{\"play_item_index\":{},\"clip_id\":{},\"access_units\":[",
            item.index, serde_json::to_string(&item.clip_id)?)?;
        let outgoing_previous_offset = timeline.frames.len().checked_sub(2)
            .and_then(|index| timeline.frames.get(index)).map(|frame| frame.source_offset);
        let outgoing_last_offset = timeline.frames.last().map(|frame| frame.source_offset);
        let incoming_first_offset = timeline.frames.first().map(|frame| frame.source_offset);
        let incoming_second_offset = timeline.frames.get(1).map(|frame| frame.source_offset);
        let mut boundary_item = TrueHdInternalPlayItemTiming {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            access_units: Vec::with_capacity(4),
        };
        let mut records_written = 0usize;
        for record in records {
            let source_offset = record.source_offset as u64;
            let is_boundary_au = outgoing_previous_offset == Some(source_offset)
                || outgoing_last_offset == Some(source_offset)
                || incoming_first_offset == Some(source_offset)
                || incoming_second_offset == Some(source_offset);
            if self.full_report || is_boundary_au {
                if records_written > 0 { write!(self.json, ",")?; }
                write!(self.json, "\n      ")?;
                serde_json::to_writer(&mut self.json, &record)?;
                write_au_csv_row(&mut self.csv, &record)?;
                records_written += 1;
            }
            if is_boundary_au { boundary_item.access_units.push(record); }
        }
        write!(self.json, "]}}")?;
        self.boundary_items.push(boundary_item);
        self.items_written += 1;
        Ok(())
    }

    /// Consume the full-report JSONL spool one AU at a time, retaining only
    /// boundary records for the cross-PlayItem comparison.
    pub fn write_item_from_reader<R: BufRead>(
        &mut self,
        item: &DiscPlayItemReport,
        reader: R,
        timeline: &PlayItemAudioTimeline,
    ) -> Result<()> {
        if self.items_written > 0 { write!(self.json, ",")?; }
        write!(self.json, "\n    {{\"play_item_index\":{},\"clip_id\":{},\"access_units\":[",
            item.index, serde_json::to_string(&item.clip_id)?)?;

        let outgoing_previous_offset = timeline.frames.len().checked_sub(2)
            .and_then(|index| timeline.frames.get(index))
            .map(|frame| frame.source_offset);
        let outgoing_last_offset = timeline.frames.last().map(|frame| frame.source_offset);
        let incoming_first_offset = timeline.frames.first().map(|frame| frame.source_offset);
        let incoming_second_offset = timeline.frames.get(1).map(|frame| frame.source_offset);
        let mut boundary_item = TrueHdInternalPlayItemTiming {
            play_item_index: item.index,
            clip_id: item.clip_id.clone(),
            access_units: Vec::with_capacity(4),
        };
        let mut state = ClockState::default();
        let mut records_written = 0usize;
        for (au_index, line) in reader.lines().enumerate() {
            let line = line.context("reading TrueHD AU diagnostics spool")?;
            if line.is_empty() { continue; }
            let au: TrueHdRange = serde_json::from_str(&line)
                .with_context(|| format!("parsing TrueHD AU diagnostics spool record {}", au_index))?;
            let record = build_au_timing(item, au_index, au, &mut state);
            let source_offset = record.source_offset as u64;
            let is_boundary_au = outgoing_previous_offset == Some(source_offset)
                || outgoing_last_offset == Some(source_offset)
                || incoming_first_offset == Some(source_offset)
                || incoming_second_offset == Some(source_offset);
            if self.full_report || is_boundary_au {
                if records_written > 0 { write!(self.json, ",")?; }
                write!(self.json, "\n      ")?;
                serde_json::to_writer(&mut self.json, &record)
                    .with_context(|| format!("serializing TrueHD AU {} for PlayItem {}", au_index, item.index))?;
                write_au_csv_row(&mut self.csv, &record)?;
                records_written += 1;
            }
            if is_boundary_au {
                boundary_item.access_units.push(record);
            }
        }
        write!(self.json, "]}}")?;
        self.boundary_items.push(boundary_item);
        self.items_written += 1;
        Ok(())
    }

    pub fn finish(
        mut self,
        plan: &PlaylistFrameSelectionPlan,
        timelines: &[PlayItemAudioTimeline],
    ) -> Result<()> {
        anyhow::ensure!(self.boundary_items.len() == timelines.len(),
            "TrueHD internal timing item/timeline counts differ");
        let mut boundaries = Vec::with_capacity(plan.connections.len());
        for connection in &plan.connections {
            let outgoing_index = connection.outgoing_play_item.checked_sub(1)
                .context("invalid outgoing PlayItem in TrueHD internal timing connection")?;
            let incoming_index = connection.incoming_play_item.checked_sub(1)
                .context("invalid incoming PlayItem in TrueHD internal timing connection")?;
            boundaries.push(build_boundary(
                self.boundary_items.get(outgoing_index).context("outgoing internal timing item missing")?,
                self.boundary_items.get(incoming_index).context("incoming internal timing item missing")?,
                timelines.get(outgoing_index).context("outgoing internal timing timeline missing")?,
                timelines.get(incoming_index).context("incoming internal timing timeline missing")?,
                outgoing_index,
                incoming_index,
            ));
        }

        write!(self.json, "\n  ],\n  \"boundaries\": ")?;
        serde_json::to_writer_pretty(&mut self.json, &boundaries)?;
        writeln!(self.json, "\n}}")?;
        self.json.flush().with_context(|| format!("flushing {}", self.json_path.display()))?;
        self.csv.flush().with_context(|| format!("flushing {}", self.csv_path.display()))?;
        write_boundary_csv_rows(&boundaries, &self.boundaries_csv_path)
    }
}

/// Convenience wrapper for callers that already hold all PlayItem ranges. The
/// playlist diagnostic path uses the writer directly while each PlayItem is split.
pub fn write_reports(
    items: &[DiscPlayItemReport],
    ranges: Vec<Vec<TrueHdRange>>,
    timelines: &[PlayItemAudioTimeline],
    plan: &PlaylistFrameSelectionPlan,
    json_path: &Path,
    aus_csv_path: &Path,
    boundaries_csv_path: &Path,
) -> Result<()> {
    anyhow::ensure!(items.len() == ranges.len(), "TrueHD internal timing item/range counts differ");
    anyhow::ensure!(items.len() == timelines.len(), "TrueHD internal timing item/timeline counts differ");
    let mut writer = TrueHdInternalTimingWriter::new(json_path, aus_csv_path, boundaries_csv_path, false)?;
    for ((item, item_ranges), timeline) in items.iter().zip(ranges).zip(timelines) {
        writer.write_item(item, item_ranges, timeline)?;
    }
    writer.finish(plan, timelines)
}

pub fn write_aus_csv(report: &TrueHdInternalTimingReport, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "play_item_index,clip_id,access_unit_index,source_offset,byte_length,major_sync,input_timing_16,input_delta_mod_65536,expected_input_delta_samples,input_delta_minus_expected_samples,decoded_samples,sample_rate_hz,major_sync_output_timing_16,samples_since_major_sync,expected_output_timing_16,effective_output_timing_source,expected_output_minus_input_mod_65536,restart_output_timings_json,restart_output_delta_mod_65536_json,restart_output_delta_signed_from_expected_json,parser_branch_advance_samples,parser_branch_valid,parser_branch_failed_conditions_json,branch_point_candidate")?;
    for item in &report.play_items {
        for au in &item.access_units { write_au_csv_row(&mut writer, au)?; }
    }
    writer.flush().with_context(|| format!("flushing {}", path.display()))
}

pub fn write_boundaries_csv(report: &TrueHdInternalTimingReport, path: &Path) -> Result<()> {
    write_boundary_csv_rows(&report.boundaries, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_capture_keeps_first_and_last_two_trimmed_aus_only() {
        let item = DiscPlayItemReport {
            index: 1, clip_id: "00001".to_owned(), in_time_45khz: 100,
            out_time_45khz: 500, connection_condition: 5,
            stream_path: String::new(), stream_exists: true, stream_bytes: None,
            clpi_path: String::new(), clpi_exists: true, clpi_bytes: None,
            clpi_program_count: None, playlist_truehd_pids: vec![], clpi_truehd_pids: vec![],
            matched_truehd_pids: vec![], playlist_primary_video_pids: vec![],
            playlist_primary_video_coding_types: vec![], atc_start_spn: None,
            stc_start_spn: None, stc_end_spn: None, stc_presentation_range_45khz: None,
            ep_map_pids: vec![], ep_map_streams: vec![], truehd_ep_lookups: vec![],
            ep_map_error: None, clpi_error: None,
        };
        let scale = 2 * crate::PTS_SUBTICKS_PER_TICK;
        let mut capture = TrueHdInternalTimingCapture::new(1);
        for (index, pts) in [0i64, 100, 200, 300, 400, 500, 600].into_iter().enumerate() {
            let au = TrueHdRange {
                offset: index * 100, length: 100, major_sync: index == 0,
                input_timing_16: Some((index as u16) * 40), decoded_samples: Some(40),
                sample_rate_hz: Some(48000),
                ..TrueHdRange::default()
            };
            capture.observe(&item, index, au, pts * scale).unwrap();
        }
        let records = capture.into_edge_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].iter().map(|record| record.access_unit_index).collect::<Vec<_>>(),
            vec![1, 2, 4, 5]);
    }

    #[test]
    fn modular_delta_handles_16_bit_wrap_without_false_backward_jump() {
        assert_eq!(signed_modular_delta(0x0018, 0xfff0), 40);
        assert_eq!(signed_modular_delta(0xfff0, 0x0018), -40);
    }

    #[test]
    fn major_sync_sample_progression_wraps_expected_output_clock() {
        let item = DiscPlayItemReport {
            index: 1,
            clip_id: "00001".to_owned(),
            in_time_45khz: 0,
            out_time_45khz: 100,
            connection_condition: 5,
            stream_path: String::new(),
            stream_exists: true,
            stream_bytes: None,
            clpi_path: String::new(),
            clpi_exists: true,
            clpi_bytes: None,
            clpi_program_count: None,
            playlist_truehd_pids: Vec::new(),
            clpi_truehd_pids: Vec::new(),
            matched_truehd_pids: Vec::new(),
            playlist_primary_video_pids: Vec::new(),
            playlist_primary_video_coding_types: Vec::new(),
            atc_start_spn: None,
            stc_start_spn: None,
            stc_end_spn: None,
            stc_presentation_range_45khz: None,
            ep_map_pids: Vec::new(),
            ep_map_streams: Vec::new(),
            truehd_ep_lookups: Vec::new(),
            ep_map_error: None,
            clpi_error: None,
        };
        let ranges = vec![
            TrueHdRange {
                major_sync: true,
                input_timing_16: Some(0xfff0),
                decoded_samples: Some(40),
                restart_output_timings: vec![crate::audio_split::TrueHdRestartTiming {
                    presentation_index: 0,
                    block_index: 0,
                    restart_sync_word: 0x31ea,
                    output_timing_16: 0xfff8,
                }],
                ..Default::default()
            },
            TrueHdRange {
                input_timing_16: Some(0x0018),
                decoded_samples: Some(40),
                restart_output_timings: vec![crate::audio_split::TrueHdRestartTiming {
                    presentation_index: 0,
                    block_index: 0,
                    restart_sync_word: 0x31ea,
                    output_timing_16: 0x0020,
                }],
                ..Default::default()
            },
        ];
        let report = build_item(&item, ranges);
        assert_eq!(report.access_units[1].input_delta_mod_65536, Some(40));
        assert_eq!(report.access_units[1].input_delta_minus_expected_samples, Some(0));
        assert_eq!(report.access_units[0].effective_output_timing_source, "explicit_restart_header");
        assert_eq!(report.access_units[1].expected_output_timing_16, Some(0x0020));
        assert_eq!(report.access_units[1].effective_output_timing_source, "inferred_from_preceding_major_sync");
        assert_eq!(report.access_units[1].restart_output_delta_mod_65536, vec![Some(0)]);
        assert_eq!(report.access_units[1].restart_output_delta_from_expected, vec![Some(0)]);
        assert!(!report.access_units[1].branch_point_candidate);
    }
    #[test]
    fn boundary_report_writes_four_unique_aus_and_one_row_per_restart_au() {
        let item = DiscPlayItemReport {
            index: 1,
            clip_id: "00001".to_owned(),
            in_time_45khz: 0,
            out_time_45khz: 100,
            connection_condition: 5,
            stream_path: String::new(),
            stream_exists: true,
            stream_bytes: None,
            clpi_path: String::new(),
            clpi_exists: true,
            clpi_bytes: None,
            clpi_program_count: None,
            playlist_truehd_pids: Vec::new(),
            clpi_truehd_pids: Vec::new(),
            matched_truehd_pids: Vec::new(),
            playlist_primary_video_pids: Vec::new(),
            playlist_primary_video_coding_types: Vec::new(),
            atc_start_spn: None,
            stc_start_spn: None,
            stc_end_spn: None,
            stc_presentation_range_45khz: None,
            ep_map_pids: Vec::new(),
            ep_map_streams: Vec::new(),
            truehd_ep_lookups: Vec::new(),
            ep_map_error: None,
            clpi_error: None,
        };
        let timeline = PlayItemAudioTimeline {
            clip_id: "00001".to_owned(),
            play_item_index: Some(1),
            connection_condition: Some(5),
            source_path: None,
            in_time_45khz: 0,
            out_time_45khz: 100,
            frame_count: 5,
            frames: (0..5).map(|index| crate::PlaylistAudioFrame {
                source_offset: index,
                byte_len: 10,
                pts_90khz_subticks: index as i64 * 100,
                duration_90khz_subticks: 100,
                containing_pes_pts_90khz: None,
                containing_pes_unwrapped_pts_90khz: None,
                pts_provenance: None,
                pts_anchor_pes_index: None,
                pts_anchor_elementary_offset: None,
                pts_anchor_unwrapped_90khz: None,
                pts_anchor_frame_delta: None,
            }).collect(),
        };
        let ranges: Vec<TrueHdRange> = (0..5).map(|index| TrueHdRange {
            offset: index,
            length: 10,
            major_sync: index == 0,
            input_timing_16: Some(index as u16 * 40),
            decoded_samples: Some(40),
            restart_output_timings: if index == 0 {
                (0..3).map(|presentation_index| crate::audio_split::TrueHdRestartTiming {
                    presentation_index,
                    block_index: 0,
                    restart_sync_word: 0x31ea,
                    output_timing_16: 100,
                }).collect()
            } else {
                vec![crate::audio_split::TrueHdRestartTiming {
                    presentation_index: 0,
                    block_index: 0,
                    restart_sync_word: 0x31ea,
                    output_timing_16: 100 + index as u16 * 40,
                }]
            },
            ..Default::default()
        }).collect();

        let directory = tempfile::tempdir().unwrap();
        let json_path = directory.path().join("internal.json");
        let csv_path = directory.path().join("internal.csv");
        let boundaries_path = directory.path().join("boundaries.csv");
        let mut writer = TrueHdInternalTimingWriter::new(
            &json_path, &csv_path, &boundaries_path, false,
        ).unwrap();
        let mut streamed_ranges = Vec::new();
        for range in &ranges {
            serde_json::to_writer(&mut streamed_ranges, range).unwrap();
            streamed_ranges.push(b'\n');
        }
        writer.write_item_from_reader(
            &item,
            std::io::Cursor::new(streamed_ranges),
            &timeline,
        ).unwrap();
        let plan = PlaylistFrameSelectionPlan {
            play_items: Vec::new(),
            connections: Vec::new(),
            total_excess_before_90khz_subticks: 0,
            total_excess_after_90khz_subticks: 0,
        };
        writer.finish(&plan, &[timeline]).unwrap();

        let csv = std::fs::read_to_string(csv_path).unwrap();
        assert_eq!(csv.lines().count(), 5, "header plus four boundary AUs");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(json_path).unwrap()).unwrap();
        let access_units = json["play_items"][0]["access_units"].as_array().unwrap();
        assert_eq!(access_units.len(), 4);
        assert_eq!(
            access_units.iter().map(|au| au["access_unit_index"].as_u64().unwrap()).collect::<Vec<_>>(),
            vec![0, 1, 3, 4],
        );
        assert_eq!(
            access_units[0]["restart_output_timings"].as_array().unwrap().len(),
            3,
            "three restart headers remain represented inside one AU row",
        );
    }


    #[test]
    fn output_interval_comparison_detects_exact_partial_disjoint_and_wrap_cases() {
        let make_au = |start: u16, duration: usize| TrueHdInternalAuTiming {
            play_item_index: 1,
            clip_id: "00001".to_owned(),
            access_unit_index: 0,
            source_offset: 0,
            byte_length: 10,
            major_sync: false,
            input_timing_16: None,
            input_delta_mod_65536: None,
            expected_input_delta_samples: None,
            input_delta_minus_expected_samples: None,
            decoded_samples: Some(duration),
            sample_rate_hz: Some(48_000),
            major_sync_output_timing_16: None,
            samples_since_major_sync: None,
            expected_output_timing_16: Some(start),
            effective_output_timing_source: "inferred_from_preceding_major_sync".to_owned(),
            expected_output_minus_input_mod_65536: None,
            restart_output_timings: Vec::new(),
            restart_output_delta_mod_65536: Vec::new(),
            restart_output_delta_from_expected: Vec::new(),
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            branch_point_candidate: false,
        };
        let outgoing = make_au(100, 40);
        let exact = make_au(100, 40);
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&exact)),
            (Some(0), Some(40), "same_output_interval".to_owned()),
        );
        let partial = make_au(120, 40);
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&partial)),
            (Some(20), Some(20), "partial_output_interval_overlap".to_owned()),
        );
        let disjoint = make_au(140, 40);
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&disjoint)),
            (Some(40), Some(0), "disjoint_output_intervals".to_owned()),
        );
        let wrapped_outgoing = make_au(65_520, 40);
        let wrapped_incoming = make_au(24, 40);
        assert_eq!(
            compare_output_intervals(Some(&wrapped_outgoing), Some(&wrapped_incoming)),
            (Some(40), Some(0), "disjoint_output_intervals".to_owned()),
        );
        let wrapped_overlap = make_au(0, 40);
        assert_eq!(
            compare_output_intervals(Some(&wrapped_outgoing), Some(&wrapped_overlap)),
            (Some(16), Some(24), "partial_output_interval_overlap".to_owned()),
        );
    }

    #[test]
    fn output_interval_comparison_refuses_half_wrap_and_inconsistent_restart_headers() {
        let make_au = |start: u16, duration: usize| TrueHdInternalAuTiming {
            play_item_index: 1,
            clip_id: "00001".to_owned(),
            access_unit_index: 0,
            source_offset: 0,
            byte_length: 10,
            major_sync: false,
            input_timing_16: None,
            input_delta_mod_65536: None,
            expected_input_delta_samples: None,
            input_delta_minus_expected_samples: None,
            decoded_samples: Some(duration),
            sample_rate_hz: Some(48_000),
            major_sync_output_timing_16: None,
            samples_since_major_sync: None,
            expected_output_timing_16: Some(start),
            effective_output_timing_source: "inferred_from_preceding_major_sync".to_owned(),
            expected_output_minus_input_mod_65536: None,
            restart_output_timings: Vec::new(),
            restart_output_delta_mod_65536: Vec::new(),
            restart_output_delta_from_expected: Vec::new(),
            parser_branch_advance_samples: None,
            parser_branch_valid: None,
            parser_branch_failed_conditions: Vec::new(),
            branch_point_candidate: false,
        };
        let outgoing = make_au(0, 40);
        let half_wrap = make_au(32_768, 40);
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&half_wrap)),
            (None, None, "output_clock_delta_ambiguous_half_wrap".to_owned()),
        );
        let mut mismatched_rate = make_au(100, 40);
        mismatched_rate.sample_rate_hz = Some(96_000);
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&mismatched_rate)),
            (None, None, "sample_rate_mismatch".to_owned()),
        );
        let mut inconsistent = make_au(100, 40);
        inconsistent.restart_output_timings.push(crate::audio_split::TrueHdRestartTiming {
            presentation_index: 0,
            block_index: 0,
            restart_sync_word: 0x31ea,
            output_timing_16: 101,
        });
        assert_eq!(
            compare_output_intervals(Some(&outgoing), Some(&inconsistent)),
            (None, None, "restart_output_timing_inconsistent".to_owned()),
        );
    }

}

fn opt<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}
