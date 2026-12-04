//! Direct demux-to-codec streaming adapter.
//!
//! This adapter keeps the AC-3 scanner in front of the TrueHD extractor: only
//! bytes not classified as complete CRC-valid AC-3 frames are forwarded to the
//! stateful TrueHD processor. Both processors are driven synchronously from PES
//! payload events and neither requires an elementary-stream spool.

use anyhow::{ensure, Result};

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

pub struct MixedAudioStreamProcessor {
    ac3: Ac3StreamScanner,
    truehd: TrueHdStreamProcessor,
    summary: MixedAudioStreamSummary,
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
            finished: false,
        }
    }

    /// Feed a demuxed elementary payload slice. Complete CRC-valid AC-3 frames
    /// are delivered separately; all remaining bytes are forwarded in order to
    /// the TrueHD extractor/parser/decoder.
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
        ensure!(!self.finished, "cannot feed mixed audio after logical EOF");
        self.summary.demuxed_bytes = self.summary.demuxed_bytes
            .checked_add(bytes.len() as u64).ok_or_else(|| anyhow::anyhow!("demuxed byte count overflow"))?;

        let scanned = self.ac3.push_bytes_with_frame_payloads(bytes);
        for (candidate, payload) in scanned.ac3_frame_payloads {
            on_ac3_frame(candidate, &payload)?;
            self.summary.ac3_frames = self.summary.ac3_frames.saturating_add(1);
        }
        for (_source_offset, payload) in scanned.payload_runs {
            self.truehd.push_bytes(&payload, |au| on_truehd_au(au))?;
        }
        self.summary.truehd_input_bytes = self.truehd.summary().input_bytes;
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
        for (candidate, payload) in scanned.ac3_frame_payloads {
            on_ac3_frame(candidate, &payload)?;
            self.summary.ac3_frames = self.summary.ac3_frames.saturating_add(1);
        }
        for (_source_offset, payload) in scanned.payload_runs {
            self.truehd.push_bytes(&payload, |au| on_truehd_au(au))?;
        }
        let truehd_summary = self.truehd.finish(|au| on_truehd_au(au))?;
        self.summary.truehd_input_bytes = truehd_summary.input_bytes;
        self.finished = true;
        Ok((self.summary, truehd_summary))
    }

    pub fn summary(&self) -> MixedAudioStreamSummary { self.summary }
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
        match event {
            PesEvent::Payload { bytes, .. } | PesEvent::UnanchoredPayload { bytes, .. } => {
                processor.push_payload(bytes, &mut on_truehd_au, &mut on_ac3_frame)?;
            }
            _ => {}
        }
        on_event(event)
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
    fn processor_rejects_payload_after_logical_eof() {
        let mut processor = MixedAudioStreamProcessor::new();
        assert!(processor.finish(|_| Ok(()), |_, _| Ok(())).is_err());
        assert!(processor.push_payload(&[], |_| Ok(()), |_, _| Ok(())).is_err());
    }
}
