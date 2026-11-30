use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

fn u16be(data: &[u8], p: usize) -> Result<u16> {
    let end = p.checked_add(2).context("CPI offset overflow")?;
    let b = data.get(p..end).context("truncated CPI u16")?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}
fn u32be(data: &[u8], p: usize) -> Result<u32> {
    let end = p.checked_add(4).context("CPI offset overflow")?;
    let b = data.get(p..end).context("truncated CPI u32")?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}
fn bounded_end(data: &[u8], start: usize, label: &str) -> Result<usize> {
    let len = u32be(data, start)? as usize;
    let end = start.checked_add(4).and_then(|v| v.checked_add(len))
        .context("CPI section length overflow")?;
    ensure!(end <= data.len(), "CPI {label} section extends beyond CLPI file");
    Ok(end)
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
    pub pts_45khz: u64,
    pub spn: u32,
    pub angle_change_point: bool,
    pub i_end_position_offset: u8,
}

impl EpMap {
    pub fn access_points(&self) -> Result<Vec<AccessPoint>> {
        let mut points = Vec::new();
        for (ci, coarse) in self.coarse.iter().enumerate() {
            let start = coarse.ref_ep_fine_id as usize;
            let end = self.coarse.get(ci + 1)
                .map(|v| v.ref_ep_fine_id as usize).unwrap_or(self.fine.len());
            ensure!(start <= end && end <= self.fine.len(),
                "CPI PID 0x{:04x}: coarse fine-entry range is invalid", self.pid);
            let coarse_pts = ((coarse.pts_ep & !1) as u64) << 18;
            let coarse_spn = coarse.spn_ep & !0x1ffff;
            for fine in &self.fine[start..end] {
                let pts = coarse_pts + ((fine.pts_ep as u64) << 8);
                let spn = coarse_spn.checked_add(fine.spn_ep as u32)
                    .context("CPI reconstructed SPN overflow")?;
                points.push(AccessPoint {
                    pts_45khz: pts, spn,
                    angle_change_point: fine.angle_change_point,
                    i_end_position_offset: fine.i_end_position_offset,
                });
            }
        }
        ensure!(!points.is_empty() || (self.coarse.is_empty() && self.fine.is_empty()),
            "CPI map contains no resolvable access points");
        for pair in points.windows(2) {
            ensure!(pair[0].pts_45khz <= pair[1].pts_45khz,
                "CPI PID 0x{:04x}: access-point PTS values are not monotonic", self.pid);
            ensure!(pair[0].spn <= pair[1].spn,
                "CPI PID 0x{:04x}: access-point SPNs are not monotonic", self.pid);
        }
        Ok(points)
    }

    /// Return the nearest indexed random-access point at or before the requested
    /// 45 kHz presentation time. This is an index lookup, not an exact cut point.
    pub fn lookup_at_or_before(&self, pts_45khz: u64) -> Result<Option<AccessPoint>> {
        Ok(self.access_points()?.into_iter().take_while(|p| p.pts_45khz <= pts_45khz).last())
    }
}

pub fn parse_cpi(data: &[u8], offset: u32) -> Result<Option<CpiInfo>> {
    if offset == 0 { return Ok(None); }
    let start = offset as usize;
    let end = bounded_end(data, start, "CPI")?;
    let mut p = start.checked_add(4).context("CPI offset overflow")?;
    ensure!(p.checked_add(4).map(|v| v <= end).unwrap_or(false), "truncated CPI header");
    let type_byte = data[p + 1];
    let cpi_type = type_byte & 0x0f;
    ensure!(cpi_type == 1, "unsupported CLPI CPI_type {cpi_type}");
    p += 2; // 12 reserved bits and CPI_type
    p += 1; // reserved byte
    let count = *data.get(p).filter(|_| p < end).context("truncated CPI stream count")? as usize;
    p += 1;
    ensure!(count <= (end - p) / 13, "CPI stream directory exceeds section bounds");
    let ep_map_base = start.checked_add(6).context("CPI map base overflow")?;
    let mut dirs = Vec::with_capacity(count);
    for _ in 0..count {
        let pid = u16be(data, p)?; p += 2;
        let packed = u16be(data, p)?; p += 2;
        let ep_stream_type = (packed & 0x000f) as u8;
        let num_coarse = u16be(data, p)? as usize; p += 2;
        let num_fine = ((*data.get(p).context("truncated CPI fine count")? as usize) << 16)
            | ((*data.get(p + 1).context("truncated CPI fine count")? as usize) << 8)
            | (*data.get(p + 2).context("truncated CPI fine count")? as usize);
        p += 3;
        let relative = u32be(data, p)? as usize; p += 4;
        let map_start = ep_map_base.checked_add(relative).context("CPI EP_map offset overflow")?;
        dirs.push((pid, ep_stream_type, num_coarse, num_fine, map_start));
    }
    let mut streams = Vec::with_capacity(count);
    for (pid, ep_stream_type, num_coarse, num_fine, map_start) in dirs {
        ensure!(map_start >= p && map_start < end,
            "CPI PID 0x{pid:04x}: EP_map offset is outside CPI section");
        let map_len = u32be(data, map_start)? as usize;
        let map_end = map_start.checked_add(4).and_then(|v| v.checked_add(map_len))
            .context("EP_map length overflow")?;
        ensure!(map_end <= end, "CPI PID 0x{pid:04x}: EP_map exceeds CPI section");
        let fine_relative = u32be(data, map_start + 4)? as usize;
        let coarse_start = map_start.checked_add(8).context("EP_map offset overflow")?;
        let coarse_bytes = num_coarse.checked_mul(8).context("EP coarse count overflow")?;
        let coarse_end = coarse_start.checked_add(coarse_bytes).context("EP coarse bounds overflow")?;
        ensure!(coarse_end <= map_end, "CPI PID 0x{pid:04x}: coarse table is truncated");
        let fine_start = map_start.checked_add(fine_relative).context("EP fine offset overflow")?;
        let fine_bytes = num_fine.checked_mul(4).context("EP fine count overflow")?;
        let fine_end = fine_start.checked_add(fine_bytes).context("EP fine bounds overflow")?;
        ensure!(fine_start >= coarse_end && fine_end <= map_end,
            "CPI PID 0x{pid:04x}: fine table offset/count is outside EP_map");
        let mut coarse = Vec::with_capacity(num_coarse);
        let mut q = coarse_start;
        for _ in 0..num_coarse {
            let a = u32be(data, q)?; q += 4;
            let b = u32be(data, q)?; q += 4;
            coarse.push(EpCoarseEntry {
                ref_ep_fine_id: a >> 14,
                pts_ep: (a & 0x3fff) as u16,
                spn_ep: b,
            });
        }
        let mut fine = Vec::with_capacity(num_fine);
        q = fine_start;
        for _ in 0..num_fine {
            let v = u32be(data, q)?; q += 4;
            fine.push(EpFineEntry {
                angle_change_point: v & 0x8000_0000 != 0,
                i_end_position_offset: ((v >> 28) & 0x07) as u8,
                pts_ep: ((v >> 17) & 0x07ff) as u16,
                spn_ep: v & 0x1ffff,
            });
        }
        let map_start_offset = u32::try_from(map_start).context("EP_map offset exceeds 32-bit CLPI address space")?;
        let map = EpMap { pid, ep_stream_type, map_start_offset, coarse, fine };
        // Validate all cross-table references and reconstructed values at parse time.
        let _ = map.access_points()?;
        streams.push(map);
    }
    Ok(Some(CpiInfo { cpi_type, streams }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(two_streams: bool) -> Vec<u8> {
        let mut b = vec![0u8; 32];
        b[0..4].copy_from_slice(b"HDMV");
        b[4..8].copy_from_slice(b"0200");
        let cpi_at = b.len();
        b[16..20].copy_from_slice(&(cpi_at as u32).to_be_bytes());
        let count = if two_streams { 2 } else { 1 };
        let mut cpi = vec![0u8; 4];
        cpi.extend_from_slice(&[0, 1]); // reserved + CPI type
        cpi.extend_from_slice(&[0, count as u8]); // reserved + PID count
        let directory_start = cpi.len();
        for i in 0..count {
            cpi.extend_from_slice(&(0x1100u16 + i as u16).to_be_bytes());
            cpi.extend_from_slice(&[0, 1]); // reserved bits + EP stream type
            cpi.extend_from_slice(&1u16.to_be_bytes()); // one coarse
            cpi.extend_from_slice(&[0, 0, 2]); // 18-bit fine count: two entries
            cpi.extend_from_slice(&0u32.to_be_bytes()); // patched map offset
        }
        let map_base = 6usize;
        for i in 0..count {
            let map_start = cpi.len();
            let relative = map_start - map_base;
            let dir = directory_start + i * 13 + 9;
            cpi[dir..dir + 4].copy_from_slice(&(relative as u32).to_be_bytes());
            cpi.extend_from_slice(&20u32.to_be_bytes()); // map length
            cpi.extend_from_slice(&16u32.to_be_bytes()); // fine table relative to map
            // coarse: ref fine 0, PTS high 0, SPN 100
            cpi.extend_from_slice(&0u32.to_be_bytes());
            cpi.extend_from_slice(&100u32.to_be_bytes());
            // fine: PTS 0 / SPN 100, then PTS 1 / SPN 110
            cpi.extend_from_slice(&100u32.to_be_bytes());
            cpi.extend_from_slice(&(1u32 << 17 | 110).to_be_bytes());
        }
        let len = (cpi.len() - 4) as u32;
        cpi[0..4].copy_from_slice(&len.to_be_bytes());
        b.extend_from_slice(&cpi);
        b
    }

    #[test]
    fn parses_maps_for_multiple_pids_and_looks_up_pts_spn() {
        let b = fixture(true);
        let cpi = parse_cpi(&b, 32).unwrap().unwrap();
        assert_eq!(cpi.streams.len(), 2);
        assert_eq!(cpi.streams[1].pid, 0x1101);
        let points = cpi.streams[0].access_points().unwrap();
        assert_eq!(points[0].spn, 100);
        assert_eq!(points[1].spn, 110);
        assert_eq!(cpi.streams[0].lookup_at_or_before(256).unwrap().unwrap().spn, 110);
        assert_eq!(cpi.streams[0].lookup_at_or_before(100).unwrap().unwrap().spn, 100);
    }

    #[test]
    fn rejects_truncated_and_out_of_range_ep_maps() {
        let mut b = fixture(false);
        b.truncate(b.len() - 2);
        assert!(parse_cpi(&b, 32).is_err());
        let mut b = fixture(false);
        // First directory's relative map address points beyond the CPI section.
        b[32 + 4 + 4 + 9..32 + 4 + 4 + 13]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_cpi(&b, 32).is_err());
    }
}
