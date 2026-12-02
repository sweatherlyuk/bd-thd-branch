use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

fn u16be(data: &[u8], p: usize) -> Result<u16> {
    let end = p.checked_add(2).context("CPI offset overflow")?;
    let bytes = data.get(p..end).context("truncated CPI u16")?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn u32be(data: &[u8], p: usize) -> Result<u32> {
    let end = p.checked_add(4).context("CPI offset overflow")?;
    let bytes = data.get(p..end).context("truncated CPI u32")?;
    Ok(u32::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3],
    ]))
}

#[derive(Debug, Clone, Copy)]
struct EpMapDirectoryEntry {
    pid: u16,
    ep_stream_type: u8,
    num_coarse: usize,
    num_fine: usize,
    map_start: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpCoarseEntry {
    pub ref_ep_fine_id: u32,
    pub pts_ep: u16,
    pub spn_ep: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpFineEntry {
    pub angle_change_point: bool,
    pub i_end_position_offset: u8,
    pub pts_ep: u16,
    pub spn_ep: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpMap {
    pub pid: u16,
    pub ep_stream_type: u8,
    pub map_start_offset: u32,
    pub coarse: Vec<EpCoarseEntry>,
    pub fine: Vec<EpFineEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CpiInfo {
    pub cpi_type: u8,
    pub streams: Vec<EpMap>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccessPoint {
    /// Reconstructed presentation timestamp in 45 kHz ticks.
    pub pts_45khz: u64,
    /// Source packet number in the clip's M2TS transport stream.
    pub spn: u32,
    pub angle_change_point: bool,
    pub i_end_position_offset: u8,
}

impl EpMap {
    pub fn access_points(&self) -> Result<Vec<AccessPoint>> {
        let mut points = Vec::new();

        for (coarse_index, coarse) in self.coarse.iter().enumerate() {
            let start = usize::try_from(coarse.ref_ep_fine_id)
                .context("CPI fine-entry reference does not fit this platform")?;
            let end = self
                .coarse
                .get(coarse_index + 1)
                .map(|next| usize::try_from(next.ref_ep_fine_id))
                .transpose()
                .context("CPI fine-entry reference does not fit this platform")?
                .unwrap_or(self.fine.len());

            ensure!(
                start < end && end <= self.fine.len(),
                "CPI PID 0x{:04x}: coarse fine-entry range {}..{} is invalid for {} fine entries",
                self.pid,
                start,
                end,
                self.fine.len()
            );

            // CPI stores PTS in a split 32-bit, 45 kHz representation:
            // the low bit of coarse PTS and the low 8 bits are reserved.
            let coarse_pts = ((coarse.pts_ep & !1) as u64) << 18;
            let coarse_spn = coarse.spn_ep & !0x1ffff;

            for fine in &self.fine[start..end] {
                let pts_45khz = coarse_pts + ((fine.pts_ep as u64) << 8);
                let spn = coarse_spn
                    .checked_add(fine.spn_ep)
                    .context("CPI reconstructed SPN overflow")?;

                points.push(AccessPoint {
                    pts_45khz,
                    spn,
                    angle_change_point: fine.angle_change_point,
                    i_end_position_offset: fine.i_end_position_offset,
                });
            }
        }

        ensure!(
            !points.is_empty() || (self.coarse.is_empty() && self.fine.is_empty()),
            "CPI PID 0x{:04x}: coarse/fine tables contain no access points",
            self.pid
        );

        // SPN is the physical order in the clip and must remain monotonic.
        // PTS can reset at an STC boundary, so validate its ordering only after
        // the caller has restricted the points to one selected STC sequence.
        for pair in points.windows(2) {
            ensure!(
                pair[0].spn <= pair[1].spn,
                "CPI PID 0x{:04x}: access-point SPNs are not monotonic",
                self.pid
            );
        }

        Ok(points)
    }

    /// Return the indexed point with the greatest PTS not later than the
    /// requested 45 kHz presentation time. This is a seek point, not an
    /// exact frame or splice position.
    pub fn lookup_at_or_before(&self, pts_45khz: u64) -> Result<Option<AccessPoint>> {
        Ok(self
            .access_points()?
            .into_iter()
            .filter(|point| point.pts_45khz <= pts_45khz)
            .max_by_key(|point| (point.pts_45khz, point.spn)))
    }
}

/// Parse the CLPI CPI section at \`offset\`.
///
/// The CPI section contains a stream/PID directory followed by one EP_map
/// per directory entry. An EP_map begins with a 32-bit fine-table offset;
/// it does not have an additional length field. Each map is bounded by the
/// next map's start address (or the end of the CPI section for the final map).
pub fn parse_cpi(data: &[u8], offset: u32) -> Result<Option<CpiInfo>> {
    if offset == 0 {
        return Ok(None);
    }

    let start = usize::try_from(offset).context("CPI file offset does not fit this platform")?;
    let declared_len = usize::try_from(u32be(data, start)?)
        .context("CPI section length does not fit this platform")?;

    // A zero-length CPI section is explicitly permitted by libbluray and
    // represents no available EP_map directory.
    if declared_len == 0 {
        return Ok(None);
    }

    let payload_start = start.checked_add(4).context("CPI section offset overflow")?;
    let end = payload_start
        .checked_add(declared_len)
        .context("CPI section length overflow")?;
    ensure!(
        end <= data.len(),
        "CPI section at 0x{start:x} extends beyond the CLPI file"
    );
    ensure!(
        declared_len >= 4,
        "CPI section is too short for its header and stream count"
    );

    let mut p = payload_start;
    let type_word = u16be(data, p)?;
    p = p.checked_add(2).context("CPI header offset overflow")?;
    let cpi_type = (type_word & 0x000f) as u8;
    ensure!(cpi_type == 1, "unsupported CLPI CPI_type {cpi_type}");

    // EP_map_start_address values are relative to the byte immediately after
    // the 12 reserved bits and CPI_type field (the current position).
    let ep_map_base = p;
    p = p.checked_add(1).context("CPI reserved-byte offset overflow")?;
    let count = *data.get(p).context("truncated CPI stream PID count")? as usize;
    p = p.checked_add(1).context("CPI stream-count offset overflow")?;

    let directory_bytes = count
        .checked_mul(13)
        .context("CPI stream directory size overflow")?;
    let directory_end = p
        .checked_add(directory_bytes)
        .context("CPI stream directory offset overflow")?;
    ensure!(
        directory_end <= end,
        "CPI stream directory ({count} entries) exceeds section bounds"
    );

    let mut directories = Vec::with_capacity(count);
    for _ in 0..count {
        let pid = u16be(data, p)?;
        p += 2;

        let packed = u16be(data, p)?;
        p += 2;
        let ep_stream_type = (packed & 0x000f) as u8;

        let num_coarse = u16be(data, p)? as usize;
        p += 2;

        let fine_count_bytes = data
            .get(p..p.checked_add(3).context("CPI fine-count offset overflow")?)
            .context("truncated CPI 18-bit fine-entry count")?;
        let num_fine = ((fine_count_bytes[0] as usize) << 16)
            | ((fine_count_bytes[1] as usize) << 8)
            | fine_count_bytes[2] as usize;
        p += 3;

        let relative = usize::try_from(u32be(data, p)?)
            .context("CPI EP_map relative offset does not fit this platform")?;
        p += 4;
        let map_start = ep_map_base
            .checked_add(relative)
            .context("CPI EP_map address overflow")?;

        ensure!(
            map_start >= directory_end && map_start < end,
            "CPI PID 0x{pid:04x}: EP_map start 0x{map_start:x} is outside the CPI map area"
        );

        directories.push(EpMapDirectoryEntry {
            pid,
            ep_stream_type,
            num_coarse,
            num_fine,
            map_start,
        });
    }

    let mut map_starts: Vec<usize> = directories.iter().map(|entry| entry.map_start).collect();
    map_starts.sort_unstable();
    ensure!(
        map_starts.windows(2).all(|pair| pair[0] < pair[1]),
        "CPI contains duplicate EP_map start addresses"
    );

    let mut streams = Vec::with_capacity(count);
    for directory in directories {
        let map_end = map_starts
            .iter()
            .copied()
            .find(|candidate| *candidate > directory.map_start)
            .unwrap_or(end);

        let map_header_end = directory
            .map_start
            .checked_add(4)
            .context("EP_map header bounds overflow")?;
        ensure!(
            map_header_end <= map_end,
            "CPI PID 0x{:04x}: EP_map header is truncated or overlaps the next map",
            directory.pid
        );
        let fine_relative = usize::try_from(u32be(data, directory.map_start)?)
            .context("EP_map fine-table offset does not fit this platform")?;
        let coarse_start = directory
            .map_start
            .checked_add(4)
            .context("EP_map coarse-table offset overflow")?;
        let coarse_bytes = directory
            .num_coarse
            .checked_mul(8)
            .context("EP_map coarse-table size overflow")?;
        let coarse_end = coarse_start
            .checked_add(coarse_bytes)
            .context("EP_map coarse-table bounds overflow")?;

        ensure!(
            coarse_end <= map_end,
            "CPI PID 0x{:04x}: EP_map coarse table is truncated or overlaps the next map",
            directory.pid
        );

        let fine_start = directory
            .map_start
            .checked_add(fine_relative)
            .context("EP_map fine-table offset overflow")?;
        let fine_bytes = directory
            .num_fine
            .checked_mul(4)
            .context("EP_map fine-table size overflow")?;
        let fine_end = fine_start
            .checked_add(fine_bytes)
            .context("EP_map fine-table bounds overflow")?;

        ensure!(
            fine_start >= coarse_end && fine_end <= map_end,
            "CPI PID 0x{:04x}: EP_map fine-table offset/count is outside its bounded map",
            directory.pid
        );

        let mut coarse = Vec::with_capacity(directory.num_coarse);
        let mut q = coarse_start;
        for _ in 0..directory.num_coarse {
            let packed = u32be(data, q)?;
            q += 4;
            let spn_ep = u32be(data, q)?;
            q += 4;

            coarse.push(EpCoarseEntry {
                ref_ep_fine_id: packed >> 14,
                pts_ep: (packed & 0x3fff) as u16,
                spn_ep,
            });
        }

        let mut fine = Vec::with_capacity(directory.num_fine);
        q = fine_start;
        for _ in 0..directory.num_fine {
            let packed = u32be(data, q)?;
            q += 4;

            fine.push(EpFineEntry {
                angle_change_point: packed & 0x8000_0000 != 0,
                i_end_position_offset: ((packed >> 28) & 0x07) as u8,
                pts_ep: ((packed >> 17) & 0x07ff) as u16,
                spn_ep: packed & 0x1ffff,
            });
        }

        let map_start_offset = u32::try_from(directory.map_start)
            .context("EP_map offset exceeds the 32-bit CLPI address space")?;
        let map = EpMap {
            pid: directory.pid,
            ep_stream_type: directory.ep_stream_type,
            map_start_offset,
            coarse,
            fine,
        };

        // Validate all coarse-to-fine references and reconstructed SPNs now,
        // rather than allowing malformed offsets to reach scan-time lookup.
        let _ = map.access_points()?;
        streams.push(map);
    }

    Ok(Some(CpiInfo { cpi_type, streams }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_fine(pts_ep: u16, spn_ep: u32, angle_change_point: bool, end_offset: u8) -> u32 {
        ((angle_change_point as u32) << 31)
            | (((end_offset as u32) & 0x07) << 28)
            | (((pts_ep as u32) & 0x07ff) << 17)
            | (spn_ep & 0x1ffff)
    }

    fn append_map(cpi: &mut Vec<u8>, directory_start: usize, index: usize) {
        let map_start = cpi.len();
        let relative = (map_start - 6) as u32;
        let directory_offset = directory_start + index * 13 + 9;
        cpi[directory_offset..directory_offset + 4].copy_from_slice(&relative.to_be_bytes());

        // EP_map starts with fine_start_address, followed by coarse entries.
        // Two coarse entries reference four fine entries.
        cpi.extend_from_slice(&20u32.to_be_bytes());
        cpi.extend_from_slice(&((0u32 << 14) | 2).to_be_bytes());
        cpi.extend_from_slice(&100u32.to_be_bytes());
        cpi.extend_from_slice(&((2u32 << 14) | 4).to_be_bytes());
        cpi.extend_from_slice(&0x0002_0000u32.to_be_bytes());

        cpi.extend_from_slice(&pack_fine(0, 100, false, 0).to_be_bytes());
        cpi.extend_from_slice(&pack_fine(1, 110, true, 3).to_be_bytes());
        cpi.extend_from_slice(&pack_fine(0, 5, false, 0).to_be_bytes());
        cpi.extend_from_slice(&pack_fine(1, 15, false, 0).to_be_bytes());
    }

    fn fixture(stream_count: usize) -> Vec<u8> {
        let mut data = vec![0u8; 32];
        data[0..4].copy_from_slice(b"HDMV");
        data[4..8].copy_from_slice(b"0200");
        data[16..20].copy_from_slice(&32u32.to_be_bytes());

        let mut cpi = vec![0u8; 8];
        cpi[4..6].copy_from_slice(&1u16.to_be_bytes()); // reserved bits + CPI_type
        cpi[6] = 0; // reserved
        cpi[7] = stream_count as u8;

        let directory_start = cpi.len();
        for index in 0..stream_count {
            cpi.extend_from_slice(&(0x1100u16 + index as u16).to_be_bytes());
            cpi.extend_from_slice(&[0, if index == 0 { 3 } else { 4 }]); // primary/secondary audio
            cpi.extend_from_slice(&2u16.to_be_bytes()); // two coarse entries
            cpi.extend_from_slice(&[0, 0, 4]); // 18-bit fine-entry count: four
            cpi.extend_from_slice(&0u32.to_be_bytes()); // patched below
        }

        for index in 0..stream_count {
            append_map(&mut cpi, directory_start, index);
        }

        let section_len = (cpi.len() - 4) as u32;
        cpi[0..4].copy_from_slice(&section_len.to_be_bytes());
        data.extend_from_slice(&cpi);
        data
    }

    fn first_map_start(data: &[u8]) -> usize {
        let relative = u32be(data, 32 + 8 + 9).unwrap() as usize;
        32 + 6 + relative
    }

    #[test]
    fn parses_multiple_pid_maps_and_reconstructs_timestamp_spn_pairs() {
        let data = fixture(2);
        let cpi = parse_cpi(&data, 32).unwrap().unwrap();

        assert_eq!(cpi.cpi_type, 1);
        assert_eq!(cpi.streams.len(), 2);
        assert_eq!(cpi.streams[0].pid, 0x1100);
        assert_eq!(cpi.streams[1].pid, 0x1101);
        assert_eq!(cpi.streams[0].ep_stream_type, 3);
        assert_eq!(cpi.streams[1].ep_stream_type, 4);

        let points = cpi.streams[0].access_points().unwrap();
        assert_eq!(points.len(), 4);
        assert_eq!((points[0].pts_45khz, points[0].spn), (524_288, 100));
        assert_eq!((points[1].pts_45khz, points[1].spn), (524_544, 110));
        assert_eq!((points[2].pts_45khz, points[2].spn), (1_048_576, 131_077));
        assert_eq!((points[3].pts_45khz, points[3].spn), (1_048_832, 131_087));
        assert!(points[1].angle_change_point);
        assert_eq!(points[1].i_end_position_offset, 3);

        assert_eq!(
            cpi.streams[0]
                .lookup_at_or_before(524_400)
                .unwrap()
                .unwrap()
                .spn,
            100
        );
        assert_eq!(
            cpi.streams[0]
                .lookup_at_or_before(524_544)
                .unwrap()
                .unwrap()
                .spn,
            110
        );
        assert_eq!(
            cpi.streams[0]
                .lookup_at_or_before(1_048_700)
                .unwrap()
                .unwrap()
                .spn,
            131_077
        );
        assert!(cpi.streams[0]
            .lookup_at_or_before(524_000)
            .unwrap()
            .is_none());
    }

    #[test]
    fn rejects_truncated_map_tables_and_out_of_range_offsets() {
        let mut truncated = fixture(1);
        truncated.truncate(truncated.len() - 1);
        assert!(parse_cpi(&truncated, 32).is_err());

        let mut bad_map_offset = fixture(1);
        let directory_offset = 32 + 8 + 9;
        bad_map_offset[directory_offset..directory_offset + 4]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_cpi(&bad_map_offset, 32).is_err());

        let mut overlapping_directory = fixture(1);
        overlapping_directory[directory_offset..directory_offset + 4]
            .copy_from_slice(&0u32.to_be_bytes());
        assert!(parse_cpi(&overlapping_directory, 32).is_err());

        let mut bad_fine_offset = fixture(1);
        let map_start = first_map_start(&bad_fine_offset);
        bad_fine_offset[map_start..map_start + 4]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_cpi(&bad_fine_offset, 32).is_err());
    }

    #[test]
    fn rejects_invalid_coarse_to_fine_references() {
        let mut data = fixture(1);
        let map_start = first_map_start(&data);
        // First coarse entry's 18-bit fine reference points past the fine table.
        data[map_start + 4..map_start + 8]
            .copy_from_slice(&(0x3ffffu32 << 14).to_be_bytes());
        assert!(parse_cpi(&data, 32).is_err());
    }

    #[test]
    fn treats_zero_length_cpi_as_no_ep_map() {
        let mut data = vec![0u8; 36];
        data[32..36].copy_from_slice(&0u32.to_be_bytes());
        assert!(parse_cpi(&data, 32).unwrap().is_none());
    }
}
