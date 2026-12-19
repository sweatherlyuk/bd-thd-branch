//! Playlist-wide streaming driver.
//!
//! A playlist is exposed as one logical transport stream, not as overlapping
//! two-PlayItem windows. One PES demuxer and one mixed-codec processor run from
//! the first selected PlayItem through the final selected PlayItem; only the
//! final logical EOF finalises PES, AC-3 and TrueHD state.
//!
//! The selected audio PID may change between PlayItems. Packet routing follows
//! the per-item STN/CLPI selection while the PES assembler and codec processors
//! remain alive across the entire playlist.

use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::PathBuf;

use crate::{
    DemuxReport, DiscardPlaylistFrameSink, InterleavedFrameSink, InterleavedStreamMergeReport,
    MixedAudioStreamProcessor, MixedAudioStreamSummary, PesEvent, PlayItemTiming,
    PlaylistFrameObserver, PlaylistStreamWriter, PlaylistStreamWriterReport, SegmentedReader,
    SegmentedSource, FrameMatchingStrategy, StreamCodec, StreamPlaylistItem, TrueHdStreamSummary,
    stream_playlist::{TeePlaylistFrameSink, TrueHdRepairingFrameSink},
};

/// One selected MPLS PlayItem and its corresponding physical M2TS source.
#[derive(Debug, Clone)]
pub struct PlaylistStreamSourceItem {
    pub stream_path: PathBuf,
    pub timing: PlayItemTiming,
    pub clip_id: String,
    pub connection_condition: Option<u8>,
    pub audio_pid: u16,
    /// Selected MPLS primary-video PID, when unambiguous.
    pub video_pid: Option<u16>,
    /// Selected MPLS primary-video stream coding type, when unambiguous.
    pub video_coding_type: Option<u8>,
}

/// Validated, non-overlapping playlist-order input for the streaming runner.
#[derive(Debug, Clone)]
pub struct PlaylistStreamPlan {
    items: Vec<PlaylistStreamSourceItem>,
    audio_pid: u16,
    frame_matching_strategy: FrameMatchingStrategy,
    reverse_truehd_duplicate_drop: bool,
    repair_truehd_lossless_checks: bool,
}


fn attach_truehd_repair_report(
    report: &mut PlaylistStreamWriterReport,
    repair: &std::rc::Rc<std::cell::RefCell<crate::stream_playlist::TrueHdOutputRepairReport>>,
) {
    let repair = repair.borrow();
    if repair.enabled {
        report.truehd_lossless_check_count = Some(repair.lossless_checks_examined);
        report.truehd_lossless_check_mismatch_count = Some(repair.lossless_check_mismatches);
        report.truehd_lossless_mismatch_details = repair.lossless_mismatch_details.clone();
        report.truehd_lossless_mismatch_details_omitted = repair.lossless_mismatch_details_omitted;
        report.truehd_modified_access_unit_count = Some(repair.modified_access_unit_count);
        report.truehd_modified_byte_count = Some(repair.modified_byte_count);
        report.truehd_modified_access_units = repair.modified_access_units.clone();
        report.truehd_modified_access_units_omitted = repair.modified_access_units_omitted;
        report.truehd_restart_headers_repaired = Some(repair.restart_headers_patched);
        report.truehd_substreams_reintegrity_updated = Some(repair.substreams_reintegrity_updated);
        report.truehd_branch_restart_output_offsets = repair.branch_restart_output_offsets.clone();
        report.truehd_branch_restart_check_comparisons = repair.branch_restart_check_comparisons.clone();
    }
    report.truehd_output_validation = repair.validation_summary.clone();
}

impl PlaylistStreamPlan {
    pub fn new(items: Vec<PlaylistStreamSourceItem>) -> Result<Self> {
        Self::new_with_strategy(items, FrameMatchingStrategy::Pcm)
    }

    pub fn new_with_strategy(
        items: Vec<PlaylistStreamSourceItem>,
        frame_matching_strategy: FrameMatchingStrategy,
    ) -> Result<Self> {
        ensure!(!items.is_empty(), "playlist streaming plan has no PlayItems");
        let audio_pid = items[0].audio_pid;
        ensure!(audio_pid <= 0x1fff, "playlist audio PID is outside the TS PID range");
        for (position, item) in items.iter().enumerate() {
            ensure!(item.timing.play_item_index > 0,
                "playlist streaming PlayItem indices are one-based");
            ensure!(item.timing.play_item_index == position + 1,
                "playlist streaming plan must contain every PlayItem exactly once and in order");
            ensure!(item.timing.out_time_45khz > item.timing.in_time_45khz,
                "PlayItem {} has a non-positive IN/OUT interval", item.timing.play_item_index);
            ensure!(item.audio_pid <= 0x1fff,
                "PlayItem {} selected audio PID is outside the TS PID range",
                item.timing.play_item_index);
            ensure!(item.video_pid.is_none_or(|pid| pid <= 0x1fff),
                "PlayItem {} selected video PID is outside the TS PID range",
                item.timing.play_item_index);
            ensure!(!item.clip_id.is_empty(), "PlayItem {} has an empty clip identity",
                item.timing.play_item_index);
        }
        Ok(Self {
            items, audio_pid, frame_matching_strategy,
            reverse_truehd_duplicate_drop: false,
            repair_truehd_lossless_checks: false,
        })
    }

    /// Reverse which side of a confirmed TrueHD duplicate is dropped.
    /// The default preserves the established sync-dependent selection policy.
    pub fn with_reverse_truehd_duplicate_drop(mut self, enabled: bool) -> Self {
        self.reverse_truehd_duplicate_drop = enabled;
        self
    }

    /// Enable lossless-check and dependent integrity regeneration as each selected
    /// TrueHD AU is written. Disabled mode preserves every original embedded value.
    pub fn with_truehd_lossless_repair(mut self, enabled: bool) -> Self {
        self.repair_truehd_lossless_checks = enabled;
        self
    }

    pub fn audio_pid(&self) -> u16 {
        self.audio_pid
    }

    /// Resolve the per-PlayItem PID schedule against the concatenated physical
    /// source lengths. Empty sources at the same logical offset collapse to the
    /// last non-empty PlayItem's PID because they contribute no TS packets.
    pub fn pid_schedule(&self) -> Result<Vec<(u64, u16)>> {
        let mut schedule = vec![(0, self.items[0].audio_pid)];
        let mut offset = 0u64;
        for item in self.items.iter().skip(1) {
            let previous = self.items.iter().find(|candidate|
                candidate.timing.play_item_index + 1 == item.timing.play_item_index
            ).context("playlist PID schedule has a missing preceding PlayItem")?;
            offset = offset.checked_add(std::fs::metadata(&previous.stream_path)
                .with_context(|| format!("reading source length for {}", previous.stream_path.display()))?
                .len()).context("playlist source byte offset overflow")?;
            if let Some(last) = schedule.last_mut().filter(|last| last.0 == offset) {
                last.1 = item.audio_pid;
            } else {
                schedule.push((offset, item.audio_pid));
            }
        }
        Ok(schedule)
    }

    /// Source descriptors intentionally preserve repeated clip paths as
    /// separate logical PlayItems. No file is opened or copied here.
    pub fn sources(&self) -> Vec<SegmentedSource> {
        self.items.iter().map(|item| SegmentedSource::for_play_item(
            &item.stream_path,
            item.timing.play_item_index,
            item.clip_id.clone(),
        )).collect()
    }

    fn stream_items(&self) -> Vec<StreamPlaylistItem> {
        self.items.iter().map(|item| StreamPlaylistItem {
            timing: item.timing,
            clip_id: item.clip_id.clone(),
            connection_condition: item.connection_condition,
            frame_matching_strategy: self.frame_matching_strategy,
        }).collect()
    }
}

/// Reports for one complete playlist-wide demux/codec pass.
#[derive(Debug, Clone)]
pub struct PlaylistStreamRunReport {
    pub demux: DemuxReport,
    pub mixed_audio: MixedAudioStreamSummary,
    pub truehd: TrueHdStreamSummary,
    pub truehd_writer: PlaylistStreamWriterReport,
    pub ac3_writer: PlaylistStreamWriterReport,
}

/// Output sinks and reports from a completed playlist-wide streaming pass.
pub struct PlaylistStreamRunOutput<TrueHdOutput, Ac3Output> {
    pub report: PlaylistStreamRunReport,
    pub truehd_output: TrueHdOutput,
    pub ac3_output: Ac3Output,
}

/// Combined output from the PTS-ordered TrueHD/AC-3 playlist runner.
pub struct PlaylistInterleavedStreamRunOutput<Output> {
    pub report: PlaylistStreamRunReport,
    pub interleaved_merge: InterleavedStreamMergeReport,
    pub output: Output,
}

/// Interleaved output plus separate codec outputs, all from one source pass.
pub struct PlaylistInterleavedAndSeparateStreamRunOutput<TrueHdOutput, Ac3Output, InterleavedOutput> {
    pub report: PlaylistStreamRunReport,
    pub interleaved_merge: InterleavedStreamMergeReport,
    pub truehd_output: TrueHdOutput,
    pub ac3_output: Ac3Output,
    pub interleaved_output: InterleavedOutput,
}

impl PlaylistStreamPlan {
    /// Run the playlist with the same reconstructed-PTS ordering as the
    /// established interleaved assembler. The online merger holds only frames
    /// beyond the two-codec PTS watermark and fails closed at its hard memory cap.
    pub fn run_interleaved<Output, EventCallback>(
        self,
        output: Output,
        mut on_event: EventCallback,
    ) -> Result<PlaylistInterleavedStreamRunOutput<Output>>
    where
        Output: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let repair_enabled = self.repair_truehd_lossless_checks;
        let reverse_drop = self.reverse_truehd_duplicate_drop;
        let reverse_drop = self.reverse_truehd_duplicate_drop;
        let mut reader = SegmentedReader::with_sources(self.sources());
        let (truehd_sink, ac3_sink, merge_handle) = InterleavedFrameSink::pair(output);
        let (truehd_sink, repair_report) = TrueHdRepairingFrameSink::new(truehd_sink, repair_enabled)?;
        let mut truehd_writer =
            PlaylistStreamWriter::new_with_reverse_truehd_duplicate_drop(
                StreamCodec::TrueHd, items.clone(), truehd_sink, reverse_drop,
            )?;
        let mut ac3_writer =
            PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_sink)?;

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_provenance(
                &mut reader,
                &pid_schedule,
                0,
                MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
            ).context("processing playlist-wide interleaved audio stream")?;

        let mut truehd_writer_report = truehd_writer.finish()?;
        let ac3_writer_report = ac3_writer.finish()?;
        drop(truehd_writer.into_inner()?.into_inner());
        attach_truehd_repair_report(&mut truehd_writer_report, &repair_report);
        drop(ac3_writer.into_inner()?);
        let (interleaved_merge, output) = merge_handle.finish()?;

        Ok(PlaylistInterleavedStreamRunOutput {
            report: PlaylistStreamRunReport {
                demux,
                mixed_audio,
                truehd,
                truehd_writer: truehd_writer_report,
                ac3_writer: ac3_writer_report,
            },
            interleaved_merge,
            output,
        })
    }

    /// Produce separate TrueHD/AC-3 outputs and their PTS-ordered interleaving
    /// from one stateful demux/codec pass.
    pub fn run_interleaved_with_separate_outputs<TrueHdOutput, Ac3Output, InterleavedOutput, EventCallback>(
        self,
        truehd_output: TrueHdOutput,
        ac3_output: Ac3Output,
        interleaved_output: InterleavedOutput,
        mut on_event: EventCallback,
    ) -> Result<PlaylistInterleavedAndSeparateStreamRunOutput<TrueHdOutput, Ac3Output, InterleavedOutput>>
    where
        TrueHdOutput: Write,
        Ac3Output: Write,
        InterleavedOutput: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let repair_enabled = self.repair_truehd_lossless_checks;
        let reverse_drop = self.reverse_truehd_duplicate_drop;
        let mut reader = SegmentedReader::with_sources(self.sources());
        let (truehd_merge_sink, ac3_merge_sink, merge_handle) =
            InterleavedFrameSink::pair(interleaved_output);
        let truehd_sink = TeePlaylistFrameSink::new(truehd_output, truehd_merge_sink);
        let (truehd_sink, repair_report) = TrueHdRepairingFrameSink::new(truehd_sink, repair_enabled)?;
        let ac3_sink = TeePlaylistFrameSink::new(ac3_output, ac3_merge_sink);
        let mut truehd_writer =
            PlaylistStreamWriter::new_with_reverse_truehd_duplicate_drop(
                StreamCodec::TrueHd, items.clone(), truehd_sink, reverse_drop,
            )?;
        let mut ac3_writer =
            PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_sink)?;

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_provenance(
                &mut reader,
                &pid_schedule,
                0,
                MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
            ).context("processing playlist-wide separate and interleaved audio outputs")?;

        let mut truehd_writer_report = truehd_writer.finish()?;
        let ac3_writer_report = ac3_writer.finish()?;
        let truehd_sinks = truehd_writer.into_inner()?.into_inner();
        attach_truehd_repair_report(&mut truehd_writer_report, &repair_report);
        let ac3_sinks = ac3_writer.into_inner()?;
        let (truehd_output, truehd_merge_sink) = truehd_sinks.into_parts();
        let (ac3_output, ac3_merge_sink) = ac3_sinks.into_parts();
        drop(truehd_merge_sink);
        drop(ac3_merge_sink);
        let (interleaved_merge, interleaved_output) = merge_handle.finish()?;

        Ok(PlaylistInterleavedAndSeparateStreamRunOutput {
            report: PlaylistStreamRunReport {
                demux,
                mixed_audio,
                truehd,
                truehd_writer: truehd_writer_report,
                ac3_writer: ac3_writer_report,
            },
            interleaved_merge,
            truehd_output,
            ac3_output,
            interleaved_output,
        })
    }

    /// Run the authoritative playlist audio pipeline without retaining output bytes.
    ///
    /// This is the diagnostic counterpart to `run`: it uses the same segmented
    /// reader, PID schedule, PES demux, mixed codec processor, playlist PTS mapper,
    /// IN/OUT window handling and boundary selector, but sends selected frames to
    /// discard sinks. Observers receive the exact mapped candidates and selector
    /// decisions synchronously; they must not retain unbounded frame/PCM data.
    pub fn run_observed<TrueHdObserver, Ac3Observer, EventCallback>(
        self,
        truehd_observer: TrueHdObserver,
        ac3_observer: Ac3Observer,
        on_event: EventCallback,
    ) -> Result<PlaylistStreamRunReport>
    where
        TrueHdObserver: PlaylistFrameObserver + 'static,
        Ac3Observer: PlaylistFrameObserver + 'static,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        self.run_observed_with_transport_packets(
            truehd_observer, ac3_observer, on_event, |_, _| Ok(()),
        )
    }

    /// Diagnostic run that also exposes raw transport packets from the same
    /// SegmentedReader traversal. The callback is synchronous and must not
    /// retain packet slices after it returns.
    pub fn run_observed_with_transport_packets<TrueHdObserver, Ac3Observer, EventCallback, PacketCallback>(
        self,
        mut truehd_observer: TrueHdObserver,
        mut ac3_observer: Ac3Observer,
        mut on_event: EventCallback,
        mut on_transport_packet: PacketCallback,
    ) -> Result<PlaylistStreamRunReport>
    where
        TrueHdObserver: PlaylistFrameObserver + 'static,
        Ac3Observer: PlaylistFrameObserver + 'static,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
        PacketCallback: FnMut(u64, &[u8]) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let mut reader = SegmentedReader::with_sources(self.sources());
        let mut truehd_writer = PlaylistStreamWriter::new(
            StreamCodec::TrueHd, items.clone(), DiscardPlaylistFrameSink,
        )?;
        let mut ac3_writer = PlaylistStreamWriter::new(
            StreamCodec::Ac3, items, DiscardPlaylistFrameSink,
        )?;
        truehd_writer.set_observer(truehd_observer);
        ac3_writer.set_observer(ac3_observer);

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer(
                &mut reader,
                &pid_schedule,
                0,
                MixedAudioStreamProcessor::new_diagnostic(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
                &mut on_transport_packet,
            ).context("observing playlist-wide segmented audio and video transport stream")?;

        let truehd_writer_report = truehd_writer.finish()?;
        let ac3_writer_report = ac3_writer.finish()?;
        let _truehd_sink = truehd_writer.into_inner()?;
        let _ac3_sink = ac3_writer.into_inner()?;

        Ok(PlaylistStreamRunReport {
            demux,
            mixed_audio,
            truehd,
            truehd_writer: truehd_writer_report,
            ac3_writer: ac3_writer_report,
        })
    }

    /// Production runner that also forwards raw transport packets to a bounded observer.
    pub fn run_with_transport_packets<TrueHdOutput, Ac3Output, EventCallback, PacketCallback>(
        self, truehd_output: TrueHdOutput, ac3_output: Ac3Output,
        mut on_event: EventCallback, mut on_transport_packet: PacketCallback,
    ) -> Result<PlaylistStreamRunOutput<TrueHdOutput, Ac3Output>>
    where
        TrueHdOutput: Write, Ac3Output: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
        PacketCallback: FnMut(u64, &[u8]) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let repair_enabled = self.repair_truehd_lossless_checks;
        let reverse_drop = self.reverse_truehd_duplicate_drop;
        let mut reader = SegmentedReader::with_sources(self.sources());
        let (truehd_sink, repair_report) = TrueHdRepairingFrameSink::new(truehd_output, repair_enabled)?;
        let mut truehd_writer = PlaylistStreamWriter::new_with_reverse_truehd_duplicate_drop(
            StreamCodec::TrueHd, items.clone(), truehd_sink, reverse_drop,
        )?;
        let mut ac3_writer = PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_output)?;
        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer(
                &mut reader, &pid_schedule, 0, MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| { truehd_writer.push_truehd_au(au, provenance)?; Ok(()) },
                |candidate, bytes, provenance| { ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?; Ok(()) },
                &mut on_transport_packet,
            ).context("processing playlist-wide segmented audio/video stream")?;
        let mut truehd_writer_report = truehd_writer.finish()?;
        let truehd_output = truehd_writer.into_inner()?.into_inner();
        attach_truehd_repair_report(&mut truehd_writer_report, &repair_report);
        let ac3_writer_report = ac3_writer.finish()?;
        let ac3_output = ac3_writer.into_inner()?;
        Ok(PlaylistStreamRunOutput {
            report: PlaylistStreamRunReport { demux, mixed_audio, truehd,
                truehd_writer: truehd_writer_report, ac3_writer: ac3_writer_report },
            truehd_output, ac3_output,
        })
    }

    /// Interleaved production runner with same-pass raw transport packet observation.
    pub fn run_interleaved_with_separate_outputs_and_transport_packets<TrueHdOutput, Ac3Output, InterleavedOutput, EventCallback, PacketCallback>(
        self, truehd_output: TrueHdOutput, ac3_output: Ac3Output, interleaved_output: InterleavedOutput,
        mut on_event: EventCallback, mut on_transport_packet: PacketCallback,
    ) -> Result<PlaylistInterleavedAndSeparateStreamRunOutput<TrueHdOutput, Ac3Output, InterleavedOutput>>
    where
        TrueHdOutput: Write, Ac3Output: Write, InterleavedOutput: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
        PacketCallback: FnMut(u64, &[u8]) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let repair_enabled = self.repair_truehd_lossless_checks;
        let reverse_drop = self.reverse_truehd_duplicate_drop;
        let mut reader = SegmentedReader::with_sources(self.sources());
        let (truehd_merge_sink, ac3_merge_sink, merge_handle) = InterleavedFrameSink::pair(interleaved_output);
        let truehd_sink = TeePlaylistFrameSink::new(truehd_output, truehd_merge_sink);
        let (truehd_sink, repair_report) = TrueHdRepairingFrameSink::new(truehd_sink, repair_enabled)?;
        let ac3_sink = TeePlaylistFrameSink::new(ac3_output, ac3_merge_sink);
        let mut truehd_writer = PlaylistStreamWriter::new_with_reverse_truehd_duplicate_drop(
            StreamCodec::TrueHd, items.clone(), truehd_sink, reverse_drop,
        )?;
        let mut ac3_writer = PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_sink)?;
        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_transport_observer(
                &mut reader, &pid_schedule, 0, MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| { truehd_writer.push_truehd_au(au, provenance)?; Ok(()) },
                |candidate, bytes, provenance| { ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?; Ok(()) },
                &mut on_transport_packet,
            ).context("processing playlist-wide separate/interleaved audio and video outputs")?;
        let mut truehd_writer_report = truehd_writer.finish()?;
        let ac3_writer_report = ac3_writer.finish()?;
        let truehd_sinks = truehd_writer.into_inner()?.into_inner();
        attach_truehd_repair_report(&mut truehd_writer_report, &repair_report);
        let ac3_sinks = ac3_writer.into_inner()?;
        let (truehd_output, truehd_merge_sink) = truehd_sinks.into_parts();
        let (ac3_output, ac3_merge_sink) = ac3_sinks.into_parts();
        drop(truehd_merge_sink); drop(ac3_merge_sink);
        let (interleaved_merge, interleaved_output) = merge_handle.finish()?;
        Ok(PlaylistInterleavedAndSeparateStreamRunOutput {
            report: PlaylistStreamRunReport { demux, mixed_audio, truehd,
                truehd_writer: truehd_writer_report, ac3_writer: ac3_writer_report },
            interleaved_merge, truehd_output, ac3_output, interleaved_output,
        })
    }

    /// Run the production pipeline with optional decision observers attached to
    /// the same writers used for output. This is useful for proving that
    /// diagnostics observe, rather than reconstruct, production decisions.
    pub fn run_with_observers<TrueHdOutput, Ac3Output, TrueHdObserver, Ac3Observer, EventCallback>(
        self,
        truehd_output: TrueHdOutput,
        ac3_output: Ac3Output,
        mut truehd_observer: TrueHdObserver,
        mut ac3_observer: Ac3Observer,
        mut on_event: EventCallback,
    ) -> Result<PlaylistStreamRunOutput<TrueHdOutput, Ac3Output>>
    where
        TrueHdOutput: Write,
        Ac3Output: Write,
        TrueHdObserver: PlaylistFrameObserver + 'static,
        Ac3Observer: PlaylistFrameObserver + 'static,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let mut reader = SegmentedReader::with_sources(self.sources());
        let mut truehd_writer =
            PlaylistStreamWriter::new(StreamCodec::TrueHd, items.clone(), truehd_output)?;
        let mut ac3_writer =
            PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_output)?;
        truehd_writer.set_observer(truehd_observer);
        ac3_writer.set_observer(ac3_observer);

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_provenance(
                &mut reader,
                &pid_schedule,
                0,
                MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
            ).context("processing playlist-wide audio stream with decision observers")?;

        let truehd_writer_report = truehd_writer.finish()?;
        let truehd_output = truehd_writer.into_inner()?;
        let ac3_writer_report = ac3_writer.finish()?;
        let ac3_output = ac3_writer.into_inner()?;

        Ok(PlaylistStreamRunOutput {
            report: PlaylistStreamRunReport {
                demux,
                mixed_audio,
                truehd,
                truehd_writer: truehd_writer_report,
                ac3_writer: ac3_writer_report,
            },
            truehd_output,
            ac3_output,
        })
    }

    /// Run one stateful demux/processor across every PlayItem source.
    ///
    /// The TrueHD output is required. Supply an AC-3 sink only when the selected
    /// playlist stream is expected to contain an AC-3 core. Both writers receive
    /// frames synchronously from the live processor; compressed payloads are not
    /// collected into a playlist-wide frame store.
    pub fn run<TrueHdOutput, Ac3Output, EventCallback>(
        self,
        truehd_output: TrueHdOutput,
        ac3_output: Ac3Output,
        mut on_event: EventCallback,
    ) -> Result<PlaylistStreamRunOutput<TrueHdOutput, Ac3Output>>
    where
        TrueHdOutput: Write,
        Ac3Output: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        let pid_schedule = self.pid_schedule()?;
        let items = self.stream_items();
        let mut reader = SegmentedReader::with_sources(self.sources());
        let mut truehd_writer =
            PlaylistStreamWriter::new(StreamCodec::TrueHd, items.clone(), truehd_output)?;
        let mut ac3_writer =
            PlaylistStreamWriter::new(StreamCodec::Ac3, items, ac3_output)?;

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_schedule_to_mixed_processors_with_provenance(
                &mut reader,
                &pid_schedule,
                0,
                MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    ac3_writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
            ).context("processing playlist-wide segmented audio stream")?;

        let truehd_writer_report = truehd_writer.finish()?;
        let truehd_output = truehd_writer.into_inner()?;
        let ac3_writer_report = ac3_writer.finish()?;
        let ac3_output = ac3_writer.into_inner()?;

        Ok(PlaylistStreamRunOutput {
            report: PlaylistStreamRunReport {
                demux,
                mixed_audio,
                truehd,
                truehd_writer: truehd_writer_report,
                ac3_writer: ac3_writer_report,
            },
            truehd_output,
            ac3_output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    fn item(index: usize, path: &str, pid: u16) -> PlaylistStreamSourceItem {
        PlaylistStreamSourceItem {
            stream_path: PathBuf::from(path),
            timing: PlayItemTiming {
                play_item_index: index,
                in_time_45khz: 0,
                out_time_45khz: 45_000,
            },
            clip_id: format!("{index:05}"),
            connection_condition: Some(if index == 1 { 0 } else { 5 }),
            audio_pid: pid,
            video_pid: None,
            video_coding_type: None,
        }
    }

    fn encode_pts(pts: u64) -> [u8; 5] {
        [
            ((((pts >> 30) & 0x07) << 1) as u8) | 0x21,
            (pts >> 22) as u8,
            ((((pts >> 15) & 0x7f) << 1) as u8) | 1,
            (pts >> 7) as u8,
            (((pts & 0x7f) << 1) as u8) | 1,
        ]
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

    fn truehd_transport(pid: u16, elementary: &[u8]) -> Vec<u8> {
        let pts = encode_pts(0);
        let pes_length = elementary.len() + 8;
        assert!(pes_length <= u16::MAX as usize);
        let mut pes = vec![
            0, 0, 1, 0xbd,
            (pes_length >> 8) as u8, pes_length as u8,
            0x80, 0x80, 5,
        ];
        pes.extend_from_slice(&pts);
        pes.extend_from_slice(elementary);
        let mut transport = Vec::new();
        for (index, chunk) in pes.chunks(184).enumerate() {
            transport.extend_from_slice(&ts_packet(pid, (index & 0x0f) as u8, index == 0, chunk));
        }
        transport
    }

    #[derive(Clone, Default)]
    struct DecisionRecorder {
        decisions: Rc<RefCell<Vec<crate::FrameSelectionDecision>>>,
        prefixes: Rc<RefCell<Vec<(usize, bool)>>>,
    }

    impl PlaylistFrameObserver for DecisionRecorder {
        fn on_frame(&mut self, frame: &crate::StreamFrame) -> Result<()> {
            self.prefixes.borrow_mut().push((
                frame.play_item_index, frame.truehd_initial_timestamp_prefix,
            ));
            Ok(())
        }

        fn on_selection_decision(&mut self, decision: &crate::FrameSelectionDecision) -> Result<()> {
            self.decisions.borrow_mut().push(decision.clone());
            Ok(())
        }
    }

    #[test]
    fn observed_diagnostic_runner_matches_process_selection_without_audio_spools() {
        let directory = tempfile::tempdir().unwrap();
        let first_source = directory.path().join("first.m2ts");
        let second_source = directory.path().join("second.m2ts");
        let transport = truehd_transport(0x1100, truehd::process::EXAMPLE_DATA);
        std::fs::write(&first_source, &transport).unwrap();
        std::fs::write(&second_source, &transport).unwrap();

        let plan = PlaylistStreamPlan::new(vec![
            PlaylistStreamSourceItem {
                stream_path: first_source,
                timing: PlayItemTiming {
                    play_item_index: 1,
                    in_time_45khz: 0,
                    out_time_45khz: 45_000,
                },
                clip_id: "00001".into(),
                connection_condition: Some(0),
                audio_pid: 0x1100,
                video_pid: None,
                video_coding_type: None,
            },
            PlaylistStreamSourceItem {
                stream_path: second_source,
                timing: PlayItemTiming {
                    play_item_index: 2,
                    in_time_45khz: 0,
                    out_time_45khz: 45_000,
                },
                clip_id: "00002".into(),
                connection_condition: Some(5),
                audio_pid: 0x1100,
                video_pid: None,
                video_coding_type: None,
            },
        ]).unwrap();

        let process_recorder = DecisionRecorder::default();
        let process_decisions = process_recorder.decisions.clone();
        let process_output = plan.clone().run_with_observers(
            Vec::new(),
            Vec::new(),
            process_recorder,
            DecisionRecorder::default(),
            |_| Ok(()),
        ).unwrap();
        let diagnostic_recorder = DecisionRecorder::default();
        let observed_decisions = diagnostic_recorder.decisions.clone();
        let observed_prefixes = diagnostic_recorder.prefixes.clone();
        let diagnostic_report = plan.run_observed(
            diagnostic_recorder,
            DecisionRecorder::default(),
            |_| Ok(()),
        ).unwrap();

        assert_eq!(
            *observed_decisions.borrow(),
            *process_decisions.borrow(),
            "diagnose must report the exact ordered production selector decisions",
        );
        assert_eq!(
            diagnostic_report.truehd_writer.selected_frame_count,
            process_output.report.truehd_writer.selected_frame_count,
        );
        assert_eq!(
            diagnostic_report.truehd_writer.dropped_frame_count,
            process_output.report.truehd_writer.dropped_frame_count,
        );
        assert_eq!(
            diagnostic_report.truehd_writer.output_bytes as usize,
            process_output.truehd_output.len(),
        );
        assert_eq!(
            observed_decisions.borrow().len(),
            diagnostic_report.truehd_writer.selected_frame_count
                + diagnostic_report.truehd_writer.dropped_frame_count,
        );
        assert!(observed_prefixes.borrow().iter().any(|(item, prefix)| *item == 2 && *prefix),
            "second PlayItem's initial timestamp prefix must establish its own exact PES PTS anchor");

        let mut files = std::fs::read_dir(directory.path()).unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files, vec![
            std::ffi::OsString::from("first.m2ts"),
            std::ffi::OsString::from("second.m2ts"),
        ], "diagnostic audio processing must not create source/TrueHD/AC-3 ES spools");
    }

    #[test]
    fn plan_preserves_repeated_clip_as_distinct_playlist_sources() {
        let mut second = item(2, "00001.m2ts", 0x1100);
        second.clip_id = "00001".into();
        let plan = PlaylistStreamPlan::new(vec![
            item(1, "00001.m2ts", 0x1100),
            second,
            item(3, "00002.m2ts", 0x1100),
        ]).unwrap();

        let sources = plan.sources();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].path, sources[1].path);
        assert_eq!(sources[0].play_item_index, Some(1));
        assert_eq!(sources[1].play_item_index, Some(2));
        assert_eq!(sources[0].clip_id.as_deref(), Some("00001"));
        assert_eq!(sources[1].clip_id.as_deref(), Some("00001"));
    }

    #[test]
    fn plan_accepts_a_pid_change_between_playitems() {
        let plan = PlaylistStreamPlan::new(vec![
            item(1, "00001.m2ts", 0x1100),
            item(2, "00002.m2ts", 0x1101),
        ]).unwrap();
        assert_eq!(plan.audio_pid(), 0x1100);
    }

    #[test]
    fn pid_schedule_uses_concatenated_source_offsets_and_collapses_empty_sources() {
        let directory = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("first.m2ts");
        let empty_path = directory.path().join("empty.m2ts");
        let third_path = directory.path().join("third.m2ts");
        std::fs::write(&first_path, vec![0u8; 188]).unwrap();
        std::fs::write(&empty_path, []).unwrap();
        std::fs::write(&third_path, vec![0u8; 376]).unwrap();

        let mut first = item(1, "unused", 0x1100);
        first.stream_path = first_path;
        let mut second = item(2, "unused", 0x1101);
        second.stream_path = empty_path;
        let mut third = item(3, "unused", 0x1102);
        third.stream_path = third_path;

        let plan = PlaylistStreamPlan::new(vec![first, second, third]).unwrap();
        assert_eq!(plan.pid_schedule().unwrap(), vec![(0, 0x1100), (188, 0x1102)]);
    }

    #[test]
    fn plan_requires_each_playitem_once_in_playlist_order() {
        let result = PlaylistStreamPlan::new(vec![
            item(1, "00001.m2ts", 0x1100),
            item(3, "00003.m2ts", 0x1100),
        ]);
        assert!(result.is_err());
    }
}
