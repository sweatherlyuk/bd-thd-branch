//! Optional playlist video elementary-stream extraction.
//!
//! Each PlayItem is copied from a codec-confirmed random-access picture at or
//! before MPLS IN through the next random-access picture after MPLS OUT. The
//! latter is an exclusive boundary: retaining the complete preceding GOP
//! preserves B-frame/reference dependencies without re-encoding. Exact MPLS
//! presentation windows are reported separately because an elementary stream
//! has no container-level timestamps.

use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::{
    native_video::{access_units, codec_timing, VideoCodec},
    scan_disc_folder,
    video_stream::{demux_pid_reader, PesPayloadChunk},
    DiscPlayItemReport, DiscScanReport,
};

#[derive(Debug, Clone)]
pub struct VideoPlayItemExtraction {
    pub play_item_index: usize,
    pub clip_id: String,
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
    pub decode_start_pts_90khz: i64,
    pub decode_end_pts_90khz: Option<i64>,
    pub playlist_start_90khz: i64,
    pub playlist_end_90khz: i64,
    pub access_unit_count: usize,
    pub copied_access_unit_count: usize,
    pub preroll_90khz: i64,
    pub postroll_90khz: Option<i64>,
    /// Number of retained pictures wholly before/after the MPLS presentation window.
    /// Unavailable unless the SPS establishes fixed-cadence complete frames.
    pub preroll_frames: Option<usize>,
    pub postroll_frames: Option<usize>,
    /// Picture duration in 1/1568 of a 90 kHz tick, only when fixed complete-frame cadence is proven.
    pub frame_duration_90khz_subticks: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct VideoExtractionReport {
    pub output_path: String,
    pub codec: String,
    pub pid_by_play_item: Vec<u16>,
    pub play_items: Vec<VideoPlayItemExtraction>,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct PesRange {
    index: u64,
    start: u64,
    end: u64,
    pts_90khz: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct Picture {
    start: usize,
    pts_90khz: i64,
    random_access: bool,
}

fn codec_from_mpls(coding_type: u8) -> Result<(VideoCodec, &'static str)> {
    match coding_type {
        0x1b => Ok((VideoCodec::Avc, "AVC")),
        0x24 => Ok((VideoCodec::Hevc, "HEVC")),
        0x02 => anyhow::bail!(
            "MPEG-2 video extraction is not yet supported: closed-GOP dependency detection is required"
        ),
        other => anyhow::bail!("unsupported MPLS primary-video coding type 0x{other:02x}"),
    }
}

fn nal_units(data: &[u8], start: usize, end: usize) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 3 < end {
        let prefix = if data[pos..end].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[pos..end].starts_with(&[0, 0, 1]) {
            3
        } else {
            pos += 1;
            continue;
        };
        let nal_start = pos;
        let payload = pos + prefix;
        pos = payload;
        while pos + 3 < end
            && !data[pos..end].starts_with(&[0, 0, 1])
            && !data[pos..end].starts_with(&[0, 0, 0, 1])
        {
            pos += 1;
        }
        let nal_end = if pos + 3 >= end { end } else { pos };
        if payload < nal_end {
            out.push((nal_start, nal_end, data[payload]));
        }
    }
    out
}

fn is_random_access(data: &[u8], start: usize, end: usize, codec: VideoCodec) -> bool {
    nal_units(data, start, end).into_iter().any(|(_, _, header)| match codec {
        VideoCodec::Avc => header & 0x1f == 5, // IDR picture
        // BLA and IDR pictures are safe random-access starts. CRA is excluded
        // because its leading RASL pictures may depend on pre-CRA references.
        VideoCodec::Hevc => matches!((header >> 1) & 0x3f, 16..=20),
        VideoCodec::Mpeg2 => false,
    })
}

fn parameter_set_ranges(data: &[u8], codec: VideoCodec) -> Vec<(usize, usize)> {
    nal_units(data, 0, data.len())
        .into_iter()
        .filter_map(|(start, end, header)| {
            let keep = match codec {
                VideoCodec::Avc => matches!(header & 0x1f, 7 | 8),
                VideoCodec::Hevc => matches!((header >> 1) & 0x3f, 32 | 33 | 34),
                VideoCodec::Mpeg2 => false,
            };
            keep.then_some((start, end))
        })
        .collect()
}

fn has_required_parameter_sets(data: &[u8], codec: VideoCodec) -> bool {
    let mut avc_sps = false;
    let mut avc_pps = false;
    let mut hevc_vps = false;
    let mut hevc_sps = false;
    let mut hevc_pps = false;
    for (_, _, header) in nal_units(data, 0, data.len()) {
        match codec {
            VideoCodec::Avc => match header & 0x1f {
                7 => avc_sps = true,
                8 => avc_pps = true,
                _ => {}
            },
            VideoCodec::Hevc => match (header >> 1) & 0x3f {
                32 => hevc_vps = true,
                33 => hevc_sps = true,
                34 => hevc_pps = true,
                _ => {}
            },
            VideoCodec::Mpeg2 => return false,
        }
    }
    match codec {
        VideoCodec::Avc => avc_sps && avc_pps,
        VideoCodec::Hevc => hevc_vps && hevc_sps && hevc_pps,
        VideoCodec::Mpeg2 => false,
    }
}

fn unwrap_near(raw: i64, expected: i64) -> i64 {
    const MODULUS: i128 = 1i128 << 33;
    let delta = i128::from(expected) - i128::from(raw);
    let wraps = if delta >= 0 {
        (delta + MODULUS / 2) / MODULUS
    } else {
        -((-delta + MODULUS / 2) / MODULUS)
    };
    i64::try_from(i128::from(raw) + wraps * MODULUS).unwrap_or(raw)
}

fn scan_video_es(
    source: &Path,
    pid: u16,
    codec: VideoCodec,
    in_time_45khz: u64,
    temp_dir: &Path,
) -> Result<(tempfile::NamedTempFile, Vec<Picture>)> {
    let mut es_file = tempfile::NamedTempFile::new_in(temp_dir)
        .context("creating temporary video elementary-stream spool")?;
    let mut pes_ranges: Vec<PesRange> = Vec::new();
    let mut active_pes: Option<PesRange> = None;
    let mut source_reader = File::open(source)
        .with_context(|| format!("opening video source {}", source.display()))?;
    let demux = demux_pid_reader(&mut source_reader, pid, 0, |chunk: PesPayloadChunk<'_>| {
        if active_pes.as_ref().is_some_and(|pes| pes.index != chunk.pes_index) {
            if let Some(previous) = active_pes.take() {
                pes_ranges.push(previous);
            }
        }
        if active_pes.is_none() {
            active_pes = Some(PesRange {
                index: chunk.pes_index,
                start: chunk.elementary_offset,
                end: chunk.elementary_offset,
                pts_90khz: chunk.unwrapped_pts_90khz,
            });
        }
        if let Some(pes) = active_pes.as_mut() {
            pes.end = chunk.elementary_offset
                .checked_add(chunk.bytes.len() as u64)
                .context("video elementary-stream offset overflow")?;
        }
        es_file.write_all(chunk.bytes)?;
        Ok(())
    }).with_context(|| format!("demultiplexing video PID 0x{pid:04x} from {}", source.display()))?;
    if let Some(last) = active_pes {
        pes_ranges.push(last);
    }
    ensure!(demux.elementary_bytes > 0, "video PID 0x{pid:04x} contains no elementary-stream payload");
    ensure!(demux.continuity_errors == 0 && demux.transport_errors == 0,
        "video PID 0x{pid:04x} has {} continuity errors and {} transport errors",
        demux.continuity_errors, demux.transport_errors);
    es_file.as_file().sync_all()?;
    let map = unsafe { memmap2::MmapOptions::new().map(es_file.as_file()) }
        .context("mapping temporary video elementary-stream spool")?;
    let units = access_units(&map, codec);
    ensure!(!units.is_empty(), "no video access units were found for PID 0x{pid:04x}");

    let mut pictures = Vec::with_capacity(units.len());
    let mut pes_index = 0usize;
    let mut per_pes_picture_counts = vec![0usize; pes_ranges.len()];
    let expected = i64::try_from(in_time_45khz.checked_mul(2)
        .context("MPLS IN timestamp overflow")?)
        .context("MPLS IN timestamp exceeds signed PTS range")?;
    for unit in units {
        while pes_index < pes_ranges.len() && pes_ranges[pes_index].end <= unit.start as u64 {
            pes_index += 1;
        }
        let pes = pes_ranges.get(pes_index)
            .filter(|pes| pes.start <= unit.start as u64 && (unit.start as u64) < pes.end)
            .context("video access unit does not map to a containing PES payload")?;
        let pts = pes.pts_90khz
            .context("video access unit has no PES PTS anchor; refusing to guess its presentation time")?;
        per_pes_picture_counts[pes_index] += 1;
        pictures.push(Picture {
            start: unit.start,
            pts_90khz: unwrap_near(pts, expected),
            random_access: is_random_access(&map, unit.start, unit.end, codec),
        });
    }
    ensure!(per_pes_picture_counts.iter().all(|count| *count <= 1),
        "one or more video PES packets contain multiple pictures; exact picture PTS mapping is unavailable");
    drop(map);
    Ok((es_file, pictures))
}



/// Count only pictures whose complete display interval is outside the selected
/// presentation window. PTS and MPLS boundaries use 90 kHz ticks; duration is
/// retained at codec-parser precision (1/1568 of a 90 kHz tick).
fn count_boundary_frames(
    pictures: &[Picture],
    in_pts_90khz: i64,
    out_pts_90khz: i64,
    frame_duration_90khz_subticks: i64,
) -> (usize, usize) {
    const SUBTICKS_PER_TICK: i128 = 1_568;
    let in_boundary = i128::from(in_pts_90khz) * SUBTICKS_PER_TICK;
    let out_boundary = i128::from(out_pts_90khz) * SUBTICKS_PER_TICK;
    let mut preroll = 0;
    let mut postroll = 0;
    for picture in pictures {
        let start = i128::from(picture.pts_90khz) * SUBTICKS_PER_TICK;
        let end = start + i128::from(frame_duration_90khz_subticks);
        if end <= in_boundary {
            preroll += 1;
        } else if start >= out_boundary {
            postroll += 1;
        }
    }
    (preroll, postroll)
}

/// Analyse one PlayItem and append its validated random-access/GOP range to the
/// playlist output. Shared by file-backed and incremental same-pass extraction.
fn append_video_item(
    scan: &DiscScanReport,
    position: usize,
    item: &DiscPlayItemReport,
    pid: u16,
    codec: VideoCodec,
    source: &Path,
    output: &mut BufWriter<File>,
    playlist_clock_90khz: &mut i64,
    output_bytes: &mut u64,
    temp_dir: &Path,
) -> Result<VideoPlayItemExtraction> {
    let (es_file, pictures) = scan_video_es(
        source, pid, codec, item.in_time_45khz, temp_dir,
    )?;
    let es = unsafe { memmap2::MmapOptions::new().map(es_file.as_file()) }
        .context("mapping selected video elementary-stream spool")?;
    let in_pts = i64::try_from(item.in_time_45khz.checked_mul(2)
        .context("MPLS IN timestamp overflow")?)?;
    let out_pts = i64::try_from(item.out_time_45khz.checked_mul(2)
        .context("MPLS OUT timestamp overflow")?)?;
    let start = pictures.iter().enumerate()
        .filter(|(_, picture)| picture.random_access && picture.pts_90khz <= in_pts)
        .max_by_key(|(_, picture)| picture.pts_90khz)
        .map(|(index, _)| index)
        .context("no AVC IDR / HEVC BLA-or-IDR picture exists at or before MPLS IN; cannot guarantee a decodable preroll")?;
    let start_picture = pictures[start];
    let end = pictures.iter().enumerate()
        .skip(start + 1)
        .find(|(_, picture)| picture.random_access && picture.pts_90khz >= out_pts)
        .map(|(index, _)| index);
    let next_item_reuses_clip = scan.items.get(position + 1)
        .is_some_and(|next_item| next_item.clip_id == item.clip_id);
    ensure!(end.is_some() || !next_item_reuses_clip,
        "PlayItem {} has no random-access point after MPLS OUT and the next PlayItem reuses clip {}; cannot find a safe elementary-stream splice boundary",
        item.index, item.clip_id);
    let end_index = end.unwrap_or(pictures.len());
    let end_byte = end.map(|index| pictures[index].start).unwrap_or(es.len());
    ensure!(end_byte > start_picture.start,
        "selected video GOP range is empty for PlayItem {}", item.index);
    let prefix = &es[..start_picture.start];
    ensure!(has_required_parameter_sets(prefix, codec),
        "PlayItem {} has no complete in-band AVC SPS/PPS or HEVC VPS/SPS/PPS before its selected random-access picture",
        item.index);
    let parameter_sets = parameter_set_ranges(prefix, codec);
    let mut parameter_bytes = 0u64;
    for (set_start, set_end) in parameter_sets {
        output.write_all(&es[set_start..set_end])?;
        parameter_bytes = parameter_bytes.saturating_add((set_end - set_start) as u64);
    }
    output.write_all(&es[start_picture.start..end_byte])?;
    *output_bytes = output_bytes
        .checked_add(parameter_bytes)
        .and_then(|value| value.checked_add((end_byte - start_picture.start) as u64))
        .context("playlist video output byte count overflow")?;
    let end_pts = end.map(|index| pictures[index].pts_90khz);
    let timing = codec_timing(&es, codec);
    let frame_duration = if timing.fixed_cadence && timing.picture_units_are_frames == Some(true) {
        timing.frame_duration_90khz_subticks
    } else {
        None
    };
    let (preroll_frames, postroll_frames) = frame_duration.map(|duration| {
        count_boundary_frames(&pictures[start..end_index], in_pts, out_pts, duration)
    }).map_or((None, None), |(pre, post)| (Some(pre), Some(post)));
    let segment_duration = out_pts.checked_sub(in_pts)
        .context("invalid MPLS IN/OUT interval")?;
    let playlist_end = playlist_clock_90khz.checked_add(segment_duration)
        .context("playlist video presentation timeline overflow")?;
    let report = VideoPlayItemExtraction {
        play_item_index: item.index,
        clip_id: item.clip_id.clone(),
        in_time_45khz: item.in_time_45khz,
        out_time_45khz: item.out_time_45khz,
        decode_start_pts_90khz: start_picture.pts_90khz,
        decode_end_pts_90khz: end_pts,
        playlist_start_90khz: *playlist_clock_90khz,
        playlist_end_90khz: playlist_end,
        access_unit_count: pictures.len(),
        copied_access_unit_count: end.map(|index| index - start).unwrap_or(pictures.len() - start),
        preroll_90khz: in_pts.saturating_sub(start_picture.pts_90khz),
        postroll_90khz: end_pts.map(|pts| pts.saturating_sub(out_pts)),
        preroll_frames,
        postroll_frames,
        frame_duration_90khz_subticks: frame_duration,
    };
    *playlist_clock_90khz = playlist_end;
    Ok(report)
}

/// Incremental extractor used by the playlist demux callback. It owns one raw
/// transport-packet spool and one final output temp file for the entire playlist.
/// At each PlayItem boundary the raw spool is analysed, appended, truncated and
/// reused before packets from the next item are captured.
pub struct PlaylistVideoExtractor {
    selected: Vec<(u16, VideoCodec)>,
    codec_name: String,
    output_dir: PathBuf,
    packet_spool: tempfile::NamedTempFile,
    packet_writer: BufWriter<File>,
    output_temp: tempfile::NamedTempFile,
    output: BufWriter<File>,
    report_items: Vec<VideoPlayItemExtraction>,
    playlist_clock_90khz: i64,
    output_bytes: u64,
}

impl PlaylistVideoExtractor {
    pub fn new(scan: &DiscScanReport, output_dir: &Path) -> Result<Self> {
        ensure!(!scan.items.is_empty(), "selected playlist contains no PlayItems");
        fs::create_dir_all(output_dir)
            .with_context(|| format!("creating output directory {}", output_dir.display()))?;
        let mut selected = Vec::with_capacity(scan.items.len());
        let mut common_codec: Option<(VideoCodec, &'static str)> = None;
        for item in &scan.items {
            ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}",
                item.index, item.stream_path);
            ensure!(item.playlist_primary_video_pids.len() == 1
                && item.playlist_primary_video_coding_types.len() == 1,
                "PlayItem {} has an ambiguous primary-video PID/coding type; refusing to guess",
                item.index);
            let codec = codec_from_mpls(item.playlist_primary_video_coding_types[0])?;
            if let Some(previous) = common_codec {
                ensure!(previous.0 == codec.0,
                    "primary-video codec changes within the playlist; a single elementary stream cannot be assembled safely");
            } else {
                common_codec = Some(codec);
            }
            selected.push((item.playlist_primary_video_pids[0], codec.0));
        }
        let (codec, codec_name) = common_codec.context("playlist has no selected primary-video codec")?;
        let packet_spool = tempfile::NamedTempFile::new_in(output_dir)
            .context("creating reusable same-pass video transport-packet spool")?;
        let packet_writer = BufWriter::new(packet_spool.reopen()
            .context("opening reusable video transport-packet spool writer")?);
        let output_temp = tempfile::NamedTempFile::new_in(output_dir)
            .context("creating temporary playlist video output")?;
        let output = BufWriter::new(output_temp.reopen()
            .context("reopening temporary playlist video output")?);
        Ok(Self {
            selected, codec_name: codec_name.to_owned(), output_dir: output_dir.to_path_buf(),
            packet_spool, packet_writer, output_temp, output,
            report_items: Vec::with_capacity(scan.items.len()),
            playlist_clock_90khz: 0, output_bytes: 0,
        })
    }

    pub fn push_packet(&mut self, item_position: usize, packet: &[u8]) -> Result<()> {
        let (pid, _) = *self.selected.get(item_position)
            .context("video packet references an unknown PlayItem")?;
        let sync_offset = match packet.len() {
            188 => 0, 192 => 4,
            other => anyhow::bail!("unexpected transport packet size {other}"),
        };
        let ts = &packet[sync_offset..];
        ensure!(ts.first() == Some(&0x47), "TS sync byte missing during video packet capture");
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == pid {
            self.packet_writer.write_all(packet)
                .context("spooling selected primary-video transport packet")?;
        }
        Ok(())
    }

    pub fn finish_item(&mut self, scan: &DiscScanReport, position: usize) -> Result<()> {
        let item = scan.items.get(position).context("video PlayItem index is out of range")?;
        let (pid, codec) = *self.selected.get(position)
            .context("video PlayItem selection is out of range")?;
        self.packet_writer.flush().context("flushing reusable video packet spool")?;
        self.packet_spool.as_file().sync_all().context("syncing reusable video packet spool")?;
        let report = append_video_item(
            scan, position, item, pid, codec, self.packet_spool.path(), &mut self.output,
            &mut self.playlist_clock_90khz, &mut self.output_bytes, &self.output_dir,
        ).with_context(|| format!("analysing video for PlayItem {} ({})", item.index, item.clip_id))?;
        self.report_items.push(report);
        self.packet_spool.as_file().set_len(0)
            .context("truncating reusable video packet spool after PlayItem")?;
        self.packet_writer.seek(SeekFrom::Start(0))
            .context("rewinding reusable video packet spool")?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<VideoExtractionReport> {
        ensure!(self.report_items.len() == self.selected.len(),
            "video extraction finished {} of {} PlayItems",
            self.report_items.len(), self.selected.len());
        self.output.flush().context("flushing playlist video elementary stream")?;
        drop(self.output);
        let output_path = self.output_dir.join("playlist.video.es");
        self.output_temp.persist(&output_path)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing playlist video stream {}", output_path.display()))?;
        Ok(VideoExtractionReport {
            output_path: output_path.display().to_string(),
            codec: self.codec_name,
            pid_by_play_item: self.selected.iter().map(|(pid, _)| *pid).collect(),
            play_items: self.report_items,
            output_bytes: self.output_bytes,
        })
    }
}

pub fn extract_playlist_video(
    disc_root: &Path,
    playlist: &Path,
    output_dir: &Path,
) -> Result<VideoExtractionReport> {
    let scan = scan_disc_folder(disc_root, playlist)?;
    extract_playlist_video_with_sources(&scan, output_dir, |_, item| {
        (Path::new(&item.stream_path).to_path_buf(), None)
    })
}

/// Extract video from per-PlayItem transport-packet spools captured during the
/// audio demux traversal. The original M2TS paths are used only for playlist
/// metadata; no source transport file is reopened.
pub fn extract_playlist_video_from_spooled_sources(
    scan: &DiscScanReport,
    output_dir: &Path,
    spools: Vec<tempfile::NamedTempFile>,
) -> Result<VideoExtractionReport> {
    ensure!(spools.len() == scan.items.len(),
        "video packet spool count ({}) does not match playlist PlayItem count ({})",
        spools.len(), scan.items.len());
    let mut spools = spools.into_iter();
    extract_playlist_video_with_sources(scan, output_dir, |_, _| {
        let spool = spools.next().expect("validated one video spool per PlayItem");
        (spool.path().to_path_buf(), Some(spool))
    })
}

fn extract_playlist_video_with_sources<F>(
    scan: &DiscScanReport,
    output_dir: &Path,
    mut source_for_item: F,
) -> Result<VideoExtractionReport>
where
    F: FnMut(usize, &DiscPlayItemReport) -> (std::path::PathBuf, Option<tempfile::NamedTempFile>),
{
    ensure!(!scan.items.is_empty(), "selected playlist contains no PlayItems");
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating output directory {}", output_dir.display()))?;

    let mut selected = Vec::with_capacity(scan.items.len());
    let mut common_codec: Option<(VideoCodec, &'static str)> = None;
    for item in &scan.items {
        ensure!(item.stream_exists, "PlayItem {} references missing M2TS {}", item.index, item.stream_path);
        ensure!(item.playlist_primary_video_pids.len() == 1
            && item.playlist_primary_video_coding_types.len() == 1,
            "PlayItem {} has an ambiguous primary-video PID/coding type; refusing to guess",
            item.index);
        let codec = codec_from_mpls(item.playlist_primary_video_coding_types[0])?;
        if let Some(previous) = common_codec {
            ensure!(previous.0 == codec.0,
                "primary-video codec changes within the playlist; a single elementary stream cannot be assembled safely");
        } else {
            common_codec = Some(codec);
        }
        selected.push((item.playlist_primary_video_pids[0], codec));
    }
    let (codec, codec_name) = common_codec.context("playlist has no selected primary-video codec")?;

    let output_temp = tempfile::NamedTempFile::new_in(output_dir)
        .context("creating temporary playlist video output")?;
    let mut output = BufWriter::new(output_temp.reopen()
        .context("reopening temporary playlist video output")?);
    let mut report_items = Vec::with_capacity(scan.items.len());
    let mut playlist_clock_90khz = 0i64;
    let mut output_bytes = 0u64;

    for (position, (item, (pid, _))) in scan.items.iter().zip(selected.iter()).enumerate() {
        let (source, packet_spool) = source_for_item(position, item);
        let report = append_video_item(
            scan, position, item, *pid, codec, &source, &mut output,
            &mut playlist_clock_90khz, &mut output_bytes, output_dir,
        ).with_context(|| format!("analysing video for PlayItem {} ({})", item.index, item.clip_id))?;
        report_items.push(report);
        drop(packet_spool);
    }
    output.flush().context("flushing playlist video elementary stream")?;
    drop(output);
    let output_path = output_dir.join("playlist.video.es");
    // Publish the completed temporary stream by rename rather than copying it.
    // The temporary file is created in output_dir, so this stays on the same
    // filesystem and avoids temporarily requiring a second full-sized video.
    output_temp.persist(&output_path)
        .map_err(|error| error.error)
        .with_context(|| format!("publishing playlist video stream {}", output_path.display()))?;

    Ok(VideoExtractionReport {
        output_path: output_path.display().to_string(),
        codec: codec_name.to_owned(),
        pid_by_play_item: selected.iter().map(|(pid, _)| *pid).collect(),
        play_items: report_items,
        output_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_counts_exclude_only_complete_frames_outside_the_window() {
        let pictures = [
            Picture { start: 0, pts_90khz: 20, random_access: false },
            Picture { start: 1, pts_90khz: 80, random_access: false },
            Picture { start: 2, pts_90khz: 120, random_access: false },
            Picture { start: 3, pts_90khz: 200, random_access: false },
        ];
        let (pre, post) = count_boundary_frames(&pictures, 100, 200, 40 * 1_568);
        assert_eq!(pre, 1); // [20,60) is wholly before IN.
        assert_eq!(post, 1); // [200,240) begins at exclusive OUT.
        // The picture beginning at 80 overlaps IN and is not classified as preroll.
    }

    #[test]
    fn random_access_detection_distinguishes_idr_and_non_idr_avc() {
        let idr = [0, 0, 0, 1, 0x65, 0x88];
        let p = [0, 0, 0, 1, 0x41, 0x88];
        assert!(is_random_access(&idr, 0, idr.len(), VideoCodec::Avc));
        assert!(!is_random_access(&p, 0, p.len(), VideoCodec::Avc));
    }

    #[test]
    fn random_access_detection_accepts_hevc_idr_and_bla_but_not_cra() {
        for kind in [16u8, 17, 18, 19, 20] {
            let nal = [0, 0, 0, 1, kind << 1, 1, 0x80];
            assert!(is_random_access(&nal, 0, nal.len(), VideoCodec::Hevc));
        }
        let cra = [0, 0, 0, 1, 21 << 1, 1, 0x80];
        assert!(!is_random_access(&cra, 0, cra.len(), VideoCodec::Hevc));
    }

    #[test]
    fn spooled_extraction_reads_the_packet_spool_not_the_original_m2ts() {
        use crate::{DiscPlayItemReport, DiscScanReport};

        let directory = tempfile::tempdir().unwrap();
        let mut spool = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = 0x01;
        packet[2] = 0x00; // PID 0x0100, deliberately not the selected video PID.
        packet[3] = 0x10;
        spool.write_all(&packet).unwrap();
        spool.as_file().sync_all().unwrap();

        let scan = DiscScanReport {
            disc_root: String::new(),
            bdmv_root: String::new(),
            playlist_path: String::new(),
            playlist_version: String::new(),
            play_item_count: 1,
            unique_clip_count: 1,
            missing_stream_count: 0,
            missing_clpi_count: 0,
            items: vec![DiscPlayItemReport {
                index: 1,
                clip_id: "00001".into(),
                in_time_45khz: 0,
                out_time_45khz: 45_000,
                connection_condition: 0,
                // This path intentionally does not exist. Extraction must use
                // the supplied same-pass spool instead of reopening the M2TS.
                stream_path: directory.path().join("not-present.m2ts").display().to_string(),
                stream_exists: true,
                stream_bytes: Some(188),
                clpi_path: String::new(),
                clpi_exists: false,
                clpi_bytes: None,
                clpi_program_count: None,
                playlist_truehd_pids: vec![],
                clpi_truehd_pids: vec![],
                matched_truehd_pids: vec![],
                playlist_primary_video_pids: vec![0x1011],
                playlist_primary_video_coding_types: vec![0x1b],
                atc_start_spn: None,
                stc_start_spn: None,
                stc_end_spn: None,
                stc_presentation_range_45khz: None,
                ep_map_pids: vec![],
                ep_map_streams: vec![],
                truehd_ep_lookups: vec![],
                ep_map_error: None,
                clpi_error: None,
            }],
        };

        let error = extract_playlist_video_from_spooled_sources(
            &scan, directory.path(), vec![spool],
        ).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("no PES packets found for PID 0x1011"), "{message}");
        assert!(!message.contains("not-present.m2ts"), "{message}");
    }

    #[test]
    fn parameter_sets_are_identified_by_codec() {
        let avc = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        assert_eq!(parameter_set_ranges(&avc, VideoCodec::Avc).len(), 2);
        assert!(has_required_parameter_sets(&avc, VideoCodec::Avc));
        assert!(!has_required_parameter_sets(&avc[..6], VideoCodec::Avc));

        let hevc = [0, 0, 0, 1, 64, 1, 0, 0, 1, 66, 1, 0, 0, 1, 68, 1];
        assert!(has_required_parameter_sets(&hevc, VideoCodec::Hevc));
    }
}
