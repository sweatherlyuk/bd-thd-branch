use crate::clpi_cpi::{parse_cpi, CpiInfo};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use crate::mpls_stn::PlaylistStream;
fn be_u16(data: &[u8], p: usize) -> Result<u16> {
    let end = p.checked_add(2).context("CLPI offset overflow")?;
    let b = data.get(p..end).context("truncated CLPI u16")?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}
fn be_u32(data: &[u8], p: usize) -> Result<u32> {
    let end = p.checked_add(4).context("CLPI offset overflow")?;
    let b = data.get(p..end).context("truncated CLPI u32")?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}
fn section_end(data: &[u8], offset: u32, label: &str) -> Result<usize> {
    let start = offset as usize;
    ensure!(start > 0, "CLPI {label} section is absent");
    let len = be_u32(data, start)? as usize;
    let end = start.checked_add(4).and_then(|v| v.checked_add(len)).context("CLPI section length overflow")?;
    ensure!(end <= data.len(), "CLPI {label} section is truncated");
    Ok(end)
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClpiStream {
    pub pid: u16, pub coding_type: u8, pub format: Option<u8>,
    pub sample_rate_code: Option<u8>, pub language: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClpiProgram {
    pub spn_program_sequence_start: u32, pub program_map_pid: u16, pub streams: Vec<ClpiStream>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClpiStcSequence {
    pub pcr_pid: u16, pub spn_stc_start: u32,
    pub presentation_start_time: u32, pub presentation_end_time: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClpiAtcSequence {
    pub spn_atc_start: u32, pub offset_stc_id: u8, pub stc_sequences: Vec<ClpiStcSequence>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClpiInfo {
    pub version: String, pub program_info_offset: u32, pub sequence_info_offset: u32,
    pub cpi_offset: u32, pub programs: Vec<ClpiProgram>,
    pub atc_sequences: Vec<ClpiAtcSequence>, pub cpi: Option<CpiInfo>, pub cpi_error: Option<String>,
}
fn parse_language(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 3 && bytes[..3].iter().all(|b| b.is_ascii_alphabetic()) {
        Some(String::from_utf8_lossy(&bytes[..3]).to_string())
    } else { None }
}
/// Parse CLPI header, ProgramInfo, SequenceInfo and CPI/EP_map tables.
pub fn parse_clpi(data: &[u8]) -> Result<ClpiInfo> {
    ensure!(data.len() >= 28, "CLPI file is shorter than its header");
    ensure!(&data[0..4] == b"HDMV", "not a CLPI file (bad signature)");
    let version = std::str::from_utf8(&data[4..8]).context("invalid CLPI version")?.to_string();
    ensure!(matches!(version.as_str(), "0100" | "0200" | "0240" | "0300"), "unsupported CLPI version {version}");
    let sequence_info_offset = be_u32(data, 8)?;
    let program_info_offset = be_u32(data, 12)?;
    let cpi_offset = be_u32(data, 16)?;
    let program_end = section_end(data, program_info_offset, "ProgramInfo")?;
    let mut p = program_info_offset as usize + 4;
    ensure!(p + 2 <= program_end, "truncated CLPI ProgramInfo header");
    p += 1;
    let num_programs = data[p] as usize; p += 1;
    ensure!(num_programs <= (program_end - p) / 8, "CLPI program count exceeds ProgramInfo bounds");
    let mut programs = Vec::with_capacity(num_programs);
    for _ in 0..num_programs {
        let spn = be_u32(data, p)?; p += 4;
        let map_pid = be_u16(data, p)?; p += 2;
        let stream_count = *data.get(p).context("truncated CLPI stream count")? as usize; p += 1;
        let _groups = *data.get(p).context("truncated CLPI group count")?; p += 1;
        let mut streams = Vec::with_capacity(stream_count);
        for _ in 0..stream_count {
            let pid = be_u16(data, p)?; p += 2;
            let attr_len = *data.get(p).context("truncated CLPI stream attribute length")? as usize; p += 1;
            ensure!(attr_len >= 1, "empty CLPI StreamCodingInfo");
            let attr_end = p.checked_add(attr_len).context("CLPI attribute length overflow")?;
            ensure!(attr_end <= program_end, "CLPI StreamCodingInfo exceeds ProgramInfo bounds");
            let coding_type = data[p];
            let (format, sample_rate_code, language) = if matches!(coding_type, 0x03..=0x04 | 0x80..=0x86 | 0xa1..=0xa2) {
                ensure!(attr_len >= 5, "short CLPI audio StreamCodingInfo for PID 0x{pid:04x}");
                (Some(data[p + 1] >> 4), Some(data[p + 1] & 0x0f), parse_language(&data[p + 2..p + 5]))
            } else if matches!(coding_type, 0x90..=0x91 | 0xa0) {
                (None, None, parse_language(&data[p + 1..p + 4]))
            } else if coding_type == 0x92 {
                ensure!(attr_len >= 5, "short CLPI TextST StreamCodingInfo");
                (None, None, parse_language(&data[p + 2..p + 5]))
            } else { (None, None, None) };
            streams.push(ClpiStream { pid, coding_type, format, sample_rate_code, language });
            p = attr_end;
        }
        programs.push(ClpiProgram { spn_program_sequence_start: spn, program_map_pid: map_pid, streams });
    }
    let mut atc_sequences = Vec::new();
    if sequence_info_offset != 0 {
        let seq_end = section_end(data, sequence_info_offset, "SequenceInfo")?;
        let mut q = sequence_info_offset as usize + 4;
        ensure!(q + 2 <= seq_end, "truncated CLPI SequenceInfo header");
        q += 1;
        let count = data[q] as usize; q += 1;
        for _ in 0..count {
            ensure!(q + 6 <= seq_end, "truncated CLPI ATC sequence");
            let spn_atc_start = be_u32(data, q)?; q += 4;
            let stc_count = data[q] as usize; q += 1;
            let offset_stc_id = data[q]; q += 1;
            let mut stcs = Vec::with_capacity(stc_count);
            for _ in 0..stc_count {
                ensure!(q + 14 <= seq_end, "truncated CLPI STC sequence");
                let pcr_pid = be_u16(data, q)?; q += 2;
                let spn_stc_start = be_u32(data, q)?; q += 4;
                let presentation_start_time = be_u32(data, q)?; q += 4;
                let presentation_end_time = be_u32(data, q)?; q += 4;
                stcs.push(ClpiStcSequence { pcr_pid, spn_stc_start, presentation_start_time, presentation_end_time });
            }
            atc_sequences.push(ClpiAtcSequence { spn_atc_start, offset_stc_id, stc_sequences: stcs });
        }
    }
    let (cpi, cpi_error) = match parse_cpi(data, cpi_offset) {
        Ok(cpi) => (cpi, None),
        Err(error) => (None, Some(format!("parsing CLPI CPI/EP_map: {error:#}"))),
    };
    Ok(ClpiInfo { version, program_info_offset, sequence_info_offset, cpi_offset, programs, atc_sequences, cpi, cpi_error })
}
pub fn truehd_pids(info: &ClpiInfo) -> Vec<&ClpiStream> {
    info.programs.iter().flat_map(|p| p.streams.iter()).filter(|s| s.coding_type == 0x83).collect()
}
/// Return PIDs corroborated by both the selected PlayItem audio STN table
/// and CLPI ProgramInfo. No PID is guessed when either side is ambiguous.
pub fn discover_truehd_pids(stn: &[PlaylistStream], info: &ClpiInfo) -> Vec<u16> {
    let mut pids: Vec<u16> = stn.iter()
        .filter(|s| matches!(s.category.as_str(), "primary_audio" | "secondary_audio") && s.coding_type == Some(0x83))
        .filter_map(|s| s.pid)
        .filter(|pid| truehd_pids(info).iter().any(|clpi_stream| clpi_stream.pid == *pid))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_program_stream_and_truehd_pid() {
        let mut data = vec![0u8; 40];
        data[0..4].copy_from_slice(b"HDMV");
        data[4..8].copy_from_slice(b"0200");
        data[12..16].copy_from_slice(&40u32.to_be_bytes());
        let mut section = Vec::new();
        section.extend_from_slice(&[0, 0, 0, 0]); // section length placeholder
        section.extend_from_slice(&[0, 1]); // reserved, one program
        section.extend_from_slice(&100u32.to_be_bytes());
        section.extend_from_slice(&0x1000u16.to_be_bytes());
        section.extend_from_slice(&[1, 0]); // one stream, zero groups
        section.extend_from_slice(&0x1100u16.to_be_bytes());
        section.push(17); // StreamCodingInfo length, including coding_type
        section.push(0x83); // TrueHD
        section.extend_from_slice(&[0x11, b'e', b'n', b'g']);
        section.extend_from_slice(&[0u8; 12]);
        let length = (section.len() - 4) as u32;
        section[0..4].copy_from_slice(&length.to_be_bytes());
        data.extend_from_slice(&section);
        let parsed = parse_clpi(&data).unwrap();
        assert_eq!(parsed.programs.len(), 1);
        assert_eq!(parsed.programs[0].streams[0].pid, 0x1100);
        assert_eq!(truehd_pids(&parsed).iter().map(|s| s.pid).collect::<Vec<_>>(), vec![0x1100]);
        let stn = vec![PlaylistStream {
            category: "primary_audio".into(), index: 0, stream_type: 1,
            pid: Some(0x1100), subpath_id: None, subclip_id: None,
            coding_type: Some(0x83), language: Some("eng".into()),
        }];
        assert_eq!(discover_truehd_pids(&stn, &parsed), vec![0x1100]);
    }
    #[test]
    fn rejects_truncated_program_info() {
        let mut data = vec![0u8; 40];
        data[0..4].copy_from_slice(b"HDMV");
        data[4..8].copy_from_slice(b"0100");
        data[12..16].copy_from_slice(&39u32.to_be_bytes());
        assert!(parse_clpi(&data).is_err());
    }
}
