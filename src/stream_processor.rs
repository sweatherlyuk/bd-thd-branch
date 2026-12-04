//! Direct demux-to-codec streaming adapter.
//!
//! PES payload is sent through the incremental AC-3 scanner, then only the
//! non-AC-3 byte runs are fed to the stateful TrueHD processor. A compact
//! filtered-to-source run map is retained only while an AU is incomplete. If
//! AC-3 removal would split a TrueHD AU, source-range validation fails closed.

use anyhow::{ensure, Context, Result};
use std::collections::VecDeque;

use crate::audio_split::Ac3StreamScanner;
use crate::{
    Ac3Candidate, DemuxReport, PesEvent, TrueHdAccessUnit,
    TrueHdStreamProcessor, TrueHdStreamSummary,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MixedAudioStreamSummary {
    pub demuxed_bytes: u64,
    pub truehd_input_bytes: usize,
    pub ac3_frames: usize,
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

enum OrderedScanItem {
    Ac3(Ac3Candidate, Vec<u8>),
    TrueHdPayload(u64, Vec<u8>),
}

pub struct MixedAudioStreamProcessor {
    ac3: Ac3StreamScanner,
    truehd: TrueHdStreamProcessor,
    summary: MixedAudioStreamSummary,
    filtered_bytes: usize,
    kept_runs: VecDeque<KeptRun>,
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
            finished: false,
        }
    }

    /// Feed a demuxed elementary payload slice. The explicit source offset
    /// should be the PES event's elementary offset; calls must be contiguous.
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
        ensure!(!self.finished, "cannot feed mixed audio after logical EOF");
        ensure!(
            source_offset == self.summary.demuxed_bytes,
            "non-contiguous PES payload input: expected source offset {}, got {source_offset}",
            self.summary.demuxed_bytes
        );
        self.summary.demuxed_bytes = self.summary.demuxed_bytes
            .checked_add(bytes.len() as u64).context("demuxed byte count overflow")?;

        let scanned = self.ac3.push_bytes_with_frame_payloads(bytes);
        self.process_scan_output(scanned, &mut on_truehd_au, &mut on_ac3_frame)?;
        self.summary.truehd_input_bytes = self.truehd.summary().input_bytes;
        Ok(())
    }

    /// Convenience entry point for a contiguous elementary stream.
    pub fn push_payload<FA, FT>(
        &mut self,
        bytes: &[u8],
        on_truehd_au: FT,
        on_ac3_frame: FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        self.push_payload_at(self.summary.demuxed_bytes, bytes, on_truehd_au, on_ac3_frame)
    }

    fn process_scan_output<FA, FT>(
        &mut self,
        scanned: crate::audio_split::Ac3StreamScanOutput,
        on_truehd_au: &mut FT,
        on_ac3_frame: &mut FA,
    ) -> Result<()>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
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
                    on_ac3_frame(candidate, &bytes)?;
                    self.summary.ac3_frames = self.summary.ac3_frames.saturating_add(1);
                }
                OrderedScanItem::TrueHdPayload(source_start, bytes) => {
                    let filtered_start = self.filtered_bytes;
                    let filtered_end = filtered_start.checked_add(bytes.len())
                        .context("filtered TrueHD byte count overflow")?;
                    self.kept_runs.push_back(KeptRun {
                        filtered_start,
                        filtered_end,
                        source_start,
                    });
                    self.filtered_bytes = filtered_end;

                    let mappings = &mut self.kept_runs;
                    self.truehd.push_bytes(&bytes, |au| {
                        validate_and_retire_au_mapping(mappings, au.offset, au.bytes.len())?;
                        on_truehd_au(au)
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Finish the scanners exactly once at logical playlist EOF. Physical M2TS,
    /// PES and PlayItem boundaries must never call this method.
    pub fn finish<FA, FT>(
        &mut self,
        mut on_truehd_au: FT,
        mut on_ac3_frame: FA,
    ) -> Result<(MixedAudioStreamSummary, TrueHdStreamSummary)>
    where
        FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
        FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    {
        ensure!(!self.finished, "mixed audio processor was already finalised");
        let scanned = self.ac3.finish_with_frame_payloads();
        self.process_scan_output(scanned, &mut on_truehd_au, &mut on_ac3_frame)?;
        // Logical EOF is terminal even when final validation fails; the inner
        // scanner/extractor has already been finalised and must not be reused.
        self.finished = true;
        let mappings = &mut self.kept_runs;
        let truehd_summary = self.truehd.finish(|au| {
            validate_and_retire_au_mapping(mappings, au.offset, au.bytes.len())?;
            on_truehd_au(au)
        })?;
        ensure!(self.kept_runs.is_empty(), "unconsumed TrueHD source-provenance mappings remain at logical EOF");
        self.summary.truehd_input_bytes = truehd_summary.input_bytes;
        Ok((self.summary, truehd_summary))
    }

    pub fn summary(&self) -> MixedAudioStreamSummary { self.summary }
}

/// Playlist-ready variant that also attaches the segmented reader's physical
/// M2TS transition map to the returned demux report.
pub fn demux_segmented_pid_to_mixed_processors<FO, FT, FA>(
    reader: &mut crate::SegmentedReader,
    pid: u16,
    pes_payload_prefix: usize,
    processor: MixedAudioStreamProcessor,
    on_event: FO,
    on_truehd_au: FT,
    on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
{
    let mut result = demux_pid_to_mixed_processors(
        &mut *reader, pid, pes_payload_prefix, processor, on_event, on_truehd_au, on_ac3_frame,
    )?;
    result.0.source_segment_boundaries = reader.segment_boundaries().to_vec();
    Ok(result)
}

/// Drive the mixed TrueHD+AC-3 processors directly from live PES payload events.
/// The observer sees PES lifecycle/unanchored events as they arrive; codec
/// callbacks receive complete TrueHD AUs and CRC-valid AC-3 frames.
pub fn demux_pid_to_mixed_processors<R, FO, FT, FA>(
    reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    mut processor: MixedAudioStreamProcessor,
    mut on_event: FO,
    mut on_truehd_au: FT,
    mut on_ac3_frame: FA,
) -> Result<(DemuxReport, MixedAudioStreamSummary, TrueHdStreamSummary)>
where
    R: std::io::Read,
    FO: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    FT: FnMut(TrueHdAccessUnit<'_>) -> Result<()>,
    FA: FnMut(Ac3Candidate, &[u8]) -> Result<()>,
{
    let report = crate::demux_pid_with_events(reader, pid, pes_payload_prefix, |event| {
        on_event(event)?;
        match event {
            PesEvent::Payload { elementary_offset, bytes, .. }
            | PesEvent::UnanchoredPayload { elementary_offset, bytes, .. } => {
                processor.push_payload_at(
                    elementary_offset, bytes, &mut on_truehd_au, &mut on_ac3_frame,
                )?;
            }
            _ => {}
        }
        Ok(())
    })?;
    let (summary, truehd_summary) = processor.finish(&mut on_truehd_au, &mut on_ac3_frame)?;
    Ok((report, summary, truehd_summary))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn live_demux_drives_truehd_processor_without_a_pes_spool() {
        let pid = 0x1100;
        let source = truehd::process::EXAMPLE_DATA;
        let mut pes = vec![0, 0, 1, 0xbd, 0, 0, 0x80, 0, 0];
        pes.extend_from_slice(source);
        let mut transport = Vec::new();
        for (index, chunk) in pes.chunks(184).enumerate() {
            transport.extend_from_slice(&ts_packet(pid, (index & 0x0f) as u8, index == 0, chunk));
        }

        let mut start_events = 0usize;
        let mut end_events = 0usize;
        let mut au_count = 0usize;
        let mut ac3_count = 0usize;
        let (demux, summary, truehd) = demux_pid_to_mixed_processors(
            std::io::Cursor::new(transport),
            pid,
            0,
            MixedAudioStreamProcessor::new(),
            |event| {
                match event {
                    PesEvent::Start { .. } => start_events += 1,
                    PesEvent::End { .. } => end_events += 1,
                    _ => {}
                }
                Ok(())
            },
            |_| { au_count += 1; Ok(()) },
            |_, _| { ac3_count += 1; Ok(()) },
        ).unwrap();

        assert_eq!(start_events, 1);
        assert_eq!(end_events, 1);
        assert!(au_count > 0);
        assert_eq!(ac3_count, 0);
        assert_eq!(demux.elementary_bytes, source.len() as u64);
        assert_eq!(summary.demuxed_bytes, source.len() as u64);
        assert_eq!(truehd.access_units, au_count);
    }

    #[test]
    fn processor_rejects_payload_after_logical_eof() {
        let mut processor = MixedAudioStreamProcessor::new();
        assert!(processor.finish(|_| Ok(()), |_, _| Ok(())).is_err());
        assert!(processor.push_payload(&[], |_| Ok(()), |_, _| Ok(())).is_err());
    }
}
