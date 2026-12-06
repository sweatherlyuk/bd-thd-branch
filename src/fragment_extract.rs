//! Targeted, bounded-size extraction of a selected PlayItem's TrueHD PID context.
//!
//! The command demultiplexes the exact PID corroborated by the MPLS STN and CLPI,
//! then writes small beginning/end elementary-stream fragments and PES timing
//! metadata into a ZIP archive. It does not retain the complete elementary stream
//! in memory or alter any audio bytes.

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

const HEAD_FRAGMENT_BYTES: usize = 64 * 1024;
const TAIL_FRAGMENT_BYTES: usize = 256 * 1024;
const FINAL_FRAGMENT_BYTES: usize = 351;

#[derive(Debug, Clone, Serialize)]
pub struct FragmentExtractionReport {
    pub playlist_path: String,
    pub play_item: usize,
    pub clip_id: String,
    pub source_m2ts: String,
    pub truehd_pid: u16,
    pub elementary_stream_bytes: u64,
    pub pes_packet_count: u64,
    pub packet_size: usize,
    pub continuity_errors: u64,
    pub transport_errors: u64,
    pub output_zip: String,
}

#[derive(Serialize)]
struct FragmentMetadata<'a> {
    schema_version: u8,
    description: &'static str,
    playlist_path: &'a str,
    play_item: usize,
    clip_id: &'a str,
    play_item_in_time_45khz: u64,
    play_item_out_time_45khz: u64,
    connection_condition: u8,
    source_m2ts: &'a str,
    source_m2ts_bytes: u64,
    truehd_pid: u16,
    truehd_pid_hex: String,
    elementary_stream_bytes: u64,
    packet_size: usize,
    pes_packet_count: u64,
    continuity_errors: u64,
    transport_errors: u64,
    leading_unanchored_bytes: usize,
    leading_unanchored_packets: usize,
    pes_boundary_coordinate_system: &'static str,
    interpretation_note: &'static str,
}

fn read_range(file: &mut File, start: u64, length: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start)).context("seeking in demultiplexed elementary stream")?;
    let mut bytes = vec![0u8; length];
    file.read_exact(&mut bytes).context("reading elementary-stream fragment")?;
    Ok(bytes)
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Write a small ZIP32 archive using stored entries, avoiding another runtime
/// dependency. The diagnostic payloads are deliberately small and bounded.
pub(crate) fn write_zip(path: &Path, entries: Vec<(&str, Vec<u8>)>) -> Result<()> {
    let mut archive = Vec::new();
    let mut central = Vec::new();
    let mut count = 0usize;

    for (name, data) in entries {
        count += 1;
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).context("ZIP entry name is too long")?;
        let data_len = u32::try_from(data.len()).context("ZIP entry exceeds ZIP32 size limit")?;
        let local_offset = u32::try_from(archive.len()).context("ZIP archive exceeds ZIP32 offset limit")?;
        let checksum = crc32(&data);

        // Local file header.
        push_u32(&mut archive, 0x0403_4b50);
        push_u16(&mut archive, 20);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0); // stored, no compression
        push_u16(&mut archive, 0); // DOS time
        push_u16(&mut archive, 0x0021); // 1980-01-01
        push_u32(&mut archive, checksum);
        push_u32(&mut archive, data_len);
        push_u32(&mut archive, data_len);
        push_u16(&mut archive, name_len);
        push_u16(&mut archive, 0); // no extra field
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(&data);

        // Central-directory entry.
        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 20); // version made by
        push_u16(&mut central, 20); // version needed
        push_u16(&mut central, 0); // flags
        push_u16(&mut central, 0); // stored
        push_u16(&mut central, 0);
        push_u16(&mut central, 0x0021);
        push_u32(&mut central, checksum);
        push_u32(&mut central, data_len);
        push_u32(&mut central, data_len);
        push_u16(&mut central, name_len);
        push_u16(&mut central, 0); // extra length
        push_u16(&mut central, 0); // comment length
        push_u16(&mut central, 0); // disk number
        push_u16(&mut central, 0); // internal attributes
        push_u32(&mut central, 0); // external attributes
        push_u32(&mut central, local_offset);
        central.extend_from_slice(name_bytes);
    }

    let central_offset = u32::try_from(archive.len()).context("ZIP archive exceeds ZIP32 offset limit")?;
    let central_size = u32::try_from(central.len()).context("ZIP central directory exceeds ZIP32 size limit")?;
    let count = u16::try_from(count).context("too many ZIP entries")?;

    archive.extend_from_slice(&central);
    // End of central directory.
    push_u32(&mut archive, 0x0605_4b50);
    push_u16(&mut archive, 0);
    push_u16(&mut archive, 0);
    push_u16(&mut archive, count);
    push_u16(&mut archive, count);
    push_u32(&mut archive, central_size);
    push_u32(&mut archive, central_offset);
    push_u16(&mut archive, 0);

    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating fragment output directory {}", parent.display()))?;
    }
    let mut output = File::create(path)
        .with_context(|| format!("creating fragment archive {}", path.display()))?;
    output.write_all(&archive).context("writing fragment ZIP archive")?;
    output.flush().context("flushing fragment ZIP archive")?;
    Ok(())
}

/// Extract bounded fragments for one explicitly selected PlayItem.
///
/// The PID must be uniquely corroborated by the selected PlayItem's MPLS STN
/// and its CLPI ProgramInfo. PES byte ranges and PTS values are exported in
/// elementary-stream coordinates; transport-packet source offsets are not
/// currently recorded by the demuxer.
pub fn extract_truehd_fragment(
    disc_root: &Path,
    playlist: &Path,
    play_item_number: usize,
    output_zip: &Path,
) -> Result<FragmentExtractionReport> {
    ensure!(play_item_number > 0, "PlayItem numbers are one-based and must be greater than zero");
    let scan = crate::disc_scan::scan_disc_folder(disc_root, playlist)?;
    let item = scan.items.get(play_item_number - 1)
        .with_context(|| format!("playlist has no PlayItem {play_item_number}"))?;
    ensure!(item.index == play_item_number, "playlist PlayItem index does not match its position");
    ensure!(item.stream_exists, "PlayItem {play_item_number} references missing M2TS {}", item.stream_path);
    ensure!(
        item.matched_truehd_pids.len() == 1,
        "PlayItem {play_item_number} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
        item.clip_id,
        item.matched_truehd_pids.len()
    );
    let pid = item.matched_truehd_pids[0];
    let source_path = Path::new(&item.stream_path);
    if output_zip.exists() {
        let output_canonical = output_zip.canonicalize()
            .with_context(|| format!("resolving fragment archive path {}", output_zip.display()))?;
        for protected_path in [source_path, Path::new(&scan.playlist_path), Path::new(&item.clpi_path)] {
            if protected_path.exists() {
                let protected_canonical = protected_path.canonicalize()
                    .with_context(|| format!("resolving source path {}", protected_path.display()))?;
                ensure!(output_canonical != protected_canonical,
                    "fragment archive path would overwrite a Blu-ray source file: {}", protected_path.display());
            }
        }
    }
    let source_bytes = fs::metadata(source_path)
        .with_context(|| format!("reading source metadata for {}", source_path.display()))?
        .len();

    // Source transport-stream reads go through the shared segmented reader,
    // even when this diagnostic command selects a single physical M2TS file.
    let mut source = crate::SegmentedReader::new([source_path]);
    let mut elementary = tempfile::tempfile().context("creating temporary TrueHD elementary-stream spool")?;
    let demux = crate::demux_segmented_pid_to_writer(&mut source, pid, 0, &mut elementary)
        .with_context(|| format!("demultiplexing TrueHD PID 0x{pid:04x} from {}", source_path.display()))?;
    elementary.flush().context("flushing temporary TrueHD elementary-stream spool")?;
    ensure!(demux.pes_packets > 0, "selected TrueHD PID 0x{pid:04x} contains no PES packets");
    ensure!(demux.continuity_errors == 0,
        "selected TrueHD PID 0x{pid:04x} has {} transport continuity errors", demux.continuity_errors);
    ensure!(demux.transport_errors == 0,
        "selected TrueHD PID 0x{pid:04x} has {} transport error indicators", demux.transport_errors);

    let es_bytes = elementary.metadata().context("reading temporary elementary-stream size")?.len();
    let head_len = usize::try_from(es_bytes.min(HEAD_FRAGMENT_BYTES as u64))
        .context("elementary-stream head fragment size overflow")?;
    let tail_len = usize::try_from(es_bytes.min(TAIL_FRAGMENT_BYTES as u64))
        .context("elementary-stream tail fragment size overflow")?;
    let final_len = usize::try_from(es_bytes.min(FINAL_FRAGMENT_BYTES as u64))
        .context("elementary-stream final fragment size overflow")?;

    let head = read_range(&mut elementary, 0, head_len)?;
    let tail = read_range(&mut elementary, es_bytes - tail_len as u64, tail_len)?;
    let final_bytes = read_range(&mut elementary, es_bytes - final_len as u64, final_len)?;
    let leading_start = demux.leading_unanchored_elementary_start.unwrap_or(0);
    let leading_len_u64 = demux.leading_unanchored_elementary_end
        .unwrap_or(leading_start).saturating_sub(leading_start);
    let leading_len = usize::try_from(leading_len_u64).context("leading unanchored fragment size overflow")?;
    let leading_unanchored = if leading_len > 0 { read_range(&mut elementary, leading_start, leading_len)? } else { Vec::new() };
    let leading_packet_json = serde_json::to_vec_pretty(&demux.leading_unanchored_packet_details)
        .context("serializing leading unanchored packet provenance")?;

    let metadata = FragmentMetadata {
        schema_version: 1,
        description: "Raw, unmodified fragments from the selected TrueHD PID elementary stream.",
        playlist_path: &scan.playlist_path,
        play_item: play_item_number,
        clip_id: &item.clip_id,
        play_item_in_time_45khz: item.in_time_45khz,
        play_item_out_time_45khz: item.out_time_45khz,
        connection_condition: item.connection_condition,
        source_m2ts: &item.stream_path,
        source_m2ts_bytes: source_bytes,
        truehd_pid: pid,
        truehd_pid_hex: format!("0x{pid:04x}"),
        elementary_stream_bytes: es_bytes,
        packet_size: demux.packet_size,
        pes_packet_count: demux.pes_packets,
        continuity_errors: demux.continuity_errors,
        transport_errors: demux.transport_errors,
        leading_unanchored_bytes: demux.leading_unanchored_bytes,
        leading_unanchored_packets: demux.leading_unanchored_packets,
        pes_boundary_coordinate_system: "elementary-stream byte offsets; each range is [elementary_start, elementary_end)",
        interpretation_note: "The previously reported 351 trailing/unclassified bytes were counted after CRC-valid AC-3 frames had been removed. The final 351 bytes here are from the original demultiplexed PID stream and are not asserted to be the same byte range. PES ranges include elementary-stream offsets and PTS, not source M2TS packet offsets.",
    };
    let metadata_json = serde_json::to_vec_pretty(&metadata).context("serializing fragment metadata")?;
    let demux_json = serde_json::to_vec_pretty(&demux).context("serializing demux report")?;
    let pes_json = serde_json::to_vec_pretty(&demux.pes_segments).context("serializing PES segment metadata")?;
    let readme = b"TrueHD fragment diagnostic bundle\n\nAll .bin files contain byte-for-byte payload copied from the selected TrueHD PID elementary stream. No decoding, filtering, or rewriting is performed.\n\nelementary-stream-first-64k.bin: first up to 64 KiB of concatenated elementary payload; it INCLUDES any leading unanchored payload.\nelementary-stream-leading-unanchored.bin: separate copy of the initial PID payload carried by PUSI=0 packets before the first PES start. This is also present at its corresponding offset in the first-64k file.\nelementary-stream-last-256k.bin: final up to 256 KiB.\nelementary-stream-final-351.bin: final up to 351 raw elementary-stream bytes.\nleading-unanchored-packets.json: source M2TS packet offsets, packet indices, payload offsets/lengths, and elementary-stream coordinate ranges.\npes-segments.json: PES payload boundaries and associated PTS values in elementary-stream coordinates.\ndemux-report.json: transport demux counters and complete PES segment metadata.\nmetadata.json: selected playlist, PlayItem, clip, PID, and source details.\n\nImportant: the previously reported 351 unclassified bytes were counted after AC-3 removal. The final-351 raw bytes in this archive are not necessarily that same region.\n";
    write_zip(output_zip, vec![
        ("README.txt", readme.to_vec()),
        ("metadata.json", metadata_json),
        ("demux-report.json", demux_json),
        ("pes-segments.json", pes_json),
        ("elementary-stream-first-64k.bin", head),
        ("elementary-stream-last-256k.bin", tail),
        ("elementary-stream-final-351.bin", final_bytes),
        ("elementary-stream-leading-unanchored.bin", leading_unanchored),
        ("leading-unanchored-packets.json", leading_packet_json),
    ])?;

    Ok(FragmentExtractionReport {
        playlist_path: scan.playlist_path.clone(),
        play_item: play_item_number,
        clip_id: item.clip_id.clone(),
        source_m2ts: item.stream_path.clone(),
        truehd_pid: pid,
        elementary_stream_bytes: es_bytes,
        pes_packet_count: demux.pes_packets,
        packet_size: demux.packet_size,
        continuity_errors: demux.continuity_errors,
        transport_errors: demux.transport_errors,
        output_zip: output_zip.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn zip_writer_emits_zip32_archive_signature() {
        let path = std::env::temp_dir().join(format!("bd-thd-fragment-test-{}.zip", std::process::id()));
        write_zip(&path, vec![("test.txt", b"fragment".to_vec())]).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert_eq!(&bytes[bytes.len() - 22..bytes.len() - 18], b"PK\x05\x06");
        fs::remove_file(path).unwrap();
    }
}
