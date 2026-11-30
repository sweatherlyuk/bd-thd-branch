//! Blu-ray playlist parsing and TrueHD elementary-stream diagnostics.
//!
//! This crate deliberately does not rewrite TrueHD access units. Branch-safe
//! stream construction requires verified AU-boundary selection and decoder-state
//! continuity across real disc playlists; diagnostics alone cannot prove that.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};
use truehd::process::{decode::Decoder, extract::Extractor, parse::Parser};

pub const MPLS_TIMEBASE: u64 = 45_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Playlist {
    pub version: String,
    pub items: Vec<PlaylistItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaylistItem {
    pub index: usize,
    pub clip_id: String,
    pub codec_id: String,
    pub stc_id: u8,
    /// MPLS timestamps are in 45 kHz units.
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
    pub connection_condition: u8,
    pub is_multi_angle: bool,
    pub duration_90khz: u64,
}

fn be_u16(b: &[u8], p: usize) -> Result<u16> {
    let s = b.get(p..p + 2).context("truncated MPLS u16")?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}
fn be_u32(b: &[u8], p: usize) -> Result<u32> {
    let s = b.get(p..p + 4).context("truncated MPLS u32")?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse the primary PlayItem sequence from an MPLS file.
/// Unknown trailing PlayItem fields are skipped using each item's declared length.
pub fn parse_mpls(data: &[u8]) -> Result<Playlist> {
    ensure!(data.len() >= 40, "MPLS file is shorter than its 40-byte header");
    ensure!(&data[0..4] == b"MPLS", "not an MPLS file (bad signature)");
    let version = std::str::from_utf8(&data[4..8]).context("invalid MPLS version")?.to_owned();
    ensure!(matches!(version.as_str(), "0100" | "0200" | "0240" | "0300"), "unsupported MPLS version {version}");
    let playlist_start = be_u32(data, 8)? as usize;
    ensure!(playlist_start + 10 <= data.len(), "playlist section offset is outside the file");
    let section_len = be_u32(data, playlist_start)? as usize;
    let section_end = playlist_start.checked_add(4).and_then(|x| x.checked_add(section_len))
        .context("playlist section length overflow")?;
    ensure!(section_end <= data.len(), "playlist section is truncated");
    let count = be_u16(data, playlist_start + 6)? as usize;
    let mut pos = playlist_start + 10;
    let mut items = Vec::with_capacity(count);

    for index in 0..count {
        let item_len = be_u16(data, pos).context("missing PlayItem length")? as usize;
        let start = pos + 2;
        let end = start.checked_add(item_len).context("PlayItem length overflow")?;
        ensure!(end <= section_end, "PlayItem {} exceeds playlist section", index + 1);
        ensure!(item_len >= 32, "PlayItem {} is too short", index + 1);

        let clip_id = std::str::from_utf8(&data[start..start + 5])
            .context("invalid clip identifier")?.to_owned();
        let codec_id = std::str::from_utf8(&data[start + 5..start + 9])
            .context("invalid clip codec identifier")?.to_owned();
        let flags = be_u16(data, start + 9)?;
        let stc_id = data[start + 11];
        let in_time = be_u32(data, start + 12)? as u64;
        let out_time = be_u32(data, start + 16)? as u64;
        ensure!(out_time > in_time, "PlayItem {} has non-positive duration", index + 1);
        let connection_condition = (flags & 0x000f) as u8;
        let is_multi_angle = flags & 0x0010 != 0;

        items.push(PlaylistItem {
            index: index + 1, clip_id, codec_id, stc_id,
            in_time_45khz: in_time, out_time_45khz: out_time,
            connection_condition, is_multi_angle,
            duration_90khz: (out_time - in_time) * 2,
        });
        pos = end;
    }
    Ok(Playlist { version, items })
}

pub fn load_mpls(path: &Path) -> Result<Playlist> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_mpls(&bytes).with_context(|| format!("parsing {}", path.display()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuReport {
    pub index: u64,
    pub source_offset: u64,
    pub byte_len: usize,
    pub major_sync: bool,
    pub parsed: bool,
    pub decoded_samples: Option<usize>,
    pub sample_rate: Option<u32>,
    pub channels: Option<usize>,
    pub parse_error: Option<String>,
    pub decode_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchReport {
    pub au_index: usize,
    pub byte_offset: u64,
    pub sample_position: u64,
    pub decoder_advance: usize,
    pub valid: bool,
    pub failed_conditions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamReport {
    pub input: String,
    pub access_units: Vec<AuReport>,
    pub branches: Vec<BranchReport>,
    pub total_decoded_samples: u64,
    pub sample_rate: Option<u32>,
    pub decode_errors: usize,
    pub parse_errors: usize,
}

/// Inspect an extracted TrueHD elementary stream. This uses truehdd's extractor,
/// parser, branch model and decoder. It does not infer Blu-ray clip boundaries.
pub fn inspect_truehd(bytes: &[u8], input_name: &str, presentation: usize) -> Result<StreamReport> {
    ensure!(presentation < 4, "presentation must be 0..=3");
    let mut extractor = Extractor::default();
    let mut parser = Parser::default();
    let mut decoder = Decoder::default();
    extractor.push_bytes(bytes);

    let mut access_units = Vec::new();
    let mut total_samples = 0u64;
    let mut sample_rate = None;
    let mut parse_errors = 0usize;
    let mut decode_errors = 0usize;

    for extracted in extractor {
        let frame = match extracted {
            Ok(frame) => frame,
            Err(e) => {
                parse_errors += 1;
                access_units.push(AuReport {
                    index: access_units.len() as u64, source_offset: 0, byte_len: 0,
                    major_sync: false, parsed: false, decoded_samples: None,
                    sample_rate: None, channels: None,
                    parse_error: Some(e.to_string()), decode_error: None,
                });
                continue;
            }
        };
        let mut report = AuReport {
            index: frame.index, source_offset: frame.offset, byte_len: frame.data.len(),
            major_sync: frame.is_major_sync(), parsed: false, decoded_samples: None,
            sample_rate: None, channels: None, parse_error: None, decode_error: None,
        };
        let au = match parser.parse_recovering(&frame) {
            Some(au) => au,
            None => {
                parse_errors += 1;
                decoder.reset_for_next_major_sync();
                report.parse_error = Some("parser resynchronised; access unit not parsed".into());
                access_units.push(report);
                continue;
            }
        };
        report.parsed = true;
        match decoder.decode_presentation(&au, presentation) {
            Ok(decoded) => {
                total_samples += decoded.sample_length as u64;
                sample_rate = Some(decoded.sampling_frequency);
                report.decoded_samples = Some(decoded.sample_length);
                report.sample_rate = Some(decoded.sampling_frequency);
                report.channels = Some(decoded.channel_count);
            }
            Err(e) => {
                decode_errors += 1;
                report.decode_error = Some(e.to_string());
            }
        }
        access_units.push(report);
    }

    let branches = parser.branches().iter().map(|b| BranchReport {
        au_index: b.au_index, byte_offset: b.byte_offset, sample_position: b.sample,
        decoder_advance: b.advance, valid: b.conditions.is_valid(),
        failed_conditions: b.conditions.failed().into_iter().map(str::to_owned).collect(),
    }).collect();

    Ok(StreamReport {
        input: input_name.to_owned(), access_units, branches,
        total_decoded_samples: total_samples, sample_rate,
        decode_errors, parse_errors,
    })
}

pub fn inspect_file(path: &Path, presentation: usize) -> Result<StreamReport> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    inspect_truehd(&bytes, &path.display().to_string(), presentation)
}

pub fn write_json<T: Serialize>(value: &T, path: &Path) -> Result<()> {
    let json = serde_json::to_vec_pretty(value)?;
    fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_truehd_fixture_can_be_extracted_and_decoded() {
        let report = inspect_truehd(truehd::process::EXAMPLE_DATA, "upstream-fixture", 0).unwrap();
        assert!(!report.access_units.is_empty());
        assert_eq!(report.parse_errors, 0);
        assert_eq!(report.decode_errors, 0);
        assert!(report.total_decoded_samples > 0);
    }

    #[test]
    fn rejects_bad_mpls_signature() {
        assert!(parse_mpls(b"not a playlist").is_err());
    }

    #[test]
    fn rejects_truncated_mpls() {
        assert!(parse_mpls(b"MPLS0100").is_err());
    }

    #[test]
    fn parses_minimal_playlist_item() {
        let mut b = vec![0u8; 40];
        b[0..4].copy_from_slice(b"MPLS");
        b[4..8].copy_from_slice(b"0100");
        b[8..12].copy_from_slice(&40u32.to_be_bytes());
        // Playlist section: length, reserved, playitem count, subpath count.
        let mut sec = Vec::new();
        sec.extend_from_slice(&0u32.to_be_bytes());
        sec.extend_from_slice(&[0, 0]);
        sec.extend_from_slice(&1u16.to_be_bytes());
        sec.extend_from_slice(&0u16.to_be_bytes());
        let mut item = Vec::new();
        item.extend_from_slice(b"00001");
        item.extend_from_slice(b"M2TS");
        item.extend_from_slice(&0x0015u16.to_be_bytes());
        item.push(0);
        item.extend_from_slice(&100u32.to_be_bytes());
        item.extend_from_slice(&90100u32.to_be_bytes());
        item.extend_from_slice(&[0u8; 8]);
        item.push(0);
        item.push(0);
        item.extend_from_slice(&0u16.to_be_bytes());
        sec.extend_from_slice(&(item.len() as u16).to_be_bytes());
        sec.extend_from_slice(&item);
        let len = (sec.len() - 4) as u32;
        sec[0..4].copy_from_slice(&len.to_be_bytes());
        b.extend_from_slice(&sec);
        let parsed = parse_mpls(&b).unwrap();
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].clip_id, "00001");
        assert_eq!(parsed.items[0].duration_90khz, 180000);
        assert_eq!(parsed.items[0].connection_condition, 5);
        assert!(parsed.items[0].is_multi_angle);
    }
}
