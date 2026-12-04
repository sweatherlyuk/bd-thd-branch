//! Bounded-memory MPEG-TS/M2TS demultiplexing for video diagnostics.
//!
//! Unlike `demux_pid`, this reader never assembles a complete PES packet or
//! elementary stream. It retains only the (at most 264-byte) PES header and
//! forwards elementary payload slices to the caller as transport packets arrive.
//! The callback must consume each slice before it returns.

use anyhow::{bail, ensure, Context, Result};
use std::io::{Read, ErrorKind};

const PTS_MODULUS: i64 = 1i64 << 33;
const PTS_HALF_RANGE: i64 = 1i64 << 32;

#[derive(Debug, Clone, Copy)]
pub struct PesPayloadChunk<'a> {
    pub pes_index: u64,
    pub elementary_offset: u64,
    pub pts_90khz: Option<u64>,
    pub unwrapped_pts_90khz: Option<i64>,
    pub bytes: &'a [u8],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamingDemuxReport {
    pub pid: u16,
    pub packet_size: usize,
    pub transport_packets: u64,
    pub pes_packets: u64,
    pub elementary_bytes: u64,
    pub continuity_errors: u64,
    pub transport_errors: u64,
    pub timestamped_pes_packets: u64,
}

struct PesState {
    index: u64,
    header: Vec<u8>,
    header_end: Option<usize>,
    header_parsed: bool,
    payload_left: Option<usize>,
    pts: Option<u64>,
    unwrapped_pts: Option<i64>,
    payload_prefix_remaining: usize,
}

impl PesState {
    fn new(index: u64) -> Self {
        Self {
            index,
            header: Vec::with_capacity(264),
            header_end: None,
            header_parsed: false,
            payload_left: None,
            pts: None,
            unwrapped_pts: None,
            payload_prefix_remaining: 0,
        }
    }
}

fn unwrap_next_pts(raw: u64, previous_raw: Option<u64>, previous_unwrapped: Option<i64>) -> Result<i64> {
    ensure!(raw < PTS_MODULUS as u64, "PTS value {raw} exceeds the 33-bit clock");
    let raw_i = raw as i64;
    let (Some(previous_raw), Some(previous_unwrapped)) = (previous_raw, previous_unwrapped) else {
        return Ok(raw_i);
    };
    let mut delta = raw_i - previous_raw as i64;
    if delta > PTS_HALF_RANGE {
        delta -= PTS_MODULUS;
    } else if delta < -PTS_HALF_RANGE {
        delta += PTS_MODULUS;
    } else {
        ensure!(delta.abs() != PTS_HALF_RANGE, "ambiguous half-wrap PTS jump");
    }
    i64::try_from(i128::from(previous_unwrapped) + i128::from(delta))
        .context("unwrapped PTS exceeds signed 64-bit range")
}

fn parse_pts(bytes: &[u8]) -> u64 {
    (((bytes[0] as u64 >> 1) & 7) << 30)
        | ((bytes[1] as u64) << 22)
        | (((bytes[2] as u64 >> 1) & 0x7f) << 15)
        | ((bytes[3] as u64) << 7)
        | ((bytes[4] as u64 >> 1) & 0x7f)
}

/// Read one selected PID from an aligned 188-byte TS or 192-byte M2TS stream.
///
/// `on_payload` is called synchronously for each non-empty PES payload slice.
/// A slice is valid only for the duration of the callback. PES indices and
/// elementary offsets are zero-based and refer to the concatenated PID payload.
pub fn demux_pid_reader<R, F>(
    reader: &mut R,
    pid: u16,
    pes_payload_prefix: usize,
    mut on_payload: F,
) -> Result<StreamingDemuxReport>
where
    R: Read,
    F: for<'a> FnMut(PesPayloadChunk<'a>) -> Result<()>,
{
    ensure!(pid <= 0x1fff, "PID must be in 0..=0x1fff");

    let mut first = [0u8; 5];
    reader.read_exact(&mut first).context("reading first transport packet")?;
    let (packet_size, sync_offset) = if first[4] == 0x47 {
        (192usize, 4usize)
    } else if first[0] == 0x47 {
        (188usize, 0usize)
    } else {
        bail!("input is not aligned to 188-byte TS or 192-byte M2TS packets");
    };

    let mut packet = vec![0u8; packet_size];
    packet[..5].copy_from_slice(&first);
    reader.read_exact(&mut packet[5..]).context("reading first transport packet body")?;

    let mut report = StreamingDemuxReport {
        pid,
        packet_size,
        ..StreamingDemuxReport::default()
    };
    let mut current: Option<PesState> = None;
    let mut next_pes_index = 0u64;
    let mut last_cc: Option<u8> = None;
    let mut previous_raw_pts: Option<u64> = None;
    let mut previous_unwrapped_pts: Option<i64> = None;

    loop {
        report.transport_packets += 1;
        let ts = &packet[sync_offset..sync_offset + 188];
        ensure!(ts[0] == 0x47, "TS sync byte missing at packet {}", report.transport_packets - 1);

        let tei = ts[1] & 0x80 != 0;
        let pusi = ts[1] & 0x40 != 0;
        let packet_pid = (((ts[1] & 0x1f) as u16) << 8) | ts[2] as u16;
        if packet_pid == pid {
            if tei {
                report.transport_errors += 1;
            }
            let adaptation_control = (ts[3] >> 4) & 0x03;
            ensure!(adaptation_control != 0, "reserved adaptation_control on PID 0x{:04x}", pid);
            let has_payload = adaptation_control & 1 != 0;
            let mut payload_pos = 4usize;
            if adaptation_control & 2 != 0 {
                let len = ts[4] as usize;
                payload_pos = 5usize.checked_add(len).context("adaptation field overflow")?;
                ensure!(payload_pos <= 188, "adaptation field exceeds TS packet");
            }

            if has_payload && payload_pos < 188 {
                let cc = ts[3] & 0x0f;
                if let Some(previous) = last_cc {
                    if cc != ((previous + 1) & 0x0f) {
                        report.continuity_errors += 1;
                    }
                }
                last_cc = Some(cc);
                let payload = &ts[payload_pos..];

                if pusi {
                    if let Some(old) = current.take() {
                        ensure!(old.header_end.is_some(), "truncated PES header before next payload-unit-start");
                    }
                    current = Some(PesState::new(next_pes_index));
                    next_pes_index += 1;
                }

                if let Some(state) = current.as_mut() {
                    consume_pes_bytes(
                        state,
                        payload,
                        &mut report,
                        pes_payload_prefix,
                        &mut previous_raw_pts,
                        &mut previous_unwrapped_pts,
                        &mut on_payload,
                    )?;
                }
            }
        }

        // Read the next fixed-size packet without treating clean EOF as an error.
        let mut first_byte = [0u8; 1];
        let read = loop {
            match reader.read(&mut first_byte) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                other => break other,
            }
        };
        match read {
            Ok(0) => break,
            Ok(_) => {
                packet[0] = first_byte[0];
                reader.read_exact(&mut packet[1..]).map_err(|error| {
                    if error.kind() == ErrorKind::UnexpectedEof {
                        anyhow::anyhow!("truncated final transport packet")
                    } else {
                        error.into()
                    }
                })?;
            }
            Err(error) => return Err(error).context("reading transport stream"),
        }
    }

    if let Some(state) = current {
        ensure!(state.header_end.is_some(), "truncated final PES header");
    }
    ensure!(report.pes_packets > 0, "no PES packets found for PID 0x{:04x}", pid);
    Ok(report)
}

fn consume_pes_bytes<F>(
    state: &mut PesState,
    mut bytes: &[u8],
    report: &mut StreamingDemuxReport,
    prefix: usize,
    previous_raw_pts: &mut Option<u64>,
    previous_unwrapped_pts: &mut Option<i64>,
    on_payload: &mut F,
) -> Result<()>
where
    F: for<'a> FnMut(PesPayloadChunk<'a>) -> Result<()>,
{
    if state.header_end.is_none() {
        while state.header.len() < 9 && !bytes.is_empty() {
            let take = (9 - state.header.len()).min(bytes.len());
            state.header.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if state.header.len() < 9 {
            return Ok(());
        }
        ensure!(state.header[..3] == [0, 0, 1], "invalid PES start code for PID 0x{:04x}", report.pid);
        state.header_end = Some(9usize.checked_add(state.header[8] as usize).context("PES header length overflow")?);
    }

    let header_end = state.header_end.expect("header end set");
    if state.header.len() < header_end {
        let take = (header_end - state.header.len()).min(bytes.len());
        state.header.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if state.header.len() < header_end {
            return Ok(());
        }
    }

    if !state.header_parsed {
        let declared = u16::from_be_bytes([state.header[4], state.header[5]]) as usize;
        let declared_end = if declared == 0 { None } else { Some(6usize.checked_add(declared).context("PES packet length overflow")?) };
        if let Some(end) = declared_end {
            ensure!(header_end <= end, "PES packet length shorter than its header");
            state.payload_left = Some(end - header_end);
        }
        state.payload_prefix_remaining = prefix;
        let flags = (state.header[7] >> 6) & 0x03;
        if flags == 2 || flags == 3 {
            ensure!(state.header.len() >= 14, "truncated PES PTS");
            let raw = parse_pts(&state.header[9..14]);
            let unwrapped = unwrap_next_pts(raw, *previous_raw_pts, *previous_unwrapped_pts)?;
            state.pts = Some(raw);
            state.unwrapped_pts = Some(unwrapped);
            *previous_raw_pts = Some(raw);
            *previous_unwrapped_pts = Some(unwrapped);
            report.timestamped_pes_packets += 1;
        }
        report.pes_packets += 1;
        state.header_parsed = true;
    }

    if state.header_end.is_some() && !bytes.is_empty() {
        let skip = state.payload_prefix_remaining.min(bytes.len());
        if skip > 0 {
            bytes = &bytes[skip..];
            state.payload_prefix_remaining -= skip;
            if let Some(left) = state.payload_left.as_mut() {
                *left = left.saturating_sub(skip);
            }
        }
        let allowed = state.payload_left.unwrap_or(bytes.len()).min(bytes.len());
        if allowed > 0 {
            let chunk = &bytes[..allowed];
            let offset = report.elementary_bytes;
            on_payload(PesPayloadChunk {
                pes_index: state.index,
                elementary_offset: offset,
                pts_90khz: state.pts,
                unwrapped_pts_90khz: state.unwrapped_pts,
                bytes: chunk,
            })?;
            report.elementary_bytes = report.elementary_bytes.saturating_add(allowed as u64);
            if let Some(left) = state.payload_left.as_mut() {
                *left -= allowed;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_pts(value: u64) -> [u8; 5] {
        [
            0x20 | (((value >> 30) as u8 & 7) << 1) | 1,
            (value >> 22) as u8,
            (((value >> 15) as u8 & 0x7f) << 1) | 1,
            (value >> 7) as u8,
            ((value as u8 & 0x7f) << 1) | 1,
        ]
    }

    fn ts_packets(pid: u16, pes: &[u8], packet_size: usize) -> Vec<u8> {
        let sync_offset = if packet_size == 192 { 4 } else { 0 };
        let mut out = Vec::new();
        let mut offset = 0;
        let mut cc = 0u8;
        while offset < pes.len() {
            let take = (pes.len() - offset).min(180);
            let mut packet = vec![0xff; packet_size];
            packet[sync_offset] = 0x47;
            packet[sync_offset + 1] = (if offset == 0 { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1f);
            packet[sync_offset + 2] = pid as u8;
            packet[sync_offset + 3] = 0x30 | cc;
            let adaptation_len = 183 - take;
            packet[sync_offset + 4] = adaptation_len as u8;
            packet[sync_offset + 5] = 0;
            let payload_start = sync_offset + 5 + adaptation_len;
            packet[payload_start..payload_start + take].copy_from_slice(&pes[offset..offset + take]);
            out.extend_from_slice(&packet);
            offset += take;
            cc = (cc + 1) & 0x0f;
        }
        out
    }

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1f);
        packet[2] = pid as u8;
        if payload.len() == 184 {
            packet[3] = 0x10 | (cc & 0x0f);
            packet[4..188].copy_from_slice(payload);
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

    struct ChunkedReader<R> {
        inner: R,
        max_chunk: usize,
    }

    impl<R: Read> Read for ChunkedReader<R> {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            let limit = output.len().min(self.max_chunk);
            self.inner.read(&mut output[..limit])
        }
    }

    #[test]
    fn handles_fragmented_pes_header_and_prefix_across_transport_packets() {
        let pid = 0x1011;
        let elementary = [0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3];
        let mut pes = vec![0, 0, 1, 0xe0, 0, 10, 0x80, 0, 0];
        pes.extend_from_slice(&elementary);
        let chunks: [&[u8]; 5] = [&pes[..4], &pes[4..9], &pes[9..10], &pes[10..12], &pes[12..]];
        let mut transport = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            transport.extend_from_slice(&ts_packet(pid, index == 0, index as u8, chunk));
        }

        let mut reader = ChunkedReader { inner: Cursor::new(transport), max_chunk: 2 };
        let mut output = Vec::new();
        let report = demux_pid_reader(&mut reader, pid, 4, |chunk| {
            output.extend_from_slice(chunk.bytes);
            Ok(())
        }).unwrap();

        assert_eq!(output, [1, 2, 3]);
        assert_eq!(report.transport_packets, 5);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.elementary_bytes, 3);
    }

    #[test]
    fn streams_payload_without_assembling_elementary_stream_in_demuxer() {
        let pid = 0x1011;
        let pts = 90_000u64;
        let elementary: Vec<u8> = (0..900).map(|n| (n % 251) as u8).collect();
        let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5];
        pes.extend_from_slice(&encode_pts(pts));
        let declared = 3 + 5 + elementary.len();
        pes[4..6].copy_from_slice(&(declared as u16).to_be_bytes());
        pes.extend_from_slice(&elementary);

        let transport = ts_packets(pid, &pes, 188);
        let mut reader = Cursor::new(transport);
        let mut output = Vec::new();
        let report = demux_pid_reader(&mut reader, pid, 0, |chunk| {
            assert_eq!(chunk.pes_index, 0);
            assert_eq!(chunk.pts_90khz, Some(pts));
            assert_eq!(chunk.unwrapped_pts_90khz, Some(pts as i64));
            assert_eq!(chunk.elementary_offset, output.len() as u64);
            output.extend_from_slice(chunk.bytes);
            Ok(())
        }).unwrap();

        assert_eq!(output, elementary);
        assert_eq!(report.packet_size, 188);
        assert_eq!(report.pes_packets, 1);
        assert_eq!(report.timestamped_pes_packets, 1);
        assert_eq!(report.elementary_bytes, 900);
    }

    #[test]
    fn supports_m2ts_and_pts_wrap_without_retaining_pes_segments() {
        let pid = 0x1011;
        let first_pts = (1u64 << 33) - 10;
        let second_pts = 7u64;
        let mut first = vec![0, 0, 1, 0xe0, 0, 11, 0x80, 0x80, 5];
        first.extend_from_slice(&encode_pts(first_pts));
        first.extend_from_slice(&[1, 2, 3]);
        let mut second = vec![0, 0, 1, 0xe0, 0, 11, 0x80, 0x80, 5];
        second.extend_from_slice(&encode_pts(second_pts));
        second.extend_from_slice(&[4, 5, 6]);
        let mut transport = ts_packets(pid, &first, 192);
        transport[0] = 0x47; // The M2TS arrival timestamp may itself begin with the TS sync value.
        transport.extend_from_slice(&ts_packets(pid, &second, 192));

        let mut reader = Cursor::new(transport);
        let mut observed = Vec::new();
        let report = demux_pid_reader(&mut reader, pid, 0, |chunk| {
            if chunk.bytes.first().is_some() {
                observed.push((chunk.pes_index, chunk.pts_90khz, chunk.unwrapped_pts_90khz));
            }
            Ok(())
        }).unwrap();

        assert_eq!(report.packet_size, 192);
        assert_eq!(report.pes_packets, 2);
        assert_eq!(observed[0], (0, Some(first_pts), Some(first_pts as i64)));
        assert_eq!(observed[1], (1, Some(second_pts), Some((1i64 << 33) + 7)));
    }
}
