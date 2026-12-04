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
    pub packet_size: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum PesEvent<'a> {
    Start {
        index: u64,
        pts_90khz: Option<u64>,
        pts_unwrapped_90khz: Option<i64>,
        elementary_offset: u64,
        source: PesSourcePosition,
    },
    Payload {
        index: u64,
        pts_90khz: Option<u64>,
        pts_unwrapped_90khz: Option<i64>,
        pes_payload_start: u64,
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
    pts_unwrapped: Option<i64>,
    payload_start: Option<u64>,
    elementary_start: u64,
    start_source: PesSourcePosition,
    started: bool,
}

impl CurrentPes {
    fn new(index: u64, prefix: usize, elementary_start: u64, start_source: PesSourcePosition) -> Self {
        Self {
            header: Vec::with_capacity(32),
            header_end: None,
            total_len: None,
            bytes_seen: 0,
            prefix_remaining: prefix,
            index,
            pts: None,
            pts_unwrapped: None,
            payload_start: None,
            elementary_start,
            start_source,
            started: false,
        }
    }
}

pub(crate) fn unwrap_next_pts_33(raw: u64, previous: Option<(u64, i64)>) -> Result<i64> {
    let modulus = crate::timing::PTS_MODULUS;
    ensure!(raw < modulus, "PTS value {raw} exceeds the 33-bit clock");
    let unwrapped = match previous {
        None => raw as i128,
        Some((previous_raw, previous_unwrapped)) => {
            let half = (modulus / 2) as i128;
            let mut delta = raw as i128 - previous_raw as i128;
            if delta > half {
                delta -= modulus as i128;
            } else if delta < -half {
                delta += modulus as i128;
            } else {
                ensure!(delta.abs() != half, "ambiguous half-wrap PTS jump");
            }
            previous_unwrapped as i128 + delta
        }
    };
    i64::try_from(unwrapped).context("unwrapped PTS exceeds signed 64-bit range")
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
        ensure!(pes.prefix_remaining == 0, "configured PES payload prefix exceeds the available PES payload");
        callback(PesEvent::End { index: pes.index, elementary_end })?;
    }
    Ok(())
}

fn feed_pes<'a, F>(
    pes: &mut CurrentPes,
    mut input: &'a [u8],
    source: PesSourcePosition,
    elementary_bytes: &mut u64,
    previous_pts: &mut Option<(u64, i64)>,
    callback: &mut F,
) -> Result<bool>
where
    F: for<'b> FnMut(PesEvent<'b>) -> Result<()>,
{
    let mut consumed_from_packet = 0usize;
    while !input.is_empty() && !pes.started {
        let target = pes.header_end.unwrap_or(9);
        let needed = target.saturating_sub(pes.header.len());
        let take = needed.min(input.len());
        pes.header.extend_from_slice(&input[..take]);
        pes.bytes_seen = pes.bytes_seen.checked_add(take).context("PES byte count overflow")?;
        consumed_from_packet = consumed_from_packet.checked_add(take)
            .context("PES packet payload offset overflow")?;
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
            pes.pts_unwrapped = if let Some(raw) = pes.pts {
                let unwrapped = unwrap_next_pts_33(raw, *previous_pts)?;
                *previous_pts = Some((raw, unwrapped));
                Some(unwrapped)
            } else {
                None
            };
            callback(PesEvent::Start {
                index: pes.index,
                pts_90khz: pes.pts,
                pts_unwrapped_90khz: pes.pts_unwrapped,
                elementary_offset: pes.elementary_start,
                source: pes.start_source,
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
        let pes_payload_start = *pes.payload_start.get_or_insert(start);
        let payload_source = PesSourcePosition {
            packet_index: source.packet_index,
            packet_byte_offset: source.packet_byte_offset,
            payload_offset_in_packet: source.payload_offset_in_packet
                .checked_add(consumed_from_packet)
                .and_then(|offset| offset.checked_add(skip))
                .context("PES elementary payload source offset overflow")?,
            packet_size: source.packet_size,
        };
        callback(PesEvent::Payload {
            index: pes.index,
            pts_90khz: pes.pts,
            pts_unwrapped_90khz: pes.pts_unwrapped,
            pes_payload_start,
            elementary_offset: start,
            bytes: payload,
            source: payload_source,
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
    reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    callback: F,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    demux_pid_with_events_at_boundaries(reader, pid, pes_payload_prefix, &[], callback)
}

/// Variant used by playlist readers to reset transport continuity accounting at
/// logical PlayItem changes without finalising an in-flight PES or codec frame.
pub fn demux_pid_with_events_at_boundaries<R, F>(
    reader: R,
    pid: u16,
    pes_payload_prefix: usize,
    play_item_boundary_offsets: &[u64],
    callback: F,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    demux_pid_with_events_for_playlist(reader, &[(0, pid)], pes_payload_prefix, play_item_boundary_offsets, callback)
}

/// Demultiplex a playlist whose selected audio PID may change at PlayItem
/// boundaries. PES and codec state remain continuous while packet routing and
/// continuity-counter accounting switch to the PID selected for each source range.
/// Schedule entries contain a logical source byte offset and its selected PID.
pub fn demux_pid_with_events_for_playlist<R, F>(
    reader: R,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    play_item_boundary_offsets: &[u64],
    callback: F,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    demux_pid_with_events_for_playlist_and_transport_observer(
        reader, pid_schedule, pes_payload_prefix, play_item_boundary_offsets, callback, |_, _| Ok(()),
    )
}

/// Variant that also exposes each raw 188-byte TS or 192-byte M2TS packet
/// during the same source traversal. The packet callback runs before PID filtering.
pub fn demux_pid_with_events_for_playlist_and_transport_observer<R, F, T>(
    reader: R,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    play_item_boundary_offsets: &[u64],
    callback: F,
    on_transport_packet: T,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    T: FnMut(u64, &[u8]) -> Result<()>,
{
    demux_pid_with_events_with_schedule_and_transport_observer(
        reader, pid_schedule, pes_payload_prefix, play_item_boundary_offsets, callback, on_transport_packet,
    )
}

fn demux_pid_with_events_with_schedule<R, F>(
    reader: R,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    play_item_boundary_offsets: &[u64],
    callback: F,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
{
    demux_pid_with_events_with_schedule_and_transport_observer(
        reader, pid_schedule, pes_payload_prefix, play_item_boundary_offsets, callback, |_, _| Ok(()),
    )
}

fn demux_pid_with_events_with_schedule_and_transport_observer<R, F, T>(
    mut reader: R,
    pid_schedule: &[(u64, u16)],
    pes_payload_prefix: usize,
    play_item_boundary_offsets: &[u64],
    mut callback: F,
    mut on_transport_packet: T,
) -> Result<DemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesEvent<'a>) -> Result<()>,
    T: FnMut(u64, &[u8]) -> Result<()>,
{
    ensure!(!pid_schedule.is_empty(), "playlist PID schedule is empty");
    ensure!(pid_schedule[0].0 == 0, "playlist PID schedule must start at logical offset zero");
    ensure!(pid_schedule.iter().all(|(_, pid)| *pid <= 0x1fff), "playlist PID schedule contains a PID outside the TS range");
    ensure!(pid_schedule.windows(2).all(|pair| pair[0].0 < pair[1].0), "playlist PID schedule offsets must be strictly increasing");
    let pid = pid_schedule[0].1;
    let mut first = [0u8; 5];
    reader.read_exact(&mut first).context("reading initial transport packet bytes")?;
    let packet_size = if first[4] == 0x47 { 192 } else if first[0] == 0x47 { 188 }
        else { bail!("input is not aligned to 188-byte TS or 192-byte M2TS packets") };
    let sync_offset = if packet_size == 192 { 4 } else { 0 };
    ensure!(pid_schedule.iter().all(|(offset, _)| *offset % packet_size as u64 == 0),
        "playlist PID schedule offsets must align to transport packet boundaries");
    let mut packet = vec![0u8; packet_size];
    packet[..5].copy_from_slice(&first);
    reader.read_exact(&mut packet[5..]).context("reading first transport packet")?;

    let mut report = DemuxReport {
        pid, packet_size, source_segment_boundaries: Vec::new(), pes_packets: 0,
        elementary_bytes: 0, continuity_errors: 0, transport_errors: 0, demux_error: None,
        leading_unanchored_bytes: 0, leading_unanchored_packets: 0,
        leading_unanchored_elementary_start: None, leading_unanchored_elementary_end: None,
        leading_unanchored_packet_details: Vec::new(), leading_unanchored_packet_details_omitted: 0,
        continuation_unanchored_bytes: 0, continuation_unanchored_packets: 0,
        pts_90khz: Vec::new(), unwrapped_pts_90khz: Vec::new(),
        pes_segments: Vec::new(), pes_segments_omitted: 0, pts_values_omitted: 0,
    };
    let mut current: Option<CurrentPes> = None;
    let mut next_pes_index = 0u64;
    let mut reported_pes_index: Option<u64> = None;
    let mut previous_pts: Option<(u64, i64)> = None;
    let mut seen_pusi = false;
    let mut last_cc = None;
    let mut packet_index = 0u64;
    let mut next_play_item_boundary = 0usize;
    let mut schedule_index = 0usize;
    let mut active_pid = pid;
    ensure!(play_item_boundary_offsets.windows(2).all(|pair| pair[0] < pair[1]),
        "PlayItem boundary offsets must be strictly increasing");

    loop {
        let packet_start = packet_index.checked_mul(packet_size as u64)
            .context("transport packet logical offset overflow")?;
        let previous_packet_start = packet_start.saturating_sub(packet_size as u64);
        while pid_schedule.get(schedule_index + 1).is_some_and(|(offset, _)| *offset <= packet_start) {
            schedule_index += 1;
            let next_pid = pid_schedule[schedule_index].1;
            if next_pid != active_pid {
                active_pid = next_pid;
                last_cc = None;
            }
            // PTS is clip-local even when the selected PID happens to remain
            // numerically identical across the PlayItem transition.
            previous_pts = None;
        }
        while let Some(boundary) = play_item_boundary_offsets.get(next_play_item_boundary) {
            if *boundary > packet_start {
                break;
            }
            if *boundary > previous_packet_start {
                // Reset transport continuity and per-PlayItem PUSI-prefix
                // accounting, but keep any in-flight PES and codec state alive.
                // A PUSI=0 payload after a prior PlayItem's PES end is therefore
                // reported as this item's leading unanchored prefix.
                last_cc = None;
                seen_pusi = false;
            }
            next_play_item_boundary += 1;
        }
        on_transport_packet(packet_start, &packet)?;
        let ts = &packet[sync_offset..sync_offset + 188];
        ensure!(ts[0] == 0x47, "TS sync byte missing at packet {packet_index}");
        let tei = ts[1] & 0x80 != 0;
        let pusi = ts[1] & 0x40 != 0;
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;

        if packet_pid == active_pid {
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
                    packet_size,
                };

                if pusi {
                    finish_pes(&mut current, report.elementary_bytes, &mut callback)?;
                    if let Some(previous) = report.pes_segments.last_mut() {
                        previous.elementary_end = report.elementary_bytes;
                    }
                    seen_pusi = true;
                    current = Some(CurrentPes::new(next_pes_index, pes_payload_prefix, report.elementary_bytes, source));
                    next_pes_index = next_pes_index.checked_add(1).context("PES index overflow")?;
                }

                if let Some(pes) = current.as_mut() {
                    let completed = feed_pes(
                        pes, payload, source, &mut report.elementary_bytes,
                        &mut previous_pts, &mut callback,
                    )?;
                    if pes.started && reported_pes_index != Some(pes.index) {
                        report.record_pes_segment(PesSegment {
                            elementary_start: pes.elementary_start, elementary_end: report.elementary_bytes,
                            pts_90khz: pes.pts, unwrapped_pts_90khz: pes.pts_unwrapped,
                        });
                        report.pes_packets += 1;
                        reported_pes_index = Some(pes.index);
                        if let Some(pts) = pes.pts {
                            report.record_pts(
                                pts,
                                Some(pes.pts_unwrapped.context("PES PTS has no unwrapped value")?),
                            );
                        }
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
                        report.record_leading_unanchored_packet(crate::LeadingUnanchoredPacket {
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
    ensure!(report.pes_packets > 0 || report.leading_unanchored_bytes > 0,
        "no PES packets or leading elementary payload found for PID 0x{pid:04x}");
    Ok(report)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn packet(pid: u16, cc: u8, pusi: bool, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = (((pid >> 8) as u8) & 0x1f) | if pusi { 0x40 } else { 0 };
        packet[2] = pid as u8;
        if payload.len() == 184 {
            packet[3] = 0x10 | (cc & 0x0f);
            packet[4..].copy_from_slice(payload);
        } else {
            packet[3] = 0x30 | (cc & 0x0f);
            let adaptation_len = 183 - payload.len();
            packet[4] = adaptation_len as u8;
            if adaptation_len > 0 { packet[5] = 0; }
            let start = 5 + adaptation_len;
            packet[start..start + payload.len()].copy_from_slice(payload);
        }
        packet
    }

    #[test]
    fn playlist_transport_observer_sees_every_packet_with_logical_offsets() {
        let audio_pid = 0x1100;
        let video_pid = 0x1011;
        let audio_pes = [0, 0, 1, 0xbd, 0, 7, 0x80, 0, 0, 0xf8, 0x72, 0x6f, 0xba];
        let video_pes = [0, 0, 1, 0xe0, 0, 7, 0x80, 0, 0, 0, 0, 1, 0x65];
        let mut transport = packet(audio_pid, 0, true, &audio_pes);
        transport.extend_from_slice(&packet(video_pid, 0, true, &video_pes));
        transport.extend_from_slice(&packet(audio_pid, 1, true, &audio_pes));

        let mut observed = Vec::new();
        let report = demux_pid_with_events_for_playlist_and_transport_observer(
            Cursor::new(transport),
            &[(0, audio_pid)],
            0,
            &[],
            |_| Ok(()),
            |offset, raw| {
                let sync_offset = if raw.len() == 192 { 4 } else { 0 };
                let ts = &raw[sync_offset..sync_offset + 188];
                let pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
                observed.push((offset, pid, raw.len()));
                Ok(())
            },
        ).unwrap();

        assert_eq!(report.pes_packets, 2);
        assert_eq!(observed, vec![
            (0, audio_pid, 188),
            (188, video_pid, 188),
            (376, audio_pid, 188),
        ]);
    }

    #[test]
    fn playitem_transition_resets_transport_cc_but_preserves_inflight_pes() {
        let pid = 0x1100;
        // An unbounded PES starts in the outgoing PlayItem and receives its
        // remaining elementary payload from the incoming PlayItem.
        let first_payload = [0x11, 0x22, 0x33];
        let second_payload = [0x44, 0x55, 0x66, 0x77];
        let mut pes = vec![0, 0, 1, 0xbd, 0, 0, 0x80, 0, 0];
        pes.extend_from_slice(&first_payload);
        let mut transport_stream = packet(pid, 5, true, &pes);
        transport_stream.extend_from_slice(&packet(pid, 0, false, &second_payload));

        let mut elementary = Vec::new();
        let report = demux_pid_with_events_at_boundaries(
            Cursor::new(transport_stream), pid, 0, &[188], |event| {
                if let PesEvent::Payload { bytes, .. } = event {
                    elementary.extend_from_slice(bytes);
                }
                Ok(())
            },
        ).unwrap();

        assert_eq!(elementary, [first_payload.as_slice(), second_payload.as_slice()].concat());
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.continuity_errors, 0);
        assert_eq!(report.elementary_bytes, elementary.len() as u64);
    }

    #[test]
    fn playlist_pid_switch_keeps_inflight_pes_and_resets_continuity_counter() {
        let first_pid = 0x1100;
        let second_pid = 0x1101;
        let first_payload = [0x11, 0x22, 0x33];
        let second_payload = [0x44, 0x55, 0x66, 0x77];
        let mut pes = vec![0, 0, 1, 0xbd, 0, 0, 0x80, 0, 0];
        pes.extend_from_slice(&first_payload);
        let mut ts = packet(first_pid, 7, true, &pes);
        ts.extend_from_slice(&packet(second_pid, 0, false, &second_payload));

        let mut elementary = Vec::new();
        let report = demux_pid_with_events_for_playlist(
            Cursor::new(ts),
            &[(0, first_pid), (188, second_pid)],
            0,
            &[188],
            |event| {
                if let PesEvent::Payload { bytes, .. } = event {
                    elementary.extend_from_slice(bytes);
                }
                Ok(())
            },
        ).unwrap();

        assert_eq!(elementary, [first_payload.as_slice(), second_payload.as_slice()].concat());
        assert_eq!(report.pid, first_pid);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.continuity_errors, 0);
        assert_eq!(report.elementary_bytes, elementary.len() as u64);
    }

    #[test]
    fn playlist_pid_switch_restarts_clip_local_pts_unwrap() {
        let first_pid = 0x1100;
        let second_pid = 0x1101;
        let first = packet(first_pid, 0, true, &pes_with_pts(1_000, b"first"));
        let second = packet(second_pid, 0, true, &pes_with_pts(100, b"second"));
        let mut ts = first;
        ts.extend_from_slice(&second);

        let report = demux_pid_with_events_for_playlist(
            Cursor::new(ts),
            &[(0, first_pid), (188, second_pid)],
            0,
            &[188],
            |_| Ok(()),
        ).unwrap();

        assert_eq!(report.pts_90khz, vec![1_000, 100]);
        assert_eq!(report.unwrapped_pts_90khz, vec![1_000, 100]);
        assert_eq!(report.pes_segments[0].unwrapped_pts_90khz, Some(1_000));
        assert_eq!(report.pes_segments[1].unwrapped_pts_90khz, Some(100));
    }

    #[test]
    fn demux_report_retains_only_first_and_last_pes_metadata_samples() {
        let pid = 0x1104;
        let mut transport = Vec::new();
        let modulus = crate::timing::PTS_MODULUS;
        for index in 0..20u64 {
            let pts = (modulus - 10 + index) % modulus;
            let pes = pes_with_pts(pts, &[index as u8]);
            transport.extend_from_slice(&packet(pid, (index as u8) & 0x0f, true, &pes));
        }

        let report = demux_pid_with_events(Cursor::new(transport), pid, 0, |_| Ok(())).unwrap();

        assert_eq!(report.pes_packets, 20);
        assert_eq!(report.pes_segments.len(), 4);
        assert_eq!(report.pes_segments_omitted, 16);
        assert_eq!(report.pts_90khz, vec![modulus - 10, modulus - 9, 8, 9]);
        assert_eq!(report.unwrapped_pts_90khz, vec![
            (modulus - 10) as i64, (modulus - 9) as i64,
            modulus as i64 + 8, modulus as i64 + 9,
        ]);
        assert_eq!(report.pts_values_omitted, 16);
        assert_eq!(report.pes_segments[0].elementary_start, 0);
        assert_eq!(report.pes_segments[1].elementary_start, 1);
        assert_eq!(report.pes_segments[2].elementary_start, 18);
        assert_eq!(report.pes_segments[3].elementary_start, 19);
    }

    #[test]
    fn leading_unanchored_packet_evidence_is_bounded_but_totals_remain_exact() {
        let pid = 0x1105;
        let mut transport = Vec::new();
        let mut boundaries = Vec::new();
        for index in 0..20u64 {
            if index > 0 { boundaries.push(index * 188); }
            transport.extend_from_slice(&packet(pid, (index as u8) & 0x0f, false, &[index as u8]));
        }

        let report = demux_pid_with_events_for_playlist(
            Cursor::new(transport), &[(0, pid)], 0, &boundaries, |_| Ok(()),
        ).unwrap();

        assert_eq!(report.leading_unanchored_packets, 20);
        assert_eq!(report.leading_unanchored_bytes, 20);
        assert_eq!(report.leading_unanchored_packet_details.len(), 4);
        assert_eq!(report.leading_unanchored_packet_details_omitted, 16);
        assert_eq!(report.leading_unanchored_packet_details[0].source_packet_index, 0);
        assert_eq!(report.leading_unanchored_packet_details[1].source_packet_index, 1);
        assert_eq!(report.leading_unanchored_packet_details[2].source_packet_index, 18);
        assert_eq!(report.leading_unanchored_packet_details[3].source_packet_index, 19);
    }

    #[test]
    fn emits_pes_start_payload_and_end_without_buffering_complete_pes() {
        let pid = 0x1100;
        let elementary = (0..80).map(|value| value as u8).collect::<Vec<_>>();
        let mut pes = vec![0, 0, 1, 0xbd, 0, (3 + elementary.len()) as u8, 0x80, 0, 0];
        pes.extend_from_slice(&elementary);
        let first = 5;
        let second = 15;
        let mut ts = packet(pid, 0, true, &pes[..first]);
        ts.extend_from_slice(&packet(pid, 1, false, &pes[first..second]));
        ts.extend_from_slice(&packet(pid, 2, false, &pes[second..]));

        let mut starts = Vec::new();
        let mut payloads = Vec::new();
        let mut ends = Vec::new();
        let report = demux_pid_with_events(Cursor::new(ts), pid, 0, |event| {
            match event {
                PesEvent::Start { index, elementary_offset, source, .. } => {
                    starts.push((index, elementary_offset, source.packet_index));
                }
                PesEvent::Payload { index, elementary_offset, bytes, source, .. } => {
                    payloads.push((index, elementary_offset, source.packet_index, source.payload_offset_in_packet, source.packet_size, bytes.to_vec()));
                }
                PesEvent::End { index, elementary_end } => ends.push((index, elementary_end)),
                PesEvent::UnanchoredPayload { .. } => panic!("unexpected unanchored payload"),
            }
            Ok(())
        }).unwrap();

        assert_eq!(starts, vec![(0, 0, 0)]);
        assert_eq!(payloads.iter().map(|entry| entry.5.as_slice()).flatten().copied().collect::<Vec<_>>(), elementary);
        assert_eq!(payloads[0].2, 1);
        assert_eq!(payloads[1].2, 2);
        // Packet 1 contributes four remaining PES-header bytes before its
        // elementary payload; the third packet starts payload at its TS
        // payload offset without any PES-header adjustment.
        assert_eq!(payloads[0].3, 182);
        assert_eq!(payloads[1].3, 114);
        assert_eq!(payloads[0].4, 188);
        assert_eq!(ends, vec![(0, elementary.len() as u64)]);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.elementary_bytes, elementary.len() as u64);
        assert_eq!(report.pes_segments.len(), 1);
        assert_eq!(report.pes_segments[0].elementary_end, elementary.len() as u64);
    }

    #[test]
    fn leading_unanchored_payload_is_accounted_per_play_item() {
        let pid = 0x1100;
        let elementary = [0x11, 0x22, 0x33, 0x44];
        let mut pes = vec![0, 0, 1, 0xbd, 0, 7, 0x80, 0, 0];
        pes.extend_from_slice(&elementary);
        let mut transport = packet(pid, 0, true, &pes);
        transport.extend_from_slice(&packet(pid, 1, false, &[0xaa, 0xbb, 0xcc]));

        let mut unanchored = Vec::new();
        demux_pid_with_events_for_playlist(
            Cursor::new(transport),
            &[(0, pid)],
            0,
            &[188],
            |event| {
                if let PesEvent::UnanchoredPayload { leading, bytes, .. } = event {
                    unanchored.push((leading, bytes.len()));
                }
                Ok(())
            },
        ).unwrap();

        assert_eq!(unanchored, vec![(true, 3)],
            "PUSI=0 payload after the preceding PlayItem PES has ended is a leading prefix for the new item");
    }

    fn encode_pts(pts: u64) -> [u8; 5] {
        [
            ((((pts >> 30) & 0x07) << 1) as u8) | 1,
            (pts >> 22) as u8,
            ((((pts >> 15) & 0x7f) << 1) as u8) | 1,
            (pts >> 7) as u8,
            (((pts & 0x7f) << 1) as u8) | 1,
        ]
    }

    fn pes_with_pts(pts: u64, elementary: &[u8]) -> Vec<u8> {
        let declared = 8 + elementary.len();
        let mut pes = vec![
            0, 0, 1, 0xbd,
            (declared >> 8) as u8, declared as u8,
            0x80, 0x80, 5,
        ];
        pes.extend_from_slice(&encode_pts(pts));
        pes.extend_from_slice(elementary);
        pes
    }

    #[test]
    fn emits_unwrapped_pts_and_exact_pes_payload_anchor_live() {
        let pid = 0x1103;
        let first_pts = crate::timing::PTS_MODULUS - 10;
        let second_pts = 5;
        let mut ts = packet(pid, 0, true, &pes_with_pts(first_pts, b"abc"));
        ts.extend_from_slice(&packet(pid, 1, true, &pes_with_pts(second_pts, b"def")));

        let mut starts = Vec::new();
        let mut payloads = Vec::new();
        let report = demux_pid_with_events(Cursor::new(ts), pid, 0, |event| {
            match event {
                PesEvent::Start { index, pts_90khz, pts_unwrapped_90khz, .. } =>
                    starts.push((index, pts_90khz, pts_unwrapped_90khz)),
                PesEvent::Payload {
                    index, pts_unwrapped_90khz, pes_payload_start,
                    elementary_offset, bytes, source, ..
                } => payloads.push((
                    index, pts_unwrapped_90khz, pes_payload_start, elementary_offset,
                    source.payload_offset_in_packet, bytes.to_vec(),
                )),
                _ => {}
            }
            Ok(())
        }).unwrap();

        let expected_second = crate::timing::PTS_MODULUS as i64 + second_pts as i64;
        assert_eq!(starts, vec![
            (0, Some(first_pts), Some(first_pts as i64)),
            (1, Some(second_pts), Some(expected_second)),
        ]);
        assert_eq!(payloads[0].1, Some(first_pts as i64));
        assert_eq!(payloads[0].2, 0);
        assert_eq!(payloads[0].3, 0);
        assert_eq!(payloads[0].4, 185);
        assert_eq!(payloads[1].1, Some(expected_second));
        assert_eq!(payloads[1].2, 3);
        assert_eq!(payloads[1].3, 3);
        assert_eq!(report.unwrapped_pts_90khz, vec![first_pts as i64, expected_second]);
    }

    #[test]
    fn declared_pes_length_excludes_transport_stuffing() {
        let pid = 0x1101;
        let elementary = b"payload";
        let mut pes = vec![0, 0, 1, 0xbd, 0, (3 + elementary.len()) as u8, 0x80, 0, 0];
        pes.extend_from_slice(elementary);
        pes.extend_from_slice(b"STUFFING");
        let ts = packet(pid, 0, true, &pes);
        let mut output = Vec::new();
        let report = demux_pid_with_events(Cursor::new(ts), pid, 0, |event| {
            if let PesEvent::Payload { bytes, .. } = event { output.extend_from_slice(bytes); }
            Ok(())
        }).unwrap();
        assert_eq!(output, elementary);
        assert_eq!(report.elementary_bytes, elementary.len() as u64);
    }

    #[test]
    fn incomplete_pes_header_is_not_reported_as_elementary_payload() {
        let pid = 0x1102;
        let ts = packet(pid, 0, true, &[0, 0, 1, 0xbd, 0]);
        let result = demux_pid_with_events(Cursor::new(ts), pid, 0, |_| Ok(()));
        assert!(result.is_err());
    }
}
