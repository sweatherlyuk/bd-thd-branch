//! Native access-unit boundary detection for Blu-ray MPEG-TS video elementary streams.
//! This module counts coded pictures without invoking ffmpeg/ffprobe. It deliberately
//! does not synthesize presentation timestamps: those remain PES-level unless a codec
//! parser can establish a picture timestamp unambiguously.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec { Avc, Hevc, Mpeg2 }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnitRange { pub start: usize, pub end: usize }

#[derive(Debug, Clone, Copy)]
struct Nal { start: usize, payload: usize, end: usize, code: u8 }

fn start_codes(data: &[u8]) -> Vec<Nal> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        let prefix = if data[i..].starts_with(&[0,0,0,1]) { 4 }
            else if data[i..].starts_with(&[0,0,1]) { 3 } else { i += 1; continue };
        let start = i;
        let payload = i + prefix;
        i = payload;
        while i + 3 < data.len() && !data[i..].starts_with(&[0,0,1]) && !data[i..].starts_with(&[0,0,0,1]) { i += 1; }
        let end = if i + 3 >= data.len() { data.len() } else { i };
        if payload < end { out.push(Nal { start, payload, end, code: data[payload] }); }
    }
    out
}

fn first_ue_is_zero(data: &[u8]) -> Option<bool> {
    // Only the leading Exp-Golomb code is needed. Decode its prefix directly
    // from EBSP, skipping emulation-prevention bytes without copying whole slices.
    let mut leading_zero_bits = 0usize;
    let mut ebsp_zero_run = 0usize;
    for &byte in data {
        if ebsp_zero_run >= 2 && byte == 3 { continue; }
        for bit in (0..8).rev() {
            if (byte >> bit) & 1 != 0 {
                return Some(leading_zero_bits == 0);
            }
            leading_zero_bits += 1;
            if leading_zero_bits > 31 { return None; }
        }
        if byte == 0 { ebsp_zero_run += 1; } else { ebsp_zero_run = 0; }
    }
    None
}

fn avc_first_slice(data: &[u8], nal: Nal) -> Option<bool> {
    let kind = nal.code & 0x1f;
    if !(1..=5).contains(&kind) { return None; }
    first_ue_is_zero(&data[nal.payload + 1..nal.end])
}

fn hevc_first_slice(data: &[u8], nal: Nal) -> Option<bool> {
    if nal.payload + 2 >= nal.end { return None; }
    let kind = (nal.code >> 1) & 0x3f;
    if kind > 31 { return None; }
    // first_slice_segment_in_pic_flag is the first RBSP bit after the 2-byte NAL header.
    let rbsp = rbsp(&data[nal.payload + 2..nal.end]);
    rbsp.first().map(|b| b & 0x80 != 0)
}

pub fn access_units(data: &[u8], codec: VideoCodec) -> Vec<AccessUnitRange> {
    let nals = start_codes(data);
    let mut starts = Vec::new();
    match codec {
        VideoCodec::Mpeg2 => {
            for nal in &nals {
                if nal.code == 0x00 { starts.push(nal.start); }
            }
        }
        VideoCodec::Avc => {
            for nal in &nals {
                if avc_first_slice(data, *nal) == Some(true) { starts.push(nal.start); }
            }
        }
        VideoCodec::Hevc => {
            for nal in &nals {
                if hevc_first_slice(data, *nal) == Some(true) { starts.push(nal.start); }
            }
        }
    }
    starts.sort_unstable();
    starts.dedup();
    starts.iter().enumerate().map(|(i, &start)| AccessUnitRange {
        start, end: starts.get(i + 1).copied().unwrap_or(data.len()),
    }).filter(|r| r.end > r.start).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_mpeg2_picture_start_codes() {
        let es = [0,0,1,0x00,0,0,0,0, 0,0,1,0x00,0,0,0,0];
        assert_eq!(access_units(&es, VideoCodec::Mpeg2).len(), 2);
    }

    #[test]
    fn counts_avc_first_mb_zero_slices_as_picture_starts() {
        // Annex-B, type-1 slice, first_mb_in_slice=ue(0) then slice_type=ue(0).
        let es = [0,0,1,0x41,0xC0, 0,0,1,0x41,0x80];
        assert_eq!(access_units(&es, VideoCodec::Avc).len(), 2);
    }

    #[test]
    fn counts_hevc_first_slice_segment_flag() {
        let es = [0,0,1,0x02,0x01,0x80, 0,0,1,0x02,0x01,0x40];
        assert_eq!(access_units(&es, VideoCodec::Hevc).len(), 1);
    }
}
