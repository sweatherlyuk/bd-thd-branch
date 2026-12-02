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

fn rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 { zeros = 0; continue; }
        out.push(b);
        if b == 0 { zeros += 1; } else { zeros = 0; }
    }
    out
}

fn first_ue_is_zero(data: &[u8]) -> Option<bool> {
    let bytes = rbsp(data);
    let mut zeroes = 0usize;
    let mut found = false;
    for byte in bytes {
        for bit in (0..8).rev() {
            let value = (byte >> bit) & 1;
            if !found {
                if value == 0 { zeroes += 1; if zeroes > 31 { return None; } }
                else { found = true; }
            } else {
                // For ue(v), codeNum is 2^leadingZeroBits - 1 + suffix.
                // If leadingZeroBits is zero, the value is zero.
                return Some(zeroes == 0);
            }
        }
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
