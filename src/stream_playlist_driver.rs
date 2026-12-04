//! Playlist-wide streaming driver.
//!
//! A playlist is exposed as one logical transport stream, not as overlapping
//! two-PlayItem windows. One PES demuxer and one mixed-codec processor run from
//! the first selected PlayItem through the final selected PlayItem; only the
//! final logical EOF finalises PES, AC-3 and TrueHD state.
//!
//! This first driver deliberately requires a stable selected audio PID across
//! the playlist. A PID change is rejected rather than silently finalising and
//! restarting codec state. Multi-PID routing can be added when the playlist
//! packet-routing contract is explicit.

use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::PathBuf;

use crate::{
    DemuxReport, MixedAudioStreamProcessor, MixedAudioStreamSummary,
    PesEvent, PlayItemTiming, PlaylistStreamWriter, PlaylistStreamWriterReport,
    SegmentedReader, SegmentedSource, StreamCodec, StreamPlaylistItem,
    TrueHdStreamSummary,
};

/// One selected MPLS PlayItem and its corresponding physical M2TS source.
#[derive(Debug, Clone)]
pub struct PlaylistStreamSourceItem {
    pub stream_path: PathBuf,
    pub timing: PlayItemTiming,
    pub clip_id: String,
    pub connection_condition: Option<u8>,
    pub audio_pid: u16,
}

/// Validated, non-overlapping playlist-order input for the streaming runner.
#[derive(Debug, Clone)]
pub struct PlaylistStreamPlan {
    items: Vec<PlaylistStreamSourceItem>,
    audio_pid: u16,
}

impl PlaylistStreamPlan {
    pub fn new(items: Vec<PlaylistStreamSourceItem>) -> Result<Self> {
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
            ensure!(item.audio_pid == audio_pid,
                "selected audio PID changes within playlist (PlayItem {} uses 0x{:04x}, expected 0x{:04x}); refusing to reset live PES/codec state",
                item.timing.play_item_index, item.audio_pid, audio_pid);
            ensure!(!item.clip_id.is_empty(), "PlayItem {} has an empty clip identity",
                item.timing.play_item_index);
        }
        Ok(Self { items, audio_pid })
    }

    pub fn audio_pid(&self) -> u16 {
        self.audio_pid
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
    pub ac3_writer: Option<PlaylistStreamWriterReport>,
}

/// Output sinks and reports from a completed playlist-wide streaming pass.
pub struct PlaylistStreamRunOutput<TrueHdOutput, Ac3Output> {
    pub report: PlaylistStreamRunReport,
    pub truehd_output: TrueHdOutput,
    pub ac3_output: Option<Ac3Output>,
}

impl PlaylistStreamPlan {
    /// Run one stateful demux/processor across every PlayItem source.
    ///
    /// The TrueHD output is required. Supply an AC-3 sink only when the selected
    /// playlist stream is expected to contain an AC-3 core. Both writers receive
    /// frames synchronously from the live processor; compressed payloads are not
    /// collected into a playlist-wide frame store.
    pub fn run<TrueHdOutput, Ac3Output, EventCallback>(
        self,
        truehd_output: TrueHdOutput,
        ac3_output: Option<Ac3Output>,
        mut on_event: EventCallback,
    ) -> Result<PlaylistStreamRunOutput<TrueHdOutput, Ac3Output>>
    where
        TrueHdOutput: Write,
        Ac3Output: Write,
        EventCallback: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    {
        let items = self.stream_items();
        let mut reader = SegmentedReader::with_sources(self.sources());
        let mut truehd_writer =
            PlaylistStreamWriter::new(StreamCodec::TrueHd, items.clone(), truehd_output)?;
        let mut ac3_writer = ac3_output.map(|output|
            PlaylistStreamWriter::new(StreamCodec::Ac3, items, output)
        ).transpose()?;

        let (demux, mixed_audio, truehd) =
            crate::demux_segmented_pid_to_mixed_processors_with_provenance(
                &mut reader,
                self.audio_pid,
                0,
                MixedAudioStreamProcessor::new(),
                &mut on_event,
                |au, provenance| {
                    truehd_writer.push_truehd_au(au, provenance)?;
                    Ok(())
                },
                |candidate, bytes, provenance| {
                    let writer = ac3_writer.as_mut().context(
                        "CRC-valid AC-3 frame encountered but no AC-3 output sink was configured"
                    )?;
                    writer.push_ac3_frame(&candidate, bytes, provenance)?;
                    Ok(())
                },
            ).context("processing playlist-wide segmented audio stream")?;

        let truehd_writer_report = truehd_writer.finish()?;
        let truehd_output = truehd_writer.into_inner()?;
        let (ac3_writer_report, ac3_output) = match ac3_writer {
            Some(mut writer) => {
                let report = writer.finish()?;
                let output = writer.into_inner()?;
                (Some(report), Some(output))
            }
            None => (None, None),
        };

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
        }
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
    fn plan_rejects_pid_change_instead_of_resetting_codec_state() {
        let result = PlaylistStreamPlan::new(vec![
            item(1, "00001.m2ts", 0x1100),
            item(2, "00002.m2ts", 0x1101),
        ]);
        assert!(result.is_err());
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
