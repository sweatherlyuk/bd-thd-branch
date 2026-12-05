//! Native Annex-B / MPEG-2 video parsing for Blu-ray timing diagnostics.
//!
//! Access-unit detection is deliberately separate from timing extraction. Codec
//! timing is reported only when the relevant sequence syntax explicitly supports
//! a fixed picture cadence; PES PTS remains the source of absolute presentation time.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec { Avc, Hevc, Mpeg2 }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnitRange { pub start: usize, pub end: usize }

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodecTiming {
    pub frame_rate: Option<String>,
    /// Picture duration in 1/1568 of a 90 kHz tick.
    pub frame_duration_90khz_subticks: Option<i64>,
    pub provenance: Option<String>,
    pub fixed_cadence: bool,
    /// Whether each detected access unit is a complete progressive frame, not a field.
    pub picture_units_are_frames: Option<bool>,
    /// SPS syntax that establishes whether each coded picture is a complete frame or a field.
    pub picture_structure_provenance: Option<String>,
}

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
    let mut leading_zero_bits = 0usize;
    let mut ebsp_zero_run = 0usize;
    for (index, &byte) in data.iter().enumerate() {
        if ebsp_zero_run >= 2 && byte == 3
            && data.get(index + 1).is_some_and(|next| *next <= 3)
        {
            ebsp_zero_run = 0;
            continue;
        }
        for bit in (0..8).rev() {
            if (byte >> bit) & 1 != 0 { return Some(leading_zero_bits == 0); }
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
    Some(data[nal.payload + 2] & 0x80 != 0)
}

pub fn access_units(data: &[u8], codec: VideoCodec) -> Vec<AccessUnitRange> {
    let nals = start_codes(data);
    let mut starts = Vec::new();
    match codec {
        VideoCodec::Mpeg2 => for nal in &nals { if nal.code == 0x00 { starts.push(nal.start); } },
        VideoCodec::Avc => for nal in &nals { if avc_first_slice(data, *nal) == Some(true) { starts.push(nal.start); } },
        VideoCodec::Hevc => for nal in &nals { if hevc_first_slice(data, *nal) == Some(true) { starts.push(nal.start); } },
    }
    starts.sort_unstable(); starts.dedup();
    starts.iter().enumerate().map(|(i, &start)| AccessUnitRange {
        start, end: starts.get(i + 1).copied().unwrap_or(data.len()),
    }).filter(|r| r.end > r.start).collect()
}

#[derive(Clone)]
struct Bits { data: Vec<u8>, bit: usize }
impl Bits {
    fn from_ebsp(data: &[u8]) -> Self {
        let mut rbsp = Vec::with_capacity(data.len());
        let mut zeros = 0;
        for (index, &b) in data.iter().enumerate() {
            if zeros >= 2 && b == 3
                && data.get(index + 1).is_some_and(|next| *next <= 3)
            {
                zeros = 0;
                continue;
            }
            rbsp.push(b);
            if b == 0 { zeros += 1; } else { zeros = 0; }
        }
        Self { data: rbsp, bit: 0 }
    }
    fn read(&mut self, n: usize) -> Option<u64> {
        if n > 64 || self.bit.checked_add(n)? > self.data.len() * 8 { return None; }
        let mut v = 0u64;
        for _ in 0..n { v = (v << 1) | u64::from((self.data[self.bit / 8] >> (7 - self.bit % 8)) & 1); self.bit += 1; }
        Some(v)
    }
    fn flag(&mut self) -> Option<bool> { Some(self.read(1)? != 0) }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read(1)? == 0 { zeros += 1; if zeros > 31 { return None; } }
        if zeros == 0 { return Some(0); }
        let suffix = self.read(zeros)? as u32;
        Some(((1u32 << zeros) - 1).checked_add(suffix)?)
    }
    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let magnitude = ((code + 1) / 2) as i32;
        Some(if code & 1 == 0 { -magnitude } else { magnitude })
    }
    fn skip(&mut self, mut n: usize) -> Option<()> {
        // read() deliberately caps individual reads at 64 bits. Syntax fields
        // such as HEVC general_profile_tier_level are wider, so consume them
        // in bounded chunks rather than passing the full width to read().
        while n > 0 {
            let chunk = n.min(64);
            self.read(chunk)?;
            n -= chunk;
        }
        Some(())
    }
}

fn ratio_timing(num_units: u32, time_scale: u32, multiplier: u32) -> Option<(String, i64)> {
    if num_units == 0 || time_scale == 0 || multiplier == 0 { return None; }
    let numerator = u64::from(time_scale);
    let denominator = u64::from(num_units) * u64::from(multiplier);
    let gcd = gcd(numerator, denominator);
    let rate = format!("{}/{}", numerator / gcd, denominator / gcd);
    let duration = (90_000i128 * i128::from(denominator) * 1_568 + i128::from(numerator) / 2) / i128::from(numerator);
    Some((rate, i64::try_from(duration).ok()?))
}
fn gcd(mut a: u64, mut b: u64) -> u64 { while b != 0 { let r = a % b; a = b; b = r; } a }

fn avc_skip_scaling_list(bits: &mut Bits, size: usize) -> Option<()> {
    let mut last = 8i32; let mut next = 8i32;
    for _ in 0..size {
        if next != 0 { next = (last + bits.se()?).rem_euclid(256); }
        if next != 0 { last = next; }
    }
    Some(())
}
fn avc_vui_timing(bits: &mut Bits) -> Option<CodecTiming> {
    if bits.flag()? { let idc = bits.read(8)? as u8; if idc == 255 { bits.skip(32)?; } }
    if bits.flag()? {}
    if bits.flag()? { bits.skip(4)?; let desc = bits.flag()?; if desc { bits.skip(24)?; } }
    if bits.flag()? { bits.ue()?; bits.ue()?; }
    let timing_present = bits.flag()?;
    if !timing_present { return Some(CodecTiming::default()); }
    let num_units = bits.read(32)? as u32;
    let time_scale = bits.read(32)? as u32;
    let fixed = bits.flag()?;
    if !fixed { return Some(CodecTiming { provenance: Some("AVC_VUI_timing_non_fixed_cadence".into()), ..CodecTiming::default() }); }
    let (rate, duration) = ratio_timing(num_units, time_scale, 2)?;
    Some(CodecTiming { frame_rate: Some(rate), frame_duration_90khz_subticks: Some(duration),
        provenance: Some("AVC_SPS_VUI_fixed_frame_rate".into()), fixed_cadence: true,
        picture_units_are_frames: Some(true), ..CodecTiming::default() })
}
fn avc_sps_timing(data: &[u8], nal: Nal) -> Option<CodecTiming> {
    let mut b = Bits::from_ebsp(&data[nal.payload + 1..nal.end]);
    let profile = b.read(8)? as u8;
    b.skip(16)?; b.ue()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135 | 144) {
        let chroma = b.ue()?;
        if chroma == 3 { b.flag()?; }
        b.ue()?; b.ue()?; b.flag()?;
        if b.flag()? {
            let count = if chroma == 3 { 12 } else { 8 };
            for i in 0..count { if b.flag()? { avc_skip_scaling_list(&mut b, if i < 6 { 16 } else { 64 })?; } }
        }
    }
    b.ue()?;
    let poc = b.ue()?;
    if poc == 0 { b.ue()?; }
    else if poc == 1 {
        b.flag()?; b.se()?; b.se()?;
        let count = b.ue()?; if count > 256 { return None; }
        for _ in 0..count { b.se()?; }
    } else if poc > 2 { return None; }
    b.ue()?; b.flag()?; b.ue()?; b.ue()?;
    let frame_mbs_only = b.flag()?;
    let mb_adaptive_frame_field = if !frame_mbs_only { Some(b.flag()?) } else { None };
    b.flag()?;
    if b.flag()? { b.ue()?; b.ue()?; b.ue()?; b.ue()?; }
    let mut timing = if b.flag()? {
        avc_vui_timing(&mut b)?
    } else {
        CodecTiming::default()
    };
    timing.picture_units_are_frames = frame_mbs_only.then_some(true);
    timing.picture_structure_provenance = Some(if frame_mbs_only {
        "AVC_SPS_frame_mbs_only_flag=1_frame_pictures".to_owned()
    } else if mb_adaptive_frame_field == Some(true) {
        "AVC_SPS_frame_mbs_only_flag=0_mb_adaptive_frame_field_flag=1_requires_slice_field_pic_flag".to_owned()
    } else {
        "AVC_SPS_frame_mbs_only_flag=0_field_coding_capable_requires_slice_field_pic_flag".to_owned()
    });
    Some(timing)
}

fn mpeg2_timing(data: &[u8], nals: &[Nal]) -> Option<CodecTiming> {
    const RATES: [(u32,u32); 9] = [(0,0),(24_000,1_001),(24,1),(25,1),(30_000,1_001),(30,1),(50,1),(60_000,1_001),(60,1)];
    let sequences = nals.iter().filter(|n| n.code == 0xb3 && n.payload + 5 <= n.end).collect::<Vec<_>>();
    if sequences.len() != 1 { return Some(CodecTiming { provenance: Some("MPEG2_multiple_or_missing_sequence_headers".into()), ..CodecTiming::default() }); }
    let sequence = sequences[0];
    let code = data[sequence.payload + 4] & 0x0f;
    let (mut num, mut den) = *RATES.get(code as usize)?;
    if num == 0 { return None; }
    // MPEG-2 sequence_extension may refine the base sequence-header rate.
    for ext in nals.iter().filter(|n| n.code == 0xb5 && n.payload < n.end) {
        let mut b = Bits::from_ebsp(&data[ext.payload + 1..ext.end]);
        if b.read(4)? == 1 {
            b.skip(8 + 1 + 2 + 2 + 2 + 12 + 1 + 8 + 1)?;
            let n = b.read(2)? as u32;
            let d = b.read(5)? as u32;
            num = num.checked_mul(n + 1)?;
            den = den.checked_mul(d + 1)?;
            break;
        }
    }
    // Picture-coding extensions identify field pictures. Until field pairing is
    // modelled, do not assign a full-frame duration to individual field AUs.
    let mut picture_coding_extensions = 0usize;
    for ext in nals.iter().filter(|n| n.code == 0xb5 && n.payload < n.end) {
        let mut b = Bits::from_ebsp(&data[ext.payload + 1..ext.end]);
        if b.read(4)? == 8 {
            picture_coding_extensions += 1;
            b.skip(16 + 2)?;
            if b.read(2)? != 3 {
                return Some(CodecTiming { provenance: Some("MPEG2_field_picture_timing_not_yet_resolved".into()), picture_units_are_frames: Some(false), ..CodecTiming::default() });
            }
        }
    }
    if picture_coding_extensions == 0 {
        return Some(CodecTiming { provenance: Some("MPEG2_picture_coding_extension_missing".into()), ..CodecTiming::default() });
    }
    let rate_gcd = gcd(u64::from(num), u64::from(den));
    let duration = (90_000i128 * i128::from(den) * 1_568 + i128::from(num)/2) / i128::from(num);
    Some(CodecTiming { frame_rate: Some(format!("{}/{}",u64::from(num)/rate_gcd,u64::from(den)/rate_gcd)),
        frame_duration_90khz_subticks: i64::try_from(duration).ok(), provenance: Some("MPEG2_sequence_header_and_extension_frame_rate".into()), fixed_cadence: true,
        picture_units_are_frames: Some(true), ..CodecTiming::default() })
}

fn hevc_skip_profile_tier_level(b: &mut Bits, max_sub_layers: usize) -> Option<()> {
    b.skip(96)?;
    let mut profile = [false; 7]; let mut level = [false; 7];
    for i in 0..max_sub_layers { profile[i] = b.flag()?; level[i] = b.flag()?; }
    if max_sub_layers > 0 { for _ in max_sub_layers..8 { b.skip(2)?; } }
    for i in 0..max_sub_layers { if profile[i] { b.skip(88)?; } if level[i] { b.skip(8)?; } }
    Some(())
}
fn hevc_skip_scaling_list(b: &mut Bits) -> Option<()> {
    for size_id in 0..4 { for matrix_id in (0..6).step_by(if size_id == 3 { 3 } else { 1 }) {
        if !b.flag()? { b.ue()?; } else {
            let coef_num = 64usize.min(1usize << (4 + (size_id * 2)));
            if size_id > 1 { b.se()?; }
            for _ in 0..coef_num { b.se()?; }
        }
        let _ = matrix_id;
    }} Some(())
}
fn hevc_skip_st_rps(b: &mut Bits, idx: usize, prior: &[usize]) -> Option<usize> {
    if idx != 0 && b.flag()? {
        b.flag()?; b.ue()?;
        let ref_count = *prior.last()?;
        let mut count = 0;
        for _ in 0..=ref_count { let used = b.flag()?; let use_delta = if used { true } else { b.flag()? }; if used || use_delta { count += 1; } }
        Some(count)
    } else {
        let neg = b.ue()? as usize; let pos = b.ue()? as usize;
        if neg + pos > 1024 { return None; }
        for _ in 0..neg { b.ue()?; b.flag()?; }
        for _ in 0..pos { b.ue()?; b.flag()?; }
        Some(neg + pos)
    }
}
fn hevc_vui_timing(b: &mut Bits) -> Option<CodecTiming> {
    if b.flag()? { let idc = b.read(8)?; if idc == 255 { b.skip(32)?; } }
    if b.flag()? {}
    if b.flag()? { b.skip(4)?; if b.flag()? { b.skip(24)?; } }
    if b.flag()? { b.ue()?; b.ue()?; }
    b.flag()?; // neutral_chroma_indication_flag
    let field_seq = b.flag()?;
    let frame_field_info_present = b.flag()?;
    if b.flag()? { for _ in 0..4 { b.ue()?; } }
    let picture_structure_provenance = Some(format!(
        "HEVC_SPS_VUI_field_seq_flag={};frame_field_info_present_flag={}",
        u8::from(field_seq), u8::from(frame_field_info_present)
    ));
    if !b.flag()? {
        return Some(CodecTiming {
            provenance: Some("HEVC_SPS_VUI_picture_structure_without_timing_info".into()),
            picture_units_are_frames: Some(!field_seq),
            picture_structure_provenance,
            ..CodecTiming::default()
        });
    }
    let num_units = b.read(32)? as u32;
    let time_scale = b.read(32)? as u32;
    if field_seq {
        return Some(CodecTiming {
            provenance: Some("HEVC_SPS_VUI_field_sequence_timing".into()),
            picture_units_are_frames: Some(false),
            picture_structure_provenance,
            ..CodecTiming::default()
        });
    }
    let poc_proportional = b.flag()?;
    if !poc_proportional {
        return Some(CodecTiming {
            provenance: Some("HEVC_VUI_timing_without_POC_proportional_cadence".into()),
            picture_units_are_frames: Some(true),
            picture_structure_provenance,
            ..CodecTiming::default()
        });
    }
    let ticks = b.ue()?.checked_add(1)?;
    let (rate, duration) = ratio_timing(num_units, time_scale, ticks)?;
    Some(CodecTiming { frame_rate: Some(rate), frame_duration_90khz_subticks: Some(duration),
        provenance: Some("HEVC_SPS_VUI_POC_proportional_timing".into()), fixed_cadence: true,
        picture_units_are_frames: Some(true), picture_structure_provenance })
}
fn hevc_sps_timing(data: &[u8], nal: Nal) -> Option<CodecTiming> {
    let mut b = Bits::from_ebsp(&data[nal.payload + 2..nal.end]);
    b.skip(4)?;
    let max_sub = b.read(3)? as usize; b.flag()?;
    hevc_skip_profile_tier_level(&mut b, max_sub)?;
    b.ue()?;
    let chroma = b.ue()?; if chroma == 3 { b.flag()?; }
    b.ue()?; b.ue()?;
    if b.flag()? { for _ in 0..4 { b.ue()?; } }
    b.ue()?; b.ue()?; let log2_max_poc_lsb_minus4 = b.ue()?;
    let ordering_all = b.flag()?;
    for _ in (if ordering_all { 0 } else { max_sub })..=max_sub { b.ue()?; b.ue()?; b.ue()?; }
    for _ in 0..6 { b.ue()?; }
    if b.flag()? && b.flag()? { hevc_skip_scaling_list(&mut b)?; }
    b.flag()?; b.flag()?;
    if b.flag()? { b.skip(4+4)?; b.flag()?; b.ue()?; b.ue()?; b.flag()?; }
    let num_rps = b.ue()? as usize; if num_rps > 64 { return None; }
    let mut prior = Vec::new();
    for i in 0..num_rps { prior.push(hevc_skip_st_rps(&mut b, i, &prior)?); }
    if b.flag()? { let n = b.ue()? as usize; if n > 32 { return None; } for _ in 0..n { b.skip(log2_max_poc_lsb_minus4 as usize + 4)?; b.flag()?; } }
    b.flag()?; b.flag()?;
    if b.flag()? {
        hevc_vui_timing(&mut b)
    } else {
        Some(CodecTiming {
            provenance: Some("HEVC_SPS_VUI_absent_picture_structure_unconfirmed".into()),
            ..CodecTiming::default()
        })
    }
}

/// Return the most relevant sequence-level cadence. Non-fixed or incomplete syntax
/// is intentionally returned as unknown rather than guessed from a common rate.
pub fn codec_timing(data: &[u8], codec: VideoCodec) -> CodecTiming {
    let nals = start_codes(data);
    match codec {
        VideoCodec::Mpeg2 => mpeg2_timing(data, &nals).unwrap_or_default(),
        VideoCodec::Avc | VideoCodec::Hevc => {
            let mut timings = Vec::new();
            for nal in &nals {
                let is_sps = match codec {
                    VideoCodec::Avc => nal.code & 0x1f == 7,
                    VideoCodec::Hevc => (nal.code >> 1) & 0x3f == 33,
                    VideoCodec::Mpeg2 => false,
                };
                if !is_sps { continue; }
                let parsed = match codec {
                    VideoCodec::Avc => avc_sps_timing(data, *nal),
                    VideoCodec::Hevc => hevc_sps_timing(data, *nal),
                    VideoCodec::Mpeg2 => None,
                };
                match parsed {
                    Some(timing) => timings.push(timing),
                    None => return CodecTiming { provenance: Some("codec_SPS_timing_parse_incomplete".into()), ..CodecTiming::default() },
                }
            }
            if timings.is_empty() { return CodecTiming::default(); }
            let first = timings[0].clone();
            if timings.iter().any(|timing|
                timing.frame_rate != first.frame_rate
                    || timing.frame_duration_90khz_subticks != first.frame_duration_90khz_subticks
                    || timing.fixed_cadence != first.fixed_cadence
                    || timing.picture_units_are_frames != first.picture_units_are_frames
            ) {
                return CodecTiming { provenance: Some("multiple_SPS_timing_parameters_disagree".into()), ..CodecTiming::default() };
            }
            first
        }
    }
}


/// One access-unit boundary emitted by the incremental Annex-B scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingAccessUnit {
    pub access_unit_index: u64,
    pub elementary_start: u64,
    pub elementary_end: u64,
    pub containing_pes_index: u64,
    pub containing_pes_pts_90khz: Option<u64>,
    pub containing_pes_unwrapped_pts_90khz: Option<i64>,
    pub is_pes_timestamp_anchor: bool,
}

#[derive(Debug, Clone, Copy)]
struct PrefixByte {
    offset: u64,
    pes_index: u64,
    pts_90khz: Option<u64>,
    unwrapped_pts_90khz: Option<i64>,
}

struct PendingNal {
    start: PrefixByte,
    header: Vec<u8>,
}

struct PendingAccessUnit {
    index: u64,
    start: u64,
    pes_index: u64,
    pts_90khz: Option<u64>,
    unwrapped_pts_90khz: Option<i64>,
    is_anchor: bool,
}

/// Incremental picture-start detector. It buffers at most three possible
/// Annex-B prefix bytes and the first three bytes of the current NAL; slice
/// payloads and complete access units are never retained.
pub struct StreamingAccessUnitScanner {
    codec: VideoCodec,
    zeroes: std::collections::VecDeque<PrefixByte>,
    nal: Option<PendingNal>,
    current_au: Option<PendingAccessUnit>,
    last_anchor_pes: Option<u64>,
    next_index: u64,
    total_bytes: u64,
}

impl StreamingAccessUnitScanner {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            zeroes: std::collections::VecDeque::with_capacity(3),
            nal: None,
            current_au: None,
            last_anchor_pes: None,
            next_index: 0,
            total_bytes: 0,
        }
    }

    fn needed_header_bytes(&self) -> usize {
        match self.codec {
            VideoCodec::Mpeg2 => 1,
            VideoCodec::Avc => 2,
            VideoCodec::Hevc => 3,
        }
    }

    fn feed_nal_byte<F>(&mut self, byte: u8, on_access_unit: &mut F)
    where
        F: FnMut(StreamingAccessUnit),
    {
        let codec = self.codec;
        let needed = self.needed_header_bytes();
        let Some(nal) = self.nal.as_mut() else { return; };
        if nal.header.len() >= needed { return; }
        nal.header.push(byte);
        if nal.header.len() != needed { return; }

        let is_picture_start = match codec {
            VideoCodec::Mpeg2 => nal.header[0] == 0x00,
            VideoCodec::Avc => {
                let kind = nal.header[0] & 0x1f;
                (1..=5).contains(&kind) && first_ue_is_zero(&nal.header[1..]) == Some(true)
            }
            VideoCodec::Hevc => {
                let kind = (nal.header[0] >> 1) & 0x3f;
                kind <= 31 && nal.header[2] & 0x80 != 0
            }
        };
        let start = is_picture_start.then_some(nal.start);
        if let Some(start) = start {
            self.start_access_unit(start, on_access_unit);
        }
    }

    fn start_access_unit<F>(&mut self, start: PrefixByte, on_access_unit: &mut F)
    where
        F: FnMut(StreamingAccessUnit),
    {
        if let Some(previous) = self.current_au.take() {
            if start.offset > previous.start {
                on_access_unit(StreamingAccessUnit {
                    access_unit_index: previous.index,
                    elementary_start: previous.start,
                    elementary_end: start.offset,
                    containing_pes_index: previous.pes_index,
                    containing_pes_pts_90khz: previous.pts_90khz,
                    containing_pes_unwrapped_pts_90khz: previous.unwrapped_pts_90khz,
                    is_pes_timestamp_anchor: previous.is_anchor,
                });
            }
        }

        let is_anchor = self.last_anchor_pes != Some(start.pes_index);
        if is_anchor {
            self.last_anchor_pes = Some(start.pes_index);
        }
        self.current_au = Some(PendingAccessUnit {
            index: self.next_index,
            start: start.offset,
            pes_index: start.pes_index,
            pts_90khz: start.pts_90khz,
            unwrapped_pts_90khz: start.unwrapped_pts_90khz,
            is_anchor,
        });
        self.next_index += 1;
    }

    pub fn push<F>(&mut self, chunk: crate::video_stream::PesPayloadChunk<'_>, on_access_unit: &mut F)
    where
        F: FnMut(StreamingAccessUnit),
    {
        for (index, &byte) in chunk.bytes.iter().enumerate() {
            let meta = PrefixByte {
                offset: chunk.elementary_offset + index as u64,
                pes_index: chunk.pes_index,
                pts_90khz: chunk.pts_90khz,
                unwrapped_pts_90khz: chunk.unwrapped_pts_90khz,
            };
            self.total_bytes = meta.offset.saturating_add(1);

            if byte == 0 {
                if self.zeroes.len() == 3 {
                    self.zeroes.pop_front();
                    self.feed_nal_byte(0, on_access_unit);
                }
                self.zeroes.push_back(meta);
                continue;
            }

            if byte == 1 && self.zeroes.len() >= 2 {
                let start = *self.zeroes.front().expect("at least two zero bytes");
                self.zeroes.clear();
                self.nal = Some(PendingNal { start, header: Vec::with_capacity(3) });
                continue;
            }

            while self.zeroes.pop_front().is_some() {
                self.feed_nal_byte(0, on_access_unit);
            }
            self.feed_nal_byte(byte, on_access_unit);
        }
    }

    /// Flush the final picture using the total elementary-stream byte count.
    pub fn finish<F>(&mut self, total_bytes: u64, on_access_unit: &mut F)
    where
        F: FnMut(StreamingAccessUnit),
    {
        while self.zeroes.pop_front().is_some() {
            self.feed_nal_byte(0, on_access_unit);
        }
        let end = total_bytes.max(self.total_bytes);
        if let Some(previous) = self.current_au.take() {
            if end > previous.start {
                on_access_unit(StreamingAccessUnit {
                    access_unit_index: previous.index,
                    elementary_start: previous.start,
                    elementary_end: end,
                    containing_pes_index: previous.pes_index,
                    containing_pes_pts_90khz: previous.pts_90khz,
                    containing_pes_unwrapped_pts_90khz: previous.unwrapped_pts_90khz,
                    is_pes_timestamp_anchor: previous.is_anchor,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BitWriter { bits: Vec<bool> }
    impl BitWriter {
        fn write(&mut self, value: u64, width: usize) {
            for shift in (0..width).rev() { self.bits.push(((value >> shift) & 1) != 0); }
        }
        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let width = (32 - code.leading_zeros()) as usize;
            self.write(0, width - 1);
            self.write(u64::from(code), width);
        }
        fn finish(mut self) -> Vec<u8> {
            self.bits.push(true);
            while self.bits.len() % 8 != 0 { self.bits.push(false); }
            self.bits.chunks(8).map(|chunk| {
                chunk.iter().fold(0u8, |v, bit| (v << 1) | u8::from(*bit))
            }).collect()
        }
    }
    fn ebsp(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut zeros = 0;
        for &byte in rbsp {
            if zeros >= 2 && byte <= 3 { out.push(3); zeros = 0; }
            out.push(byte);
            if byte == 0 { zeros += 1; } else { zeros = 0; }
        }
        out
    }
    fn hex_bytes(hex: &str) -> Vec<u8> {
        hex.as_bytes().chunks_exact(2).map(|pair| {
            let digit = |byte: u8| match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => panic!("invalid hex fixture"),
            };
            (digit(pair[0]) << 4) | digit(pair[1])
        }).collect()
    }

    #[test]
    fn ebsp_removal_preserves_a_literal_three_after_an_emulation_prevention_byte() {
        let mut bits = Bits::from_ebsp(&[0x00, 0x00, 0x03, 0x03, 0x00]);
        assert_eq!(bits.read(32), Some(0x0000_0300));
        let mut bits = Bits::from_ebsp(&[0x00, 0x00, 0x03, 0xe9]);
        assert_eq!(bits.read(32), Some(0x0000_03e9));
    }

    #[test]
    fn bit_reader_skip_supports_fields_wider_than_u64() {
        let mut bits = Bits::from_ebsp(&[0xff; 12].into_iter().chain([0xa5]).collect::<Vec<_>>());
        bits.skip(96).unwrap();
        assert_eq!(bits.read(8), Some(0xa5));

        let mut bits = Bits::from_ebsp(&[0xff; 11].into_iter().chain([0x5a]).collect::<Vec<_>>());
        bits.skip(88).unwrap();
        assert_eq!(bits.read(8), Some(0x5a));
    }

    #[test]
    fn parses_extracted_hevc_disc_sps_variants_as_complete_progressive_frames() {
        // Actual SPS NALs extracted from the five-PlayItem HEVC regression disc.
        // PID 0x1015 is 1080p; PID 0x1011 is 2160p.
        let fixtures = [
            "00000001420101222000000300900000030000030099a003c08010e4d8d35924f841470f1c0903b0e18361a0842f081210088401006e1a306c341085ca0a021044170b02a0ac28035407080e007d02b4180a8200b858150561401aa038407003e8158a10d35e9e860d7430341b1b8c0d0703a1b1b181a0e432130c8602418101f1f1c1e307426120e0c04304038108200940ff0869af21720482659024120984f09048381d0984e1209072190985c2c120c080f8f8e0f183a130907060218201c0841004a07f286894d082c838e52181702f2c80b80dc06b05f82e03503a06606b06306006a0640e00b20730660c80e405803900ab07707402a81c7ffc12434498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe090a10e9af4f4306ba181a0d8dc6068381d0d8d8c0d072190986430120c080f8f8e0f183a130907060218201c0841004a07f843a6bc85c81209964090482613c24120e0742613848241c86426170b04830203e3e383c60e84c241c1808608070210401281fca1a929a1059071ca4302e05e5901701b80d60bf05c06a0740cc0d60c60c00d40c81c01640e60cc1901c80b007201560ee0e8055038fff82486a498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe090a10e9af4f4306ba181a0d8dc6068381d0d8d8c0d072190986430120c080f8f8e0f183a130907060218201c0841004a07f86a498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe091115c96a5de02d4244026d94000138d0001d4c03e24b909c0004c4b80009897000098970001312e8b8402080",
            "00000001420101222000000300900000030000030099a001e020021c4d8d35924f841470f1c0903b0e18361a0842f081210088401006e1a306c341085ca0a021044170b02a0ac28035407080e007d02b4180a8200b858150561401aa038407003e8158a10d35e9e860d7430341b1b8c0d0703a1b1b181a0e432130c8602418101f1f1c1e307426120e0c04304038108200940ff0869af21720482659024120984f09048381d0984e1209072190985c2c120c080f8f8e0f183a130907060218201c0841004a07f286894d082c838e52181702f2c80b80dc06b05f82e03503a06606b06306006a0640e00b20730660c80e405803900ab07707402a81c7ffc12434498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe090a10e9af4f4306ba181a0d8dc6068381d0d8d8c0d072190986430120c080f8f8e0f183a130907060218201c0841004a07f843a6bc85c81209964090482613c24120e0742613848241c86426170b04830203e3e383c60e84c241c1808608070210401281fca1a929a1059071ca4302e05e5901701b80d60bf05c06a0740cc0d60c60c00d40c81c01640e60cc1901c80b007201560ee0e8055038fff82486a498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe090a10e9af4f4306ba181a0d8dc6068381d0d8d8c0d072190986430120c080f8f8e0f183a130907060218201c0841004a07f86a498e6182620c7290c0b81796405c06e03582fc1701a81d03303583183003503207005903983306407202c01c805583b83a01540e3ffe091115c96a5de02d4244026d94000138d0001d4c03e028109c00002887fa00001443fd00000510ff400002887fa8b840208",
        ];
        for fixture in fixtures {
            let timing = codec_timing(&hex_bytes(fixture), VideoCodec::Hevc);
            assert_eq!(timing.frame_rate.as_deref(), Some("24000/1001"));
            assert_eq!(timing.picture_units_are_frames, Some(true));
            assert!(timing.picture_structure_provenance.as_deref().unwrap().contains("field_seq_flag=0"));
            assert!(timing.fixed_cadence);
        }
    }

    #[test]
    fn avc_interlaced_capable_sps_does_not_assume_every_picture_is_a_field() {
        let mut w = BitWriter::default();
        w.write(66, 8); w.write(0, 8); w.write(30, 8);
        w.ue(0); // sps id
        w.ue(0); w.ue(0); w.ue(0); // frame_num and POC syntax
        w.ue(1); w.write(0, 1); // max refs, gaps flag
        w.ue(0); w.ue(0); // picture dimensions
        w.write(0, 1); // frame_mbs_only_flag: interlaced-capable sequence
        w.write(1, 1); // mb_adaptive_frame_field_flag
        w.write(1, 1); // direct_8x8_inference_flag
        w.write(0, 1); // frame_cropping_flag
        w.write(0, 1); // vui_parameters_present_flag
        let mut es = vec![0, 0, 1, 0x67];
        es.extend(ebsp(&w.finish()));
        let timing = codec_timing(&es, VideoCodec::Avc);
        assert_eq!(timing.picture_units_are_frames, None);
        assert!(timing.picture_structure_provenance.as_deref()
            .unwrap().contains("requires_slice_field_pic_flag"));
    }

    #[test]
    fn parses_extracted_avc_disc_sps_as_complete_progressive_frames() {
        let fixture = "0000000167640029ac1b1a501e0089f9701100000303e90000bb80e260000f05300001c9c3a312e3130000782980000e4e1d18970f8e1852c0";
        let timing = codec_timing(&hex_bytes(fixture), VideoCodec::Avc);
        assert_eq!(timing.frame_rate.as_deref(), Some("24000/1001"));
        assert_eq!(timing.picture_units_are_frames, Some(true));
        assert_eq!(timing.picture_structure_provenance.as_deref(), Some("AVC_SPS_frame_mbs_only_flag=1_frame_pictures"));
        assert!(timing.fixed_cadence);
    }

    #[test]
    fn hevc_field_sequence_is_explicitly_classified_as_field_pictures() {
        let mut w = BitWriter::default();
        w.write(0, 1); // aspect ratio
        w.write(0, 1); // overscan
        w.write(0, 1); // video signal
        w.write(0, 1); // chroma location
        w.write(0, 1); // neutral chroma
        w.write(1, 1); // field_seq_flag: field pictures
        w.write(1, 1); // frame_field_info_present_flag
        w.write(0, 1); // default display window
        w.write(0, 1); // vui_timing_info_present_flag
        let mut bits = Bits::from_ebsp(&w.finish());
        let timing = hevc_vui_timing(&mut bits).unwrap();
        assert_eq!(timing.picture_units_are_frames, Some(false));
        assert_eq!(timing.picture_structure_provenance.as_deref(),
            Some("HEVC_SPS_VUI_field_seq_flag=1;frame_field_info_present_flag=1"));
    }

    #[test]
    fn parses_realistic_hevc_sps_profile_tier_level_and_vui() {
        let mut w = BitWriter::default();
        w.write(0, 4); // sps_video_parameter_set_id
        w.write(0, 3); // sps_max_sub_layers_minus1
        w.write(1, 1); // sps_temporal_id_nesting_flag
        w.write(0, 64); w.write(0, 32); // general_profile_tier_level
        w.ue(0); // sps_seq_parameter_set_id
        w.ue(1); // chroma_format_idc: 4:2:0
        w.ue(1920); w.ue(1080); // picture dimensions
        w.write(0, 1); // conformance_window_flag
        w.ue(2); w.ue(2); // bit depths
        w.ue(12); // log2_max_pic_order_cnt_lsb_minus4
        w.write(0, 1); // sps_sub_layer_ordering_info_present_flag
        w.ue(2); w.ue(1); w.ue(0); // buffering, reorder, latency
        w.ue(0); w.ue(3); w.ue(0); w.ue(3); w.ue(0); w.ue(0); // coding/transform block parameters
        w.write(0, 1); // scaling_list_enabled_flag
        w.write(0, 1); // amp_enabled_flag
        w.write(0, 1); // sample_adaptive_offset_enabled_flag
        w.write(0, 1); // pcm_enabled_flag
        w.ue(0); // num_short_term_ref_pic_sets
        w.write(0, 1); // long_term_ref_pics_present_flag
        w.write(0, 1); // sps_temporal_mvp_enabled_flag
        w.write(1, 1); // strong_intra_smoothing_enabled_flag
        w.write(1, 1); // vui_parameters_present_flag
        for _ in 0..8 { w.write(0, 1); } // VUI flags through default display window
        w.write(1, 1); // vui_timing_info_present_flag
        w.write(20_020, 32); w.write(480_000, 32);
        w.write(1, 1); w.ue(0); // POC-proportional, one tick per POC

        let mut es = vec![0, 0, 1, 0x42, 0x01]; // Annex-B HEVC SPS NAL header
        es.extend(ebsp(&w.finish()));
        let timing = codec_timing(&es, VideoCodec::Hevc);
        assert_eq!(timing.frame_rate.as_deref(), Some("24000/1001"));
        assert_eq!(timing.frame_duration_90khz_subticks, Some(5_885_880));
        assert_eq!(timing.provenance.as_deref(), Some("HEVC_SPS_VUI_POC_proportional_timing"));
        assert_eq!(timing.picture_units_are_frames, Some(true));
        assert!(timing.fixed_cadence);
    }

    #[test]
    fn parses_avc_sps_fixed_vui_cadence() {
        let mut w = BitWriter::default();
        w.write(66, 8); w.write(0, 8); w.write(30, 8);
        w.ue(0); // sps id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0); w.ue(0); // POC type and log2_max_pic_order_cnt_lsb_minus4
        w.ue(1); w.write(0, 1); // max refs, gaps flag
        w.ue(0); w.ue(0); // picture dimensions
        w.write(1, 1); w.write(1, 1); w.write(0, 1); w.write(1, 1); // frame-only, direct, crop, VUI
        w.write(0, 1); w.write(0, 1); w.write(0, 1); w.write(0, 1); // VUI aspect/overscan/video/chroma flags
        w.write(1, 1); // timing info present
        w.write(1001, 32); w.write(48000, 32); w.write(1, 1);
        let mut es = vec![0,0,1,0x67];
        es.extend(ebsp(&w.finish()));
        let timing = codec_timing(&es, VideoCodec::Avc);
        assert_eq!(timing.frame_rate.as_deref(), Some("24000/1001"));
        assert_eq!(timing.frame_duration_90khz_subticks, Some(5_885_880));
        assert!(timing.fixed_cadence);
    }

    #[test]
    fn parses_hevc_vui_poc_proportional_timing() {
        let mut w = BitWriter::default();
        w.write(0, 1); // aspect ratio
        w.write(0, 1); // overscan
        w.write(0, 1); // video signal
        w.write(0, 1); // chroma location
        w.write(0, 1); // neutral chroma
        w.write(0, 1); // field sequence
        w.write(0, 1); // frame/field info
        w.write(0, 1); // default display window
        w.write(1, 1); // timing info
        w.write(1001, 32); w.write(48000, 32);
        w.write(1, 1); w.ue(0); // POC-proportional, one tick per POC
        let mut bits = Bits::from_ebsp(&w.finish());
        let timing = hevc_vui_timing(&mut bits).unwrap();
        assert_eq!(timing.frame_rate.as_deref(), Some("48000/1001"));
        assert!(timing.fixed_cadence);
    }


    #[test]
    fn incremental_avc_scanner_handles_start_codes_split_at_every_byte() {
        use crate::video_stream::PesPayloadChunk;
        let bytes = [0,0,1,0x41,0x80, 0,0,0,1,0x41,0x80];
        let mut scanner = StreamingAccessUnitScanner::new(VideoCodec::Avc);
        let mut units = Vec::new();
        for (index, byte) in bytes.iter().enumerate() {
            scanner.push(PesPayloadChunk {
                pes_index: 7,
                elementary_offset: index as u64,
                pts_90khz: Some(900),
                unwrapped_pts_90khz: Some(900),
                bytes: std::slice::from_ref(byte),
            }, &mut |unit| units.push(unit));
        }
        scanner.finish(bytes.len() as u64, &mut |unit| units.push(unit));
        assert_eq!(units.len(), 2);
        assert_eq!((units[0].elementary_start, units[0].elementary_end), (0, 5));
        assert_eq!((units[1].elementary_start, units[1].elementary_end), (5, 11));
        assert!(units[0].is_pes_timestamp_anchor);
        assert!(!units[1].is_pes_timestamp_anchor);
    }

    #[test]
    fn incremental_scanner_attributes_cross_pes_prefix_to_its_first_byte() {
        use crate::video_stream::PesPayloadChunk;
        let mut scanner = StreamingAccessUnitScanner::new(VideoCodec::Hevc);
        let mut units = Vec::new();
        scanner.push(PesPayloadChunk {
            pes_index: 2, elementary_offset: 0, pts_90khz: Some(100),
            unwrapped_pts_90khz: Some(100), bytes: &[0, 0],
        }, &mut |unit| units.push(unit));
        scanner.push(PesPayloadChunk {
            pes_index: 3, elementary_offset: 2, pts_90khz: Some(200),
            unwrapped_pts_90khz: Some(200), bytes: &[1, 0x02, 0x01, 0x80],
        }, &mut |unit| units.push(unit));
        scanner.finish(6, &mut |unit| units.push(unit));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].containing_pes_index, 2);
        assert_eq!(units[0].containing_pes_pts_90khz, Some(100));
        assert!(units[0].is_pes_timestamp_anchor);
    }

    #[test]
    fn counts_mpeg2_picture_start_codes() {
        let es = [0,0,1,0x00,0,0,0,0, 0,0,1,0x00,0,0,0,0];
        assert_eq!(access_units(&es, VideoCodec::Mpeg2).len(), 2);
    }
    #[test]
    fn counts_avc_first_mb_zero_slices_as_picture_starts() {
        let es = [0,0,1,0x41,0xC0, 0,0,1,0x41,0x80];
        assert_eq!(access_units(&es, VideoCodec::Avc).len(), 2);
    }
    #[test]
    fn counts_hevc_first_slice_segment_flag() {
        let es = [0,0,1,0x02,0x01,0x80, 0,0,1,0x02,0x01,0x40];
        assert_eq!(access_units(&es, VideoCodec::Hevc).len(), 1);
    }
    #[test]
    fn parses_mpeg2_23976_sequence_rate() {
        // Sequence header followed by a frame-picture coding extension (picture_structure=3).
        let es = [0,0,1,0xb3,0x12,0x34,0x56,0x71, 0,0,1,0xb5,0x80,0,0x03];
        let timing = codec_timing(&es, VideoCodec::Mpeg2);
        assert_eq!(timing.frame_rate.as_deref(), Some("24000/1001"));
        assert_eq!(timing.frame_duration_90khz_subticks, Some(5_885_880));
    }
}
