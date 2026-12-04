//! Event-driven, bounded-memory PES demultiplexing.
//!
//! Unlike the legacy writer demuxer, this path does not buffer a complete PES.
//! It buffers only the PES header, then emits timestamped elementary payload
//! slices as soon as they are available from each transport packet.

use anyhow::{bail, ensure, Context, Result};
use std::io::{Read, ErrorKind};

use crate::{DemuxReport, PesSegment};

#[derive(Debug, Clone, Copy)]
pub struct PesSourcePosition {
    pub packet_index: u64,
    pub packet_byte_offset: u64,
    pub payload_offset_in_packet: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum PesEvent<'a> {
    Start {
        index: u64,
        pts_90khz: Option<u64>,
        elementary_offset: u64,
        source: PesSourcePosition,
    },
    Payload {
        index: u64,
        elementary_offset: u64,
        bytes: &'a [u8],
        source: PesSourcePosition,
    },
    End {
        index: u64,
        elementary_end: u64,
    },
    UnanchoredPayload {
        elementary_offset: u64,
        bytes: &'a [u8],
        source: PesSourcePosition,
        leading: bool,
    },
}

struct CurrentPes {
    header: Vec<u8>,
    header_end: Option<usize>,
    total_len: Option<usize>,
    bytes_seen: usize,
    prefix_remaining: usize,
    index: u64,
    pts: Option<u64>,
    elementary_start: u64,
    started: bool,
}

impl CurrentPes {
    fn new(index: u64, prefix: usize, elementary_start: u64) -> Self {
        Self {
            header: Vec::with_capacity(32),
            header_end: None,
            total_len: None,
            bytes_seen: 0,
            prefix_remaining: prefix,
            index,
            pts: None,
            elementary_start,
            started: false,
        }
    }
}

fn parse_pts(header: &[u8]) -> Result<Option<u64>> {
    ensure!(header.len() >= 9, "truncated PES fixed header");
    let flags = (header[7] >> 6) & 0x03;
    if flags != 2 && flags != 3 {
        return Ok(None);
    }
    ensure!(header[8] >= 5 && header.len() >= 14, "truncated PES PTS field");
    let p = &header[9..14];
    Ok(Some(
        (((p[0] as u64 >> 1) & 7) << 30)
        | ((p[1] as u64) << 22)
        | (((p[2] as u64 >> 1) & 0x7f) << 15)
        | ((p[3] as u64) << 7)
        | ((p[4] as u64 >> 1) & 0x7f)
    ))
}

fn finish_pes<F>(current: &mut Option<CurrentPes>, elementary_end: u64, callback: &mut F) -> Result<()>
where
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    if let Some(pes) = current.take() {
        ensure!(pes.started, "PES ended before its complete header was available");
        callback(PesEvent::End { index: pes.index, elementary_end })?;
    }
    Ok(())
}

fn feed_pes<'a, F>(
    pes: &mut CurrentPes,
    mut input: &'a [u8],
    source: PesSourcePosition,
    elementary_bytes: &mut u64,
    callback: &mut F,
) -> Result<bool>
where
    F: for<'b> FnMut(PesEvent<'b>) -> Result<()>,
{
    while !input.is_empty() && !pes.started {
        let target = pes.header_end.unwrap_or(9);
        let needed = target.saturating_sub(pes.header.len());
        let take = needed.min(input.len());
        pes.header.extend_from_slice(&input[..take]);
        pes.bytes_seen = pes.bytes_seen.checked_add(take).context("PES byte count overflow")?;
        input = &input[take..];

        if pes.header.len() >= 9 && pes.header_end.is_none() {
            ensure!(pes.header[..3] == [0, 0, 1], "invalid PES start code");
            let header_end = 9usize.checked_add(pes.header[8] as usize)
                .context("PES header length overflow")?;
            let declared = u16::from_be_bytes([pes.header[4], pes.header[5]]) as usize;
            let total_len = (declared != 0).then_some(6usize.checked_add(declared)
                .context("PES declared length overflow")?);
            if let Some(total) = total_len {
                ensure!(header_end <= total, "PES packet length shorter than its header");
            }
            pes.header_end = Some(header_end);
            pes.total_len = total_len;
        }
        if pes.header_end.is_some_and(|end| pes.header.len() >= end) {
            pes.pts = parse_pts(&pes.header)?;
            callback(PesEvent::Start {
                index: pes.index,
                pts_90khz: pes.pts,
                elementary_offset: pes.elementary_start,
                source,
            })?;
            pes.started = true;
        } else if input.is_empty() {
            return Ok(false);
        }
    }

    if !pes.started {
        return Ok(false);
    }

    let declared_remaining = pes.total_len.map(|total| total.saturating_sub(pes.bytes_seen));
    let accepted = declared_remaining.map_or(input.len(), |remaining| remaining.min(input.len()));
    let mut payload = &input[..accepted];
    pes.bytes_seen = pes.bytes_seen.checked_add(accepted).context("PES byte count overflow")?;

    let skip = pes.prefix_remaining.min(payload.len());
    pes.prefix_remaining -= skip;
    payload = &payload[skip..];

    if !payload.is_empty() {
        let start = *elementary_bytes;
        callback(PesEvent::Payload {
            index: pes.index,
            elementary_offset: start,
            bytes: payload,
            source,
        })?;
        *elementary_bytes = elementary_bytes.checked_add(payload.len() as u64)
            .context("elementary-stream byte count overflow")?;
    }

    Ok(pes.total_len.is_some_and(|total| pes.bytes_seen >= total))
}

/// Demultiplex one PID and synchronously deliver PES lifecycle and payload
/// events. Payload callbacks run while the source packet is being consumed;
/// no complete PES or elementary-stream spool is required.
pub fn demux_pid_with_events<R, F>(
    mut reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    mut callback: F,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    ensure!(pid <= 0x1fff, "PID must be in 0..=0x1fff");
    let mut first = [0u8; 5];
    reader.read_exact(&mut first).context("reading initial transport packet bytes")?;
    let packet_size = if first[4] == 0x47 { 192 } else if first[0] == 0x47 { 188 }
        else { bail!("input is not aligned to 188-byte TS or 192-byte M2TS packets") };
    let sync_offset = if packet_size == 192 { 4 } else { 0 };
    let mut packet = vec![0u8; packet_size];
    packet[..5].copy_from_slice(&first);
    reader.read_exact(&mut packet[5..]).context("reading first transport packet")?;

    let mut report = DemuxReport {
        pid, packet_size, source_segment_boundaries: Vec::new(), pes_packets: 0,
        elementary_bytes: 0, continuity_errors: 0, transport_errors: 0, demux_error: None,
        leading_unanchored_bytes: 0, leading_unanchored_packets: 0,
        leading_unanchored_elementary_start: None, leading_unanchored_elementary_end: None,
        leading_unanchored_packet_details: Vec::new(), continuation_unanchored_bytes: 0,
        continuation_unanchored_packets: 0, pts_90khz: Vec::new(), unwrapped_pts_90khz: Vec::new(),
        pes_segments: Vec::new(),
    };
    let mut current: Option<CurrentPes> = None;
    let mut next_pes_index = 0u64;
    let mut seen_pusi = false;
    let mut last_cc = None;
    let mut packet_index = 0u64;

    loop {
        let ts = &packet[sync_offset..sync_offset + 188];
        ensure!(ts[0] == 0x47, "TS sync byte missing at packet {packet_index}");
        let tei = ts[1] & 0x80 != 0;
        let pusi = ts[1] & 0x40 != 0;
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;

        if packet_pid == pid {
            if tei { report.transport_errors += 1; }
            let adaptation_control = (ts[3] >> 4) & 0x03;
            ensure!(adaptation_control != 0, "reserved adaptation_control on PID 0x{pid:04x}");
            let cc = ts[3] & 0x0f;
            let has_payload = adaptation_control & 1 != 0;
            let mut payload_pos = 4usize;
            if adaptation_control & 2 != 0 {
                payload_pos = 5usize.checked_add(ts[4] as usize).context("adaptation field overflow")?;
                ensure!(payload_pos <= 188, "adaptation field exceeds TS packet");
            }
            if has_payload && payload_pos < 188 {
                if let Some(previous) = last_cc {
                    if cc != (previous + 1) & 0x0f { report.continuity_errors += 1; }
                }
                last_cc = Some(cc);
                let payload = &ts[payload_pos..];
                let source = PesSourcePosition {
                    packet_index,
                    packet_byte_offset: packet_index.checked_mul(packet_size as u64)
                        .context("source packet byte offset overflow")?,
                    payload_offset_in_packet: sync_offset + payload_pos,
                };

                if pusi {
                    finish_pes(&mut current, report.elementary_bytes, &mut callback)?;
                    if let Some(previous) = report.pes_segments.last_mut() {
                        previous.elementary_end = report.elementary_bytes;
                    }
                    seen_pusi = true;
                    current = Some(CurrentPes::new(next_pes_index, pes_payload_prefix, report.elementary_bytes));
                    next_pes_index = next_pes_index.checked_add(1).context("PES index overflow")?;
                }

                if let Some(pes) = current.as_mut() {
                    let completed = feed_pes(pes, payload, source, &mut report.elementary_bytes, &mut callback)?;
                    if pes.started && report.pes_segments.last().is_none_or(|segment: &PesSegment| segment.elementary_start != pes.elementary_start) {
                        report.pes_segments.push(PesSegment {
                            elementary_start: pes.elementary_start, elementary_end: report.elementary_bytes,
                            pts_90khz: pes.pts, unwrapped_pts_90khz: None,
                        });
                        report.pes_packets += 1;
                        if let Some(pts) = pes.pts { report.pts_90khz.push(pts); }
                    } else if pes.started {
                        if let Some(segment) = report.pes_segments.last_mut() {
                            segment.elementary_end = report.elementary_bytes;
                        }
                    }
                    if completed {
                        finish_pes(&mut current, report.elementary_bytes, &mut callback)?;
                        if let Some(segment) = report.pes_segments.last_mut() {
                            segment.elementary_end = report.elementary_bytes;
                        }
                    }
                } else {
                    let start = report.elementary_bytes;
                    callback(PesEvent::UnanchoredPayload {
                        elementary_offset: start, bytes: payload, source, leading: !seen_pusi,
                    })?;
                    report.elementary_bytes = report.elementary_bytes
                        .checked_add(payload.len() as u64).context("elementary-stream byte count overflow")?;
                    if !seen_pusi {
                        if report.leading_unanchored_elementary_start.is_none() {
                            report.leading_unanchored_elementary_start = Some(start);
                        }
                        report.leading_unanchored_bytes += payload.len();
                        report.leading_unanchored_packets += 1;
                        report.leading_unanchored_elementary_end = Some(report.elementary_bytes);
                        report.leading_unanchored_packet_details.push(crate::LeadingUnanchoredPacket {
                            source_packet_index: packet_index,
                            source_packet_byte_offset: source.packet_byte_offset,
                            payload_offset_in_packet: source.payload_offset_in_packet,
                            payload_length: payload.len(),
                            elementary_start: start,
                            elementary_end: report.elementary_bytes,
                        });
                    } else {
                        report.continuation_unanchored_bytes += payload.len();
                        report.continuation_unanchored_packets += 1;
                    }
                }
            }
        }

        let mut next = [0u8; 1];
        let count = loop {
            match reader.read(&mut next) {
                Ok(count) => break count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("reading transport stream"),
            }
        };
        if count == 0 { break; }
        packet[0] = next[0];
        reader.read_exact(&mut packet[1..]).context("reading transport packet after initial packet")?;
        packet_index = packet_index.checked_add(1).context("transport packet index overflow")?;
    }

    finish_pes(&mut current, report.elementary_bytes, &mut callback)?;
    if let Some(segment) = report.pes_segments.last_mut() {
        segment.elementary_end = report.elementary_bytes;
    }
    report.unwrapped_pts_90khz = crate::timing::unwrap_pts_33(&report.pts_90khz)?;
    let mut index = 0usize;
    for segment in &mut report.pes_segments {
        if segment.pts_90khz.is_some() {
            segment.unwrapped_pts_90khz = report.unwrapped_pts_90khz.get(index).copied();
            index += 1;
        }
    }
    ensure!(report.pes_packets > 0 || report.leading_unanchored_bytes > 0,
        "no PES packets or leading elementary payload found for PID 0x{pid:04x}");
    Ok(report)
}
