//! Direct demux-to-codec streaming adapter with bounded frame provenance.
//!
//! PES payload flows through the incremental AC-3 scanner. Only the remaining
//! byte runs are fed to the stateful TrueHD processor. Compressed payload is
//! borrowed from each scanner/extractor callback; the adapter retains compact
//! source/PES/physical-segment descriptors only while a frame is undecided.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read},
    rc::Rc,
};

use crate::audio_split::Ac3StreamScanner;
use crate::segmented_reader::{SegmentBoundary, SegmentedReader, SegmentedSource};
use crate::{
    Ac3Candidate, DemuxReport, PesEvent, PesSourcePosition, TrueHdAccessUnit,
    TrueHdStreamProcessor, TrueHdStreamSummary,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MixedAudioStreamSummary {
    pub demuxed_bytes: u64,
    pub truehd_input_bytes: usize,
    pub ac3_frames: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PesFrameAnchor {
    pub index: u64,
    /// First elementary byte after the configured PES payload prefix.
    pub elementary_start: u64,
    pub pts_90khz: Option<u64>,
    pub pts_unwrapped_90khz: Option<i64>,
}

/// Physical file range intersecting an elementary-stream frame. The elementary
/// and file ranges are half-open and have equal lengths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalSourceSpan {
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub segment_index: usize,
    pub path: String,
    pub play_item_index: Option<usize>,
    pub clip_id: Option<String>,
    pub source_byte_start: u64,
    pub source_byte_end: u64,
}

/// Compact provenance for one completed TrueHD AU or CRC-valid AC-3 frame.
/// A frame spanning PES packets or physical files has multiple corresponding
/// entries; payload bytes themselves are never retained here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameProvenance {
    pub elementary_start: u64,
    pub elementary_end: u64,
    /// All PES packets intersecting this frame, in elementary-stream order.
    pub pes_anchors: Vec<PesFrameAnchor>,
    /// The first PES PTS anchor for this PlayItem when a verified 16-byte
    /// TrueHD timestamp prefix precedes its first AU.
    pub initial_timestamp_prefix_anchor: Option<PesFrameAnchor>,
    /// Physical M2TS/TS file ranges intersecting this frame, in source order.
    pub physical_sources: Vec<PhysicalSourceSpan>,
}

impl FrameProvenance {
    /// PES timestamp is an exact AU-start anchor only when the AU begins at the
    /// first elementary byte carried by that PES. Containing-PES timestamps are
    /// otherwise retained as provenance, not promoted to an AU PTS.
    pub fn exact_pes_start_anchor(&self) -> Option<&PesFrameAnchor> {
        self.pes_anchors.iter().find(|anchor|
            anchor.elementary_start == self.elementary_start
                && anchor.pts_90khz.is_some()
                && anchor.pts_unwrapped_90khz.is_some()
        )
    }
}

#[derive(Debug, Clone)]
struct PayloadProvenanceSpan {
    elementary_start: u64,
    elementary_end: u64,
    pes: Option<PesFrameAnchor>,
    physical_sources: Vec<PhysicalSourceSpan>,
}

#[derive(Debug, Clone, Copy)]
struct KeptRun {
    filtered_start: usize,
    filtered_end: usize,
    source_start: u64,
}

fn source_offset_for_filtered(runs: &VecDeque<KeptRun>, offset: usize) -> Result<u64> {
    let run = runs.iter().find(|run| run.filtered_start <= offset && offset < run.filtered_end)
        .context("TrueHD AU byte has no source provenance mapping")?;
    run.source_start.checked_add((offset - run.filtered_start) as u64)
        .context("TrueHD source offset overflow")
}

fn validate_and_retire_au_mapping(
    runs: &mut VecDeque<KeptRun>,
    filtered_start: usize,
    byte_len: usize,
) -> Result<(u64, u64)> {
    ensure!(byte_len > 0, "TrueHD AU has no compressed bytes");
    let filtered_end = filtered_start.checked_add(byte_len)
        .context("filtered TrueHD AU end overflow")?;
    let source_start = source_offset_for_filtered(runs, filtered_start)?;
    let source_last = source_offset_for_filtered(runs, filtered_end - 1)?;
    let source_end = source_last.checked_add(1).context("TrueHD source end overflow")?;
    ensure!(
        source_end.saturating_sub(source_start) == byte_len as u64,
        "a CRC-valid AC-3 candidate was removed from inside a TrueHD AU; refusing to split the AU"
    );

    while runs.front().is_some_and(|run| run.filtered_end <= filtered_end) {
        runs.pop_front();
    }
    if let Some(first) = runs.front_mut() {
        if first.filtered_start < filtered_end {
            let consumed = filtered_end - first.filtered_start;
            first.filtered_start = filtered_end;
            first.source_start = first.source_start.checked_add(consumed as u64)
                .context("retained source mapping offset overflow")?;
        }
    }
    Ok((source_start, source_end))
}

fn append_physical_span(target: &mut Vec<PhysicalSourceSpan>, span: PhysicalSourceSpan) {
    if let Some(previous) = target.last_mut() {
        if previous.segment_index == span.segment_index
            && previous.path == span.path
            && previous.play_item_index == span.play_item_index
            && previous.clip_id == span.clip_id
            && previous.elementary_end == span.elementary_start
            && previous.source_byte_end == span.source_byte_start
        {
            previous.elementary_end = span.elementary_end;
            previous.source_byte_end = span.source_byte_end;
            return;
        }
    }
    target.push(span);
}

fn frame_provenance_for_range(
    spans: &VecDeque<PayloadProvenanceSpan>,
    start: u64,
    end: u64,
) -> Result<FrameProvenance> {
    ensure!(start < end, "frame provenance range is empty or reversed");
    let mut result = FrameProvenance {
        elementary_start: start,
        elementary_end: end,
        ..FrameProvenance::default()
    };
    let mut covered_until = start;

    for span in spans {
        let overlap_start = start.max(span.elementary_start);
        let overlap_end = end.min(span.elementary_end);
        if overlap_start >= overlap_end {
            continue;
        }
        ensure!(
            overlap_start == covered_until,
            "source provenance has a gap or overlap at elementary byte {covered_until}"
        );
        if let Some(pes) = &span.pes {
            if !result.pes_anchors.iter().any(|existing| existing.index == pes.index) {
                result.pes_anchors.push(pes.clone());
            }
        }

        for physical in &span.physical_sources {
            let physical_start = overlap_start.max(physical.elementary_start);
            let physical_end = overlap_end.min(physical.elementary_end);
            if physical_start >= physical_end {
                continue;
            }
            let delta_start = physical_start - physical.elementary_start;
            let delta_end = physical_end - physical.elementary_start;
            append_physical_span(&mut result.physical_sources, PhysicalSourceSpan {
                elementary_start: physical_start,
                elementary_end: physical_end,
                segment_index: physical.segment_index,
                path: physical.path.clone(),
                play_item_index: physical.play_item_index,
                clip_id: physical.clip_id.clone(),
                source_byte_start: physical.source_byte_start + delta_start,
                source_byte_end: physical.source_byte_start + delta_end,
            });
        }
        covered_until = overlap_end;
        if covered_until == end {
            break;
        }
    }

    ensure!(
        covered_until == end,
        "source provenance covers elementary bytes only through {covered_until}, frame ends at {end}"
    );
    Ok(result)
}

fn physical_spans_for_payload(
    source: PesSourcePosition,
    payload_len: usize,
    elementary_start: u64,
    sources: &[SegmentedSource],
    boundaries: &[SegmentBoundary],
) -> Result<Vec<PhysicalSourceSpan>> {
    ensure!(
        source.payload_offset_in_packet.checked_add(payload_len)
            .is_some_and(|end| end <= source.packet_size),
        "PES elementary payload range exceeds its source transport packet"
    );
    let physical_start = source.packet_byte_offset
        .checked_add(source.payload_offset_in_packet as u64)
        .context("physical payload start offset overflow")?;
    let physical_end = physical_start.checked_add(payload_len as u64)
        .context("physical payload end offset overflow")?;
    let mut spans = Vec::new();

    // Locate the first intersecting segment directly. The old implementation
    // scanned every previously opened source and searched the boundary list
    // twice for each one, for every PES payload callback.
    let boundary_count = boundaries.partition_point(|boundary|
        boundary.logical_offset <= physical_start
    );
    let mut segment_index = boundary_count.checked_sub(1)
        .map(|index| boundaries[index].incoming_segment_index)
        .unwrap_or(0);

    loop {
        let segment = sources.get(segment_index)
            .context("PES payload refers to a source segment that is not available")?;
        let segment_start = if segment_index == 0 {
            0
        } else {
            let boundary_index = boundaries.binary_search_by_key(
                &segment_index, |boundary| boundary.incoming_segment_index,
            ).map_err(|_| anyhow::anyhow!(
                "missing physical boundary before source segment {segment_index}"
            ))?;
            boundaries[boundary_index].logical_offset
        };
        let segment_end = match boundaries.binary_search_by_key(
            &segment_index, |boundary| boundary.outgoing_segment_index,
        ) {
            Ok(boundary_index) => boundaries[boundary_index].logical_offset,
            Err(_) => u64::MAX,
        };
        let overlap_start = physical_start.max(segment_start);
        let overlap_end = physical_end.min(segment_end);
        if overlap_start < overlap_end {
            let relative_start = overlap_start - physical_start;
            let relative_end = overlap_end - physical_start;
            spans.push(PhysicalSourceSpan {
                elementary_start: elementary_start + relative_start,
                elementary_end: elementary_start + relative_end,
                segment_index,
                path: segment.path.display().to_string(),
                play_item_index: segment.play_item_index,
                clip_id: segment.clip_id.clone(),
                source_byte_start: overlap_start - segment_start,
                source_byte_end: overlap_end - segment_start,
            });
        }
        if segment_end >= physical_end || segment_end == u64::MAX {
            break;
        }
        segment_index = segment_index.checked_add(1)
            .context("physical source segment index overflow")?;
    }
    ensure!(
        spans.iter().map(|span| span.elementary_end - span.elementary_start).sum::<u64>()
            == payload_len as u64,
        "physical source map does not cover the complete PES payload slice"
    );
    Ok(spans)
}

const MAX_PAYLOAD_PROVENANCE_SPANS: usize = 500_000;
const MAX_KEPT_TRUEHD_RUNS: usize = 500_000;

#[derive(Debug)]
struct PendingTrueHdPrefix {
    play_item_index: usize,
    filtered_start: usize,
    probe_bytes: Vec<u8>,
    segments: Vec<(u64, Vec<u8>)>,
}

pub struct MixedAudioStreamProcessor {
    ac3: Ac3StreamScanner,
    truehd: TrueHdStreamProcessor,
    summary: MixedAudioStreamSummary,
    filtered_bytes: usize,
    kept_runs: VecDeque<KeptRun>,
    payload_provenance: VecDeque<PayloadProvenanceSpan>,
    truehd_source_frontier: u64,
    allow_incomplete_truehd_tail: bool,
    initial_prefix_probes: HashMap<usize, (usize, Vec<u8>)>,
    initial_prefix_end_by_item: HashMap<usize, usize>,
    initial_pes_anchor_by_item: HashMap<usize, PesFrameAnchor>,
    prefix_checked_items: HashSet<usize>,
    pending_truehd_prefix: Option<PendingTrueHdPrefix>,
    finished: bool,
}

impl Default for MixedAudioStreamProcessor {
    fn default() -> Self { Self::new() }
}

impl MixedAudioStreamProcessor {
    pub fn new() -> Self {
        Self {
            ac3: Ac3StreamScanner::new(),
            truehd: TrueHdStreamProcessor::new(),
            summary: MixedAudioStreamSummary::default(),
            filtered_bytes: 0,
            kept_runs: VecDeque::new(),
            payload_provenance: VecDeque::new(),
            truehd_source_frontier: 0,
            allow_incomplete_truehd_tail: false,
            initial_prefix_probes: HashMap::new(),
            initial_prefix_end_by_item: HashMap::new(),
            initial_pes_anchor_by_item: HashMap::new(),
            prefix_checked_items: HashSet::new(),
            pending_truehd_prefix: None,
            finished: false,
        }
    }

    /// Diagnostic mode records an incomplete TrueHD EOF tail as evidence.
    /// Production output mode remains strict and fails closed.
    pub fn new_diagnostic() -> Self {
        let mut processor = Self::new();
        processor.truehd = TrueHdStreamProcessor::new_diagnostic();
        processor.allow_incomplete_truehd_tail = true;
        processor
    }

    /// Diagnostic mode with parser residual signatures enabled for every TrueHD AU.
    pub fn new_diagnostic_with_parser_signatures() -> Self {
        let mut processor = Self::new();
        processor.truehd = TrueHdStreamProcessor::new_diagnostic_with_parser_signatures();
        processor.allow_incomplete_truehd_tail = true;
        processor
    }

    /// Feed a PES/elementary payload event with its transport and PES identity.
    /// Source offsets must be contiguous across all PES events in this logical
    /// stream. Physical spans may be empty for a non-segmented generic reader.
    pub fn push_payload_event<FA, FT>(
        &mut self,
        source_offset: u64,
        bytes: &[u8],
        pes: Option<PesFrameAnchor>,
        physical_sources: Vec<PhysicalSourceSpan>,
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        ensure!(!self.finished, "cannot feed mixed audio after logical EOF");
        ensure!(
            source_offset == self.summary.demuxed_bytes,
            "non-contiguous PES payload input: expected source offset {}, got {source_offset}",
            self.summary.demuxed_bytes
        );
        let end = source_offset.checked_add(bytes.len() as u64)
            .context("demuxed byte range overflow")?;
        if !bytes.is_empty() {
            ensure!(self.payload_provenance.len() < MAX_PAYLOAD_PROVENANCE_SPANS,
                "mixed audio source-provenance queue exceeded its bounded limit of {MAX_PAYLOAD_PROVENANCE_SPANS} spans");
            if let Some(anchor) = pes.as_ref() {
                for span in &physical_sources {
                    if let Some(item_index) = span.play_item_index {
                        // Only a PES that actually begins in this PlayItem can
                        // anchor its initial timestamp prefix. A PES continued
                        // across a PlayItem boundary must not be borrowed.
                        if anchor.elementary_start == span.elementary_start {
                            self.initial_pes_anchor_by_item.entry(item_index)
                                .or_insert_with(|| anchor.clone());
                        }
                    }
                }
            }
            self.payload_provenance.push_back(PayloadProvenanceSpan {
                elementary_start: source_offset,
                elementary_end: end,
                pes,
                physical_sources,
            });
        }
        self.summary.demuxed_bytes = end;

        let scanned = self.ac3.push_bytes_with_frame_payloads(bytes);
        self.process_scan_output(scanned, &mut on_truehd_au, &mut on_ac3_frame)?;
        self.summary.truehd_input_bytes = self.truehd.summary().input_bytes;
        self.prune_payload_provenance();
        Ok(())
    }

    /// Convenience entry point for a contiguous elementary stream without PES
    /// or physical source metadata.
    pub fn push_payload<FA, FT>(
        &mut self,
        bytes: &[u8],
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        self.push_payload_event(
            self.summary.demuxed_bytes,
            bytes,
            None,
            Vec::new(),
            |au, _| on_truehd_au(au),
            |candidate, payload, _| on_ac3_frame(candidate, payload),
        )
    }

    /// Compatibility entry point retaining the previous source-offset API.
    pub fn push_payload_at<FA, FT>(
        &mut self,
        source_offset: u64,
        bytes: &[u8],
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        self.push_payload_event(
            source_offset, bytes, None, Vec::new(),
            |au, _| on_truehd_au(au),
            |candidate, payload, _| on_ac3_frame(candidate, payload),
        )
    }

    fn process_scan_output<FA, FT>(
        &mut self,
        scanned: crate::audio_split::Ac3StreamScanOutput,
        on_truehd_au: &mut FT,
        on_ac3_frame: &mut FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        enum OrderedScanItem {
            Ac3(Ac3Candidate, Vec<u8>),
            TrueHdPayload(u64, Vec<u8>),
        }
        let mut items = Vec::with_capacity(scanned.payload_runs.len() + scanned.ac3_frame_payloads.len());
        for (offset, bytes) in scanned.payload_runs {
            items.push((offset, OrderedScanItem::TrueHdPayload(offset, bytes)));
        }
        for (candidate, bytes) in scanned.ac3_frame_payloads {
            items.push((candidate.offset as u64, OrderedScanItem::Ac3(candidate, bytes)));
        }
        items.sort_by_key(|(offset, _)| *offset);

        for (_, item) in items {
            match item {
                OrderedScanItem::Ac3(candidate, bytes) => {
                    let start = candidate.offset as u64;
                    let end = start.checked_add(candidate.header.frame_size_bytes as u64)
                        .context("AC-3 frame source range overflow")?;
                    let provenance = frame_provenance_for_range(&self.payload_provenance, start, end)?;
                    let mut candidate = candidate;
                    candidate.containing_pes_pts_90khz = provenance.pes_anchors.first()
                        .and_then(|anchor| anchor.pts_90khz);
                    candidate.containing_pes_unwrapped_pts_90khz = provenance.pes_anchors.first()
                        .and_then(|anchor| anchor.pts_unwrapped_90khz);
                    on_ac3_frame(candidate, &bytes, provenance)?;
                    self.summary.ac3_frames = self.summary.ac3_frames.saturating_add(1);
                }
                OrderedScanItem::TrueHdPayload(source_start, bytes) => {
                    self.process_truehd_payload_run(source_start, &bytes, on_truehd_au)?;
                }
            }
        }
        Ok(())
    }

    fn feed_truehd_bytes<FT>(
        &mut self,
        source_start: u64,
        bytes: &[u8],
        on_truehd_au: &mut FT,
    ) -> Result<()>
    where
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        if bytes.is_empty() { return Ok(()); }
        let filtered_start = self.filtered_bytes;
        let filtered_end = filtered_start.checked_add(bytes.len())
            .context("filtered TrueHD byte count overflow")?;
        ensure!(self.kept_runs.len() < MAX_KEPT_TRUEHD_RUNS,
            "TrueHD filtered-source mapping queue exceeded its bounded limit of {MAX_KEPT_TRUEHD_RUNS} runs");
        self.kept_runs.push_back(KeptRun {
            filtered_start, filtered_end, source_start,
        });
        self.filtered_bytes = filtered_end;

        let mappings = &mut self.kept_runs;
        let provenance_spans = &self.payload_provenance;
        let truehd_frontier = &mut self.truehd_source_frontier;
        let prefix_ends = &self.initial_prefix_end_by_item;
        let initial_anchors = &self.initial_pes_anchor_by_item;
        let truehd = &mut self.truehd;
        truehd.push_bytes(bytes, |mut au| {
            let (source_start, source_end) =
                validate_and_retire_au_mapping(mappings, au.offset, au.bytes.len())?;
            let mut provenance = frame_provenance_for_range(
                provenance_spans, source_start, source_end,
            )?;
            if let Some(item_index) = provenance.physical_sources.first()
                .and_then(|span| span.play_item_index)
            {
                if prefix_ends.get(&item_index).copied() == Some(au.offset) {
                    au.initial_timestamp_prefix = true;
                    provenance.initial_timestamp_prefix_anchor =
                        initial_anchors.get(&item_index).cloned();
                }
            }
            *truehd_frontier = source_end;
            on_truehd_au(au, provenance)
        })?;
        Ok(())
    }

    fn flush_pending_truehd_prefix<FT>(&mut self, on_truehd_au: &mut FT) -> Result<()>
    where
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        let Some(pending) = self.pending_truehd_prefix.take() else { return Ok(()); };
        let is_prefix = pending.probe_bytes.len() == 16
            && pending.probe_bytes[0] == 0x01
            && pending.probe_bytes[1] == 0x10
            && pending.probe_bytes[14] == 0x80
            && pending.probe_bytes[15] == 0;
        if is_prefix {
            let prefix_end = pending.filtered_start.saturating_add(16);
            self.initial_prefix_end_by_item.insert(pending.play_item_index, prefix_end);
            self.truehd.allow_timestamp_prefix_end(prefix_end);
        }
        self.prefix_checked_items.insert(pending.play_item_index);
        for (source_start, bytes) in pending.segments {
            self.feed_truehd_bytes(source_start, &bytes, on_truehd_au)?;
        }
        Ok(())
    }

    fn process_item_truehd_bytes<FT>(
        &mut self,
        play_item_index: usize,
        source_start: u64,
        bytes: &[u8],
        on_truehd_au: &mut FT,
    ) -> Result<()>
    where
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        if self.prefix_checked_items.contains(&play_item_index) {
            return self.feed_truehd_bytes(source_start, bytes, on_truehd_au);
        }
        if self.pending_truehd_prefix.as_ref()
            .is_some_and(|pending| pending.play_item_index != play_item_index)
        {
            self.flush_pending_truehd_prefix(on_truehd_au)?;
        }
        if self.pending_truehd_prefix.is_none() {
            self.pending_truehd_prefix = Some(PendingTrueHdPrefix {
                play_item_index,
                filtered_start: self.filtered_bytes,
                probe_bytes: Vec::with_capacity(16),
                segments: Vec::new(),
            });
        }

        let pending = self.pending_truehd_prefix.as_mut().expect("created above");
        let needed = 16usize.saturating_sub(pending.probe_bytes.len());
        let take = needed.min(bytes.len());
        if take > 0 {
            pending.probe_bytes.extend_from_slice(&bytes[..take]);
            pending.segments.push((source_start, bytes[..take].to_vec()));
        }
        let remainder_start = source_start.saturating_add(take as u64);
        if pending.probe_bytes.len() == 16 {
            self.flush_pending_truehd_prefix(on_truehd_au)?;
            if take < bytes.len() {
                self.feed_truehd_bytes(remainder_start, &bytes[take..], on_truehd_au)?;
            }
        }
        Ok(())
    }

    fn process_truehd_payload_run<FT>(
        &mut self,
        source_start: u64,
        bytes: &[u8],
        on_truehd_au: &mut FT,
    ) -> Result<()>
    where
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        let source_end = source_start.checked_add(bytes.len() as u64)
            .context("TrueHD payload source range overflow")?;
        let run_provenance = frame_provenance_for_range(
            &self.payload_provenance, source_start, source_end,
        )?;
        if run_provenance.physical_sources.is_empty() {
            self.flush_pending_truehd_prefix(on_truehd_au)?;
            return self.feed_truehd_bytes(source_start, bytes, on_truehd_au);
        }

        for span in &run_provenance.physical_sources {
            let relative_start = usize::try_from(span.elementary_start - source_start)
                .context("TrueHD physical span start exceeds usize")?;
            let relative_end = usize::try_from(span.elementary_end - source_start)
                .context("TrueHD physical span end exceeds usize")?;
            ensure!(relative_start < relative_end && relative_end <= bytes.len(),
                "TrueHD physical span does not map to its payload run");
            let chunk = &bytes[relative_start..relative_end];
            if let Some(item_index) = span.play_item_index {
                self.process_item_truehd_bytes(
                    item_index, span.elementary_start, chunk, on_truehd_au,
                )?;
            } else {
                self.flush_pending_truehd_prefix(on_truehd_au)?;
                self.feed_truehd_bytes(span.elementary_start, chunk, on_truehd_au)?;
            }
        }
        Ok(())
    }

    fn prune_payload_provenance(&mut self) {
        let safe_end = self.ac3.pending_offset().min(self.truehd_source_frontier);
        while self.payload_provenance.front()
            .is_some_and(|span| span.elementary_end <= safe_end)
        {
            self.payload_provenance.pop_front();
        }
    }

    /// Finish both codecs exactly once at logical playlist EOF. Physical M2TS,
    /// PES and PlayItem boundaries must never call this method.
    pub fn finish_with_provenance<FA, FT>(
        &mut self,
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<(MixedAudioStreamSummary, TrueHdStreamSummary)>
    where
        FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    {
        ensure!(!self.finished, "mixed audio processor was already finalised");
        self.finished = true;
        let scanned = self.ac3.finish_with_frame_payloads();
        self.process_scan_output(scanned, &mut on_truehd_au, &mut on_ac3_frame)?;
        self.flush_pending_truehd_prefix(&mut on_truehd_au)?;
        let mappings = &mut self.kept_runs;
        let provenance_spans = &self.payload_provenance;
        let truehd_frontier = &mut self.truehd_source_frontier;
        let truehd_summary = if self.allow_incomplete_truehd_tail {
            self.truehd.finish_diagnostic(|au| {
                let (source_start, source_end) =
                    validate_and_retire_au_mapping(mappings, au.offset, au.bytes.len())?;
                let provenance = frame_provenance_for_range(provenance_spans, source_start, source_end)?;
                *truehd_frontier = source_end;
                on_truehd_au(au, provenance)
            })?
        } else {
            self.truehd.finish(|au| {
                let (source_start, source_end) =
                    validate_and_retire_au_mapping(mappings, au.offset, au.bytes.len())?;
                let provenance = frame_provenance_for_range(provenance_spans, source_start, source_end)?;
                *truehd_frontier = source_end;
                on_truehd_au(au, provenance)
            })?
        };
        if self.allow_incomplete_truehd_tail {
            // The remaining mapping spans describe the explicitly reported
            // incomplete tail; no frame can be emitted from them at EOF.
            self.kept_runs.clear();
            self.payload_provenance.clear();
        } else {
            ensure!(self.kept_runs.is_empty(), "unconsumed TrueHD source-provenance mappings remain at logical EOF");
            self.truehd_source_frontier = self.summary.demuxed_bytes;
            self.prune_payload_provenance();
            ensure!(self.payload_provenance.is_empty(),
                "unconsumed payload provenance remains at logical EOF");
        }
        self.summary.truehd_input_bytes = truehd_summary.input_bytes;
        Ok((self.summary, truehd_summary))
    }

    /// Compatibility finish API for consumers that do not need frame provenance.
    pub fn finish<FA, FT>(
        &mut self,
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<(MixedAudioStreamSummary, TrueHdStreamSummary)>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        self.finish_with_provenance(
            |au, _| on_truehd_au(au),
            |candidate, payload, _| on_ac3_frame(candidate, payload),
        )
    }

    pub fn summary(&self) -> MixedAudioStreamSummary { self.summary }
}

struct BoundaryTrackingReader<'a> {
    inner: &'a mut SegmentedReader,
    boundaries: Rc<RefCell<Vec<SegmentBoundary>>>,
    last_boundary_count: usize,
}

impl Read for BoundaryTrackingReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(output)?;
        let current_boundary_count = self.inner.segment_boundaries().len();
        // Segment boundaries are append-only. Copy the snapshot only when a
        // new physical source is opened, not on every tiny transport read.
        if current_boundary_count != self.last_boundary_count {
            *self.boundaries.borrow_mut() = self.inner.segment_boundaries().to_vec();
            self.last_boundary_count = current_boundary_count;
        }
        Ok(count)
    }
}

fn unwrap_playlist_pts(raw: u64, previous: Option<(u64, i64)>) -> Result<i64> {
    let modulus = crate::timing::PTS_MODULUS;
    ensure!(raw < modulus, "PTS value {raw} exceeds the 33-bit clock");
    let value = match previous {
        None => raw as i128,
        Some((previous_raw, previous_unwrapped)) => {
            let half = (modulus / 2) as i128;
            let mut delta = raw as i128 - previous_raw as i128;
            if delta > half {
                delta -= modulus as i128;
            } else if delta < -half {
                delta += modulus as i128;
            } else {
                ensure!(delta.abs() != half, "ambiguous half-wrap PTS jump");
            }
            previous_unwrapped as i128 + delta
        }
    };
    i64::try_from(value).context("unwrapped PlayItem PTS exceeds signed 64-bit range")
}

fn demux_pid_to_mixed_processors_internal<R, FO, FT, FA, FM, TP>(
    reader: R,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    mut processor: MixedAudioStreamProcessor,
    mut on_event: FO,
    mut on_truehd_au: FT,
    mut on_ac3_frame: FA,
    play_item_boundary_offsets: &[u64],
    mut physical_map: FM,
    mut on_transport_packet: TP,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    R: Read,
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
    FM: FnMut(PesSourcePosition, usize, u64) -> Result<Vec<PhysicalSourceSpan>>,
    TP: FnMut(u64, &[u8]) -> Result<()>,
{
    // PTS is a clip-local 33-bit clock. A playlist may join clips whose
    // clocks restart, so frame anchors must be unwrapped independently for
    // each PlayItem even though PES and codec state remain continuous.
    let mut clock_play_item: Option<usize> = None;
    let mut clock_previous: Option<(u64, i64)> = None;
    let mut current_pes_index: Option<u64> = None;
    let mut current_pes_unwrapped: Option<i64> = None;
    let report = crate::pes_events::demux_pid_with_events_for_playlist_and_transport_observer(
        reader, pid_schedule, pes_payload_prefix, play_item_boundary_offsets, |event| {
        on_event(event)?;
        match event {
            PesEvent::Payload {
                index, pts_90khz, pts_unwrapped_90khz, pes_payload_start,
                elementary_offset, bytes, source, ..
            } => {
                let physical = physical_map(source, bytes.len(), elementary_offset)?;
                let source_play_item = physical.iter().find_map(|span| span.play_item_index);
                if current_pes_index != Some(index) {
                    current_pes_index = Some(index);
                    if let Some(play_item) = source_play_item {
                        if clock_play_item != Some(play_item) {
                            clock_play_item = Some(play_item);
                            clock_previous = None;
                        }
                        current_pes_unwrapped = pts_90khz.map(|raw| -> Result<i64> {
                            let unwrapped = unwrap_playlist_pts(raw, clock_previous)?;
                            clock_previous = Some((raw, unwrapped));
                            Ok(unwrapped)
                        }).transpose()?;
                    } else {
                        current_pes_unwrapped = None;
                    }
                }
                let anchor_unwrapped = if source_play_item.is_some() {
                    current_pes_unwrapped
                } else {
                    // Preserve the original global unwrap for non-playlist
                    // readers that do not expose PlayItem provenance.
                    pts_unwrapped_90khz
                };
                processor.push_payload_event(
                    elementary_offset,
                    bytes,
                    Some(PesFrameAnchor {
                        index,
                        elementary_start: pes_payload_start,
                        pts_90khz,
                        pts_unwrapped_90khz: anchor_unwrapped,
                    }),
                    physical,
                    &mut on_truehd_au,
                    &mut on_ac3_frame,
                )?;
            }
            PesEvent::UnanchoredPayload { elementary_offset, bytes, source, .. } => {
                let physical = physical_map(source, bytes.len(), elementary_offset)?;
                processor.push_payload_event(
                    elementary_offset, bytes, None, physical,
                    &mut on_truehd_au, &mut on_ac3_frame,
                )?;
            }
            _ => {}
        }
        Ok(())
    }, &mut on_transport_packet)?;
    let (summary, truehd_summary) =
        processor.finish_with_provenance(&mut on_truehd_au, &mut on_ac3_frame)?;
    Ok((report, summary, truehd_summary))
}

/// Drive the processors from a generic Read source. PES provenance is retained;
/// physical file spans are empty because a generic reader has no segment map.
pub fn demux_pid_to_mixed_processors_with_provenance<R, FO, FT, FA>(
    reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    on_event: FO,
    on_truehd_au: FT,
    on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    R: Read,
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
{
    demux_pid_to_mixed_processors_internal(
        reader, &[(0, pid)], pes_payload_prefix, processor, on_event, on_truehd_au, on_ac3_frame,
        &[],
        |_, _, _| Ok(Vec::new()),
        |_, _| Ok(()),
    )
}

/// Compatibility API for consumers that do not need per-frame provenance.
pub fn demux_pid_to_mixed_processors<R, FO, FT, FA>(
    reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    mut on_event: FO,
    mut on_truehd_au: FT,
    mut on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    R: Read,
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
{
    demux_pid_to_mixed_processors_with_provenance(
        reader, pid, pes_payload_prefix, processor, &mut on_event,
        |au, _| on_truehd_au(au),
        |candidate, payload, _| on_ac3_frame(candidate, payload),
    )
}

/// Segmented-reader variant. The source map is sampled after each read so
/// payload callbacks can resolve packet byte ranges even when a TS packet itself
/// crosses a physical M2TS/PlayItem boundary.
pub fn demux_segmented_pid_to_mixed_processors_with_provenance<FO, FT, FA>(
    reader: &mut SegmentedReader,
    pid: u16,
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    on_event: FO,
    on_truehd_au: FT,
    on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
{
    demux_segmented_pid_schedule_to_mixed_processors_with_provenance(
        reader, &[(0, pid)], pes_payload_prefix, processor, on_event, on_truehd_au, on_ac3_frame,
    )
}

/// Playlist-aware segmented demux. The PID schedule is indexed by logical
/// source byte offset, allowing STN/CLPI-selected PIDs to change per PlayItem
/// without finalising the shared PES or codec processors.
pub fn demux_segmented_pid_schedule_to_mixed_processors_with_provenance<FO, FT, FA>(
    reader: &mut SegmentedReader,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    on_event: FO,
    on_truehd_au: FT,
    on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
{
    demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer(
        reader, pid_schedule, pes_payload_prefix, processor, on_event, on_truehd_au, on_ac3_frame, |_, _| Ok(()),
    )
}

/// Playlist-aware shared demux with a synchronous observer for every raw transport packet.
pub fn demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer<FO, FT, FA, TP>(
    reader: &mut SegmentedReader,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    mut on_event: FO,
    on_truehd_au: FT,
    on_ac3_frame: FA,
    on_transport_packet: TP,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>, FrameProvenance) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8], FrameProvenance) -> Result<()>,
    TP: FnMut(u64, &[u8]) -> Result<()>,
{
    let sources = reader.sources();
    let play_item_boundary_offsets = reader.logical_play_item_boundary_offsets()
        .context("reading source lengths for PlayItem boundary accounting")?;
    let initial_boundary_count = reader.segment_boundaries().len();
    let boundaries = Rc::new(RefCell::new(reader.segment_boundaries().to_vec()));
    let tracking_reader = BoundaryTrackingReader {
        inner: reader,
        boundaries: Rc::clone(&boundaries),
        last_boundary_count: initial_boundary_count,
    };
    let mut result = demux_pid_to_mixed_processors_internal(
        tracking_reader, pid_schedule, pes_payload_prefix, processor, &mut on_event,
        on_truehd_au, on_ac3_frame,
        &play_item_boundary_offsets,
        |source, payload_len, elementary_start| {
            physical_spans_for_payload(
                source, payload_len, elementary_start, &sources, &boundaries.borrow(),
            )
        },
        on_transport_packet,
    )?;
    result.0.source_segment_boundaries = reader.segment_boundaries().to_vec();
    Ok(result)
}

/// Compatibility segmented-reader API without frame provenance callbacks.
pub fn demux_segmented_pid_to_mixed_processors<FO, FT, FA>(
    reader: &mut SegmentedReader,
    pid: u16,
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    mut on_event: FO,
    mut on_truehd_au: FT,
    mut on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
{
    demux_segmented_pid_to_mixed_processors_with_provenance(
        reader, pid, pes_payload_prefix, processor, &mut on_event,
        |au, _| on_truehd_au(au),
        |candidate, payload, _| on_ac3_frame(candidate, payload),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_pts_unwrap_handles_rollover_and_explicit_clip_clock_reset() {
        let modulus = crate::timing::PTS_MODULUS;
        let before_wrap = modulus - 3;
        let after_wrap = unwrap_playlist_pts(4, Some((before_wrap, before_wrap as i64))).unwrap();
        assert_eq!(after_wrap, modulus as i64 + 4);

        // A new PlayItem starts a fresh local clock rather than extending the
        // preceding clip's unwrapped value.
        let restarted = unwrap_playlist_pts(120, None).unwrap();
        assert_eq!(restarted, 120);
    }

    fn ts_packet(pid: u16, cc: u8, pusi: bool, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = (((pid >> 8) as u8) & 0x1f) | if pusi { 0x40 } else { 0 };
        packet[2] = pid as u8;
        if payload.len() == 184 {
            packet[3] = 0x10 | (cc & 0x0f);
            packet[4..].copy_from_slice(payload);
        } else {
            packet[3] = 0x30 | (cc & 0x0f);
            let adaptation_len = 183 - payload.len();
            packet[4] = adaptation_len as u8;
            if adaptation_len > 0 { packet[5] = 0; }
            let start = 5 + adaptation_len;
            packet[start..start + payload.len()].copy_from_slice(payload);
        }
        packet
    }

    fn make_transport(source: &[u8], pes_chunk_size: usize) -> Vec<u8> {
        let pid = 0x1100;
        let mut transport = Vec::new();
        let mut cc = 0u8;
        for chunk in source.chunks(pes_chunk_size) {
            let declared = 3 + chunk.len();
            let mut pes = vec![
                0, 0, 1, 0xbd,
                (declared >> 8) as u8, declared as u8,
                0x80, 0, 0,
            ];
            pes.extend_from_slice(chunk);
            for (packet_index, packet_payload) in pes.chunks(184).enumerate() {
                transport.extend_from_slice(&ts_packet(pid, cc, packet_index == 0, packet_payload));
                cc = (cc + 1) & 0x0f;
            }
        }
        transport
    }

    #[test]
    fn mixed_processor_accepts_irregular_chunks_and_finishes_truehd_at_logical_eof() {
        let source = truehd::process::EXAMPLE_DATA;
        let mut processor = MixedAudioStreamProcessor::new();
        let mut au_count = 0usize;
        let mut ac3_count = 0usize;

        for chunk in source.chunks(37) {
            processor.push_payload(
                chunk,
                |_| { au_count += 1; Ok(()) },
                |_, _| { ac3_count += 1; Ok(()) },
            ).unwrap();
        }

        let (summary, truehd_summary) = processor.finish(
            |_| { au_count += 1; Ok(()) },
            |_, _| { ac3_count += 1; Ok(()) },
        ).unwrap();

        assert!(au_count > 0);
        assert_eq!(ac3_count, 0);
        assert_eq!(summary.demuxed_bytes, source.len() as u64);
        assert_eq!(summary.truehd_input_bytes, source.len());
        assert_eq!(truehd_summary.access_units, au_count);
    }

    #[test]
    fn source_mapping_rejects_ac3_removal_inside_truehd_access_unit() {
        let mut mappings = VecDeque::from([
            KeptRun { filtered_start: 0, filtered_end: 10, source_start: 0 },
            KeptRun { filtered_start: 10, filtered_end: 20, source_start: 14 },
        ]);
        let result = validate_and_retire_au_mapping(&mut mappings, 0, 20);
        assert!(result.is_err());
    }

    #[test]
    fn source_mapping_accepts_ac3_between_complete_access_units() {
        let mut mappings = VecDeque::from([
            KeptRun { filtered_start: 0, filtered_end: 10, source_start: 0 },
            KeptRun { filtered_start: 10, filtered_end: 20, source_start: 14 },
        ]);
        assert_eq!(validate_and_retire_au_mapping(&mut mappings, 0, 10).unwrap(), (0, 10));
        assert_eq!(validate_and_retire_au_mapping(&mut mappings, 10, 10).unwrap(), (14, 24));
        assert!(mappings.is_empty());
    }

    #[test]
    fn source_frame_provenance_collects_all_pes_and_physical_segments() {
        let spans = VecDeque::from([
            PayloadProvenanceSpan {
                elementary_start: 0,
                elementary_end: 5,
                pes: Some(PesFrameAnchor { index: 0, elementary_start: 0, pts_90khz: Some(90_000), pts_unwrapped_90khz: Some(90_000) }),
                physical_sources: vec![PhysicalSourceSpan {
                    elementary_start: 0, elementary_end: 5,
                    segment_index: 0, path: "a.m2ts".into(),
                    play_item_index: Some(0), clip_id: Some("00001".into()),
                    source_byte_start: 100, source_byte_end: 105,
                }],
            },
            PayloadProvenanceSpan {
                elementary_start: 5,
                elementary_end: 10,
                pes: Some(PesFrameAnchor { index: 1, elementary_start: 5, pts_90khz: Some(180_000), pts_unwrapped_90khz: Some(180_000) }),
                physical_sources: vec![PhysicalSourceSpan {
                    elementary_start: 5, elementary_end: 10,
                    segment_index: 1, path: "b.m2ts".into(),
                    play_item_index: Some(1), clip_id: Some("00002".into()),
                    source_byte_start: 0, source_byte_end: 5,
                }],
            },
        ]);
        let provenance = frame_provenance_for_range(&spans, 2, 8).unwrap();
        assert_eq!(provenance.pes_anchors, vec![
            PesFrameAnchor { index: 0, elementary_start: 0, pts_90khz: Some(90_000), pts_unwrapped_90khz: Some(90_000) },
            PesFrameAnchor { index: 1, elementary_start: 5, pts_90khz: Some(180_000), pts_unwrapped_90khz: Some(180_000) },
        ]);
        assert_eq!(provenance.physical_sources.len(), 2);
        assert_eq!(provenance.physical_sources[0].source_byte_start, 102);
        assert_eq!(provenance.physical_sources[0].source_byte_end, 105);
        assert_eq!(provenance.physical_sources[1].source_byte_start, 0);
        assert_eq!(provenance.physical_sources[1].source_byte_end, 3);
    }

    #[test]
    fn frame_provenance_promotes_only_an_exact_pes_start_to_an_au_anchor() {
        let provenance = FrameProvenance {
            elementary_start: 10,
            elementary_end: 20,
            pes_anchors: vec![
                PesFrameAnchor {
                    index: 4,
                    elementary_start: 10,
                    pts_90khz: Some(90_000),
                    pts_unwrapped_90khz: Some(90_000),
                },
                PesFrameAnchor {
                    index: 5,
                    elementary_start: 15,
                    pts_90khz: Some(180_000),
                    pts_unwrapped_90khz: Some(180_000),
                },
            ],
            initial_timestamp_prefix_anchor: None,
            physical_sources: Vec::new(),
        };
        assert_eq!(provenance.exact_pes_start_anchor().map(|anchor| anchor.index), Some(4));

        let mut non_anchored = provenance.clone();
        non_anchored.elementary_start = 11;
        assert!(non_anchored.exact_pes_start_anchor().is_none());
    }

    #[test]
    fn live_demux_attaches_multiple_pes_anchors_to_access_units() {
        let source = truehd::process::EXAMPLE_DATA;
        let transport = make_transport(source, 96);
        let mut multi_pes_au_count = 0usize;
        let (report, summary, truehd) = demux_pid_to_mixed_processors_with_provenance(
            std::io::Cursor::new(transport),
            0x1100,
            0,
            MixedAudioStreamProcessor::new(),
            |_| Ok(()),
            |_, provenance| {
                if provenance.pes_anchors.len() > 1 { multi_pes_au_count += 1; }
                Ok(())
            },
            |_, _, _| Ok(()),
        ).unwrap();
        assert!(report.pes_packets > 1);
        assert!(summary.demuxed_bytes > 0);
        assert!(multi_pes_au_count > 0, "fixture did not exercise an AU crossing PES boundaries");
        assert!(truehd.access_units > 0);
    }

    #[test]
    fn segmented_demux_maps_frame_ranges_to_both_playitem_sources() {
        let source = truehd::process::EXAMPLE_DATA;
        let transport = make_transport(source, 96);
        let split = transport.len() / 2;
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.m2ts");
        let second = dir.path().join("second.m2ts");
        std::fs::write(&first, &transport[..split]).unwrap();
        std::fs::write(&second, &transport[split..]).unwrap();
        let mut reader = SegmentedReader::with_sources([
            SegmentedSource::for_play_item(&first, 0, "00001"),
            SegmentedSource::for_play_item(&second, 1, "00002"),
        ]);
        let mut spans_crossing_sources = 0usize;
        let (report, _, _) = demux_segmented_pid_to_mixed_processors_with_provenance(
            &mut reader,
            0x1100,
            0,
            MixedAudioStreamProcessor::new(),
            |_| Ok(()),
            |_, provenance| {
                if provenance.physical_sources.iter().any(|span| span.play_item_index == Some(0))
                    && provenance.physical_sources.iter().any(|span| span.play_item_index == Some(1))
                {
                    spans_crossing_sources += 1;
                }
                Ok(())
            },
            |_, _, _| Ok(()),
        ).unwrap();
        assert_eq!(report.source_segment_boundaries.len(), 1);
        assert!(spans_crossing_sources > 0,
            "fixture did not produce an AU spanning the physical PlayItem source transition");
    }
}
