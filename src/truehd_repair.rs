//! In-project TrueHD lossless-check and integrity-field primitives.
//!
//! This module owns the TrueHD lossless accumulator, restart-header bit scanner,
//! CRC/parity calculations, and transactional integrity-field patchers. The
//! playlist layer cross-checks scanner results against parsed block order and
//! derives substream envelopes before invoking these primitives.

use anyhow::{ensure, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitRange { pub start: usize, pub len: usize }
impl BitRange {
    pub fn end(self) -> Result<usize> {
        self.start.checked_add(self.len).ok_or_else(|| anyhow::anyhow!("bit range overflow"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartIntegrityLayout {
    pub header: BitRange,
    pub lossless_check_bit: usize,
    pub restart_crc_bit: usize,
    pub substream_data: BitRange,
    pub substream_parity_bit: usize,
    pub substream_crc_bit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LosslessSample {
    pub value: i32,
    pub matrix_channel: usize,
}

pub fn fold_lossless_accumulator(mut value: u32) -> u8 {
    value ^= value >> 16;
    value ^= value >> 8;
    value as u8
}

pub fn accumulate_lossless_samples(accumulator: &mut u32, samples: &[LosslessSample]) {
    for sample in samples {
        let value = (sample.value as u32) & 0x00ff_ffff;
        *accumulator ^= value.wrapping_shl(sample.matrix_channel as u32);
    }
}

pub fn read_bits(data: &[u8], start: usize, len: usize) -> Result<u64> {
    ensure!(len <= 64, "bit field wider than 64 bits");
    ensure!(start.checked_add(len).is_some_and(|end| end <= data.len() * 8), "bit field outside buffer");
    let mut value = 0u64;
    for bit in start..start + len {
        value = (value << 1) | u64::from((data[bit / 8] >> (7 - bit % 8)) & 1);
    }
    Ok(value)
}

pub fn write_bits(data: &mut [u8], start: usize, len: usize, value: u64) -> Result<()> {
    ensure!(len <= 64, "bit field wider than 64 bits");
    ensure!(start.checked_add(len).is_some_and(|end| end <= data.len() * 8), "bit field outside buffer");
    ensure!(len == 64 || value < (1u64 << len), "value does not fit bit field");
    for index in 0..len {
        let bit = (value >> (len - index - 1)) as u8 & 1;
        let absolute = start + index;
        let mask = 1u8 << (7 - absolute % 8);
        data[absolute / 8] = (data[absolute / 8] & !mask) | (bit * mask);
    }
    Ok(())
}

pub fn crc8_bits(data: &[u8], range: BitRange, initial: u8, polynomial: u8) -> Result<u8> {
    let end = range.end()?;
    ensure!(end <= data.len() * 8, "CRC range outside buffer");
    fn advance(mut crc: u8, polynomial: u8, count: usize) -> u8 {
        for _ in 0..count {
            let top = crc >> 7;
            crc <<= 1;
            if top != 0 { crc ^= polynomial; }
        }
        crc
    }
    let mut crc = initial;
    let mut position = range.start;
    let mut remaining = range.len;
    while remaining > 0 && position % 8 != 0 {
        let count = remaining.min(8 - position % 8);
        let value = read_bits(data, position, count)? as u8;
        crc = advance(crc, polynomial, count) ^ value;
        position += count;
        remaining -= count;
    }
    while remaining >= 8 {
        let value = data[position / 8];
        crc = advance(crc, polynomial, 8) ^ value;
        position += 8;
        remaining -= 8;
    }
    if remaining > 0 {
        let value = read_bits(data, position, remaining)? as u8;
        crc = advance(crc, polynomial, remaining) ^ value;
    }
    Ok(crc)
}

/// Calculate FFmpeg's MLP/TrueHD substream checksum (mlp.c).
/// FFmpeg runs CRC-8/0x63 with initial value 0x3c over every protected byte
/// except the last, then XORs that final byte directly into the result.
/// This is intentionally not the same as crc8_bits() over the whole range.
pub fn substream_crc8(data: &[u8], range: BitRange) -> Result<u8> {
    ensure!(range.start % 8 == 0 && range.len % 8 == 0,
        "substream CRC range must be byte aligned");
    let end = range.end()?;
    ensure!(end <= data.len() * 8, "substream CRC range outside buffer");
    ensure!(range.len >= 8, "substream CRC range must contain at least one byte");
    let first = range.start / 8;
    let last = end / 8;
    let bytes = &data[first..last];
    let mut crc = 0x3c;
    for &byte in &bytes[..bytes.len() - 1] {
        crc ^= byte;
        for _ in 0..8 {
            let top = crc & 0x80;
            crc <<= 1;
            if top != 0 {
                crc ^= 0x63;
            }
        }
    }
    Ok(crc ^ bytes[bytes.len() - 1])
}

pub fn substream_parity(data: &[u8], range: BitRange) -> Result<u8> {
    ensure!(range.start % 8 == 0 && range.len % 8 == 0, "substream parity range must be byte aligned");
    ensure!(range.end()? <= data.len() * 8, "parity range outside buffer");
    let first = range.start / 8;
    let last = first + range.len / 8;
    Ok(data[first..last].iter().fold(0xa9, |acc, byte| acc ^ byte))
}

/// Offsets are absolute bit positions. The CRC and parity fields are excluded
/// from substream_data; the restart CRC follows the restart header immediately.
fn patch_restart_integrity_inner(
    data: &mut [u8],
    layout: RestartIntegrityLayout,
    lossless_accumulator: u32,
) -> Result<()> {
    let header_end = layout.header.end()?;
    let substream_end = layout.substream_data.end()?;
    let lossless_end = layout.lossless_check_bit.checked_add(8)
        .ok_or_else(|| anyhow::anyhow!("lossless-check field offset overflow"))?;
    let restart_crc_end = layout.restart_crc_bit.checked_add(8)
        .ok_or_else(|| anyhow::anyhow!("restart CRC field offset overflow"))?;
    let parity_end = layout.substream_parity_bit.checked_add(8)
        .ok_or_else(|| anyhow::anyhow!("substream parity offset overflow"))?;
    let substream_crc_end = layout.substream_crc_bit.checked_add(8)
        .ok_or_else(|| anyhow::anyhow!("substream CRC offset overflow"))?;

    ensure!(header_end <= data.len() * 8, "restart header outside buffer");
    ensure!(layout.lossless_check_bit >= layout.header.start && lossless_end <= header_end,
        "lossless-check field is outside restart header");
    ensure!(layout.restart_crc_bit == header_end, "restart CRC must immediately follow header");
    ensure!(restart_crc_end <= substream_end && layout.header.start >= layout.substream_data.start,
        "restart header and its CRC must be contained in the protected substream data");
    ensure!(layout.substream_data.start % 8 == 0 && layout.substream_data.len % 8 == 0,
        "substream integrity range must be byte aligned");
    ensure!(substream_end <= data.len() * 8, "substream range outside buffer");
    ensure!(layout.substream_parity_bit == substream_end,
        "substream parity must immediately follow protected substream data");
    ensure!(layout.substream_crc_bit == parity_end,
        "substream CRC must immediately follow substream parity");
    ensure!(substream_crc_end <= data.len() * 8, "substream integrity byte outside buffer");
    ensure!(layout.lossless_check_bit >= layout.header.start
        && lossless_end <= layout.restart_crc_bit,
        "lossless-check field overlaps restart CRC");

    write_bits(data, layout.lossless_check_bit, 8, u64::from(fold_lossless_accumulator(lossless_accumulator)))?;
    let restart_crc = crc8_bits(data, layout.header, 0x00, 0x1d)?;
    write_bits(data, layout.restart_crc_bit, 8, u64::from(restart_crc))?;

    let parity = substream_parity(data, layout.substream_data)?;
    write_bits(data, layout.substream_parity_bit, 8, u64::from(parity))?;
    let substream_crc = substream_crc8(data, layout.substream_data)?;
    write_bits(data, layout.substream_crc_bit, 8, u64::from(substream_crc))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ffmpeg_crc8_update(mut crc: u8, byte: u8, polynomial: u8) -> u8 {
        crc ^= byte;
        for _ in 0..8 {
            let top = crc & 0x80;
            crc <<= 1;
            if top != 0 {
                crc ^= polynomial;
            }
        }
        crc
    }

    // Literal bit/byte coverage from FFmpeg 5.1.9 ff_mlp_restart_checksum().
    fn ffmpeg_restart_checksum(buf: &[u8], bit_size: usize) -> u8 {
        let num_bytes = (bit_size + 2) / 8;
        let mut crc = ffmpeg_crc8_update(0, buf[0] & 0x3f, 0x1d);
        for byte in &buf[1..num_bytes - 1] {
            crc = ffmpeg_crc8_update(crc, *byte, 0x1d);
        }
        crc ^= buf[num_bytes - 1];
        let mut crc = u16::from(crc);
        for index in 0..((bit_size + 2) & 7) {
            crc <<= 1;
            if crc & 0x100 != 0 {
                crc ^= 0x11d;
            }
            crc ^= u16::from((buf[num_bytes] >> (7 - index)) & 1);
        }
        crc as u8
    }

    // Literal byte coverage from FFmpeg 5.1.9 ff_mlp_checksum8().
    fn ffmpeg_substream_checksum(buf: &[u8]) -> u8 {
        let mut crc = 0x3c;
        for byte in &buf[..buf.len() - 1] {
            crc = ffmpeg_crc8_update(crc, *byte, 0x63);
        }
        crc ^ buf[buf.len() - 1]
    }

    #[test]
    fn restart_crc_matches_ffmpeg_5_1_9_non_aligned_coverage() {
        let data: Vec<u8> = (0..24)
            .map(|index| (index as u8).wrapping_mul(37).wrapping_add(0x5b))
            .collect();
        let bit_size = 137;
        assert_eq!(
            crc8_bits(&data, BitRange { start: 2, len: bit_size }, 0, 0x1d).unwrap(),
            ffmpeg_restart_checksum(&data, bit_size),
        );
    }

    #[test]
    fn substream_crc_matches_ffmpeg_5_1_9_checksum8() {
        let data: Vec<u8> = (0..29)
            .map(|index| (index as u8).wrapping_mul(53).wrapping_add(0xa7))
            .collect();
        assert_eq!(
            substream_crc8(&data, BitRange { start: 0, len: data.len() * 8 }).unwrap(),
            ffmpeg_substream_checksum(&data),
        );
    }

    #[test]
    fn folds_lossless_accumulator_to_eight_bits() {
        assert_eq!(fold_lossless_accumulator(0x1234_5678), 0x08);
        assert_eq!(fold_lossless_accumulator(0), 0);
    }

    #[test]
    fn accumulates_shifted_twenty_four_bit_samples() {
        let mut acc = 0;
        accumulate_lossless_samples(&mut acc, &[
            LosslessSample { value: 0x123456, matrix_channel: 0 },
            LosslessSample { value: -1, matrix_channel: 1 },
        ]);
        assert_eq!(acc, 0x123456 ^ 0x01fffffe);
    }

    #[test]
    fn accumulates_matrix_channels_above_seven_using_full_shift() {
        let mut accumulator = 0;
        accumulate_lossless_samples(&mut accumulator, &[
            LosslessSample { value: 0x123456, matrix_channel: 13 },
        ]);
        assert_eq!(accumulator, 0x123456u32.wrapping_shl(13));
    }

    #[test]
    fn decoded_pcm_accumulator_matches_ffmpeg_pack_output_mapping() {
        // The restart-header list maps matrix channel -> output channel. FFmpeg
        // stores its inverse and then walks output channels while XORing by the
        // original matrix-channel index. This deliberately uses a non-self-
        // inverse permutation and matrix channels above seven.
        let mut matrix_to_output = [0u8; 16];
        for (index, channel) in matrix_to_output.iter_mut().enumerate() {
            *channel = index as u8;
        }
        matrix_to_output[0] = 2;
        matrix_to_output[1] = 0;
        matrix_to_output[2] = 1;

        let matrix_pcm = [
            [0x123456, 0x234567, 0x345678, 0, 0, 0, 0, 0,
             0x456789, 0, 0, 0, 0, 0x56789a, 0, 0],
            [0x654321, 0x543210, 0x432109, 0, 0, 0, 0, 0,
             0x321098, 0, 0, 0, 0, 0x210987, 0, 0],
        ];
        let mut output_pcm = [[0i32; 16]; 2];
        for (sample_index, matrix_row) in matrix_pcm.iter().enumerate() {
            for matrix_channel in 0..=13 {
                output_pcm[sample_index][matrix_to_output[matrix_channel] as usize] =
                    matrix_row[matrix_channel];
            }
        }

        // Literal reference for FFmpeg 5.1.9 ff_mlp_pack_output(): ch_assign
        // is output-channel -> matrix-channel, and the shift uses mat_ch.
        let mut ffmpeg_ch_assign = [0u8; 16];
        for matrix_channel in 0..=13 {
            ffmpeg_ch_assign[matrix_to_output[matrix_channel] as usize] =
                matrix_channel as u8;
        }
        let mut ffmpeg_accumulator = 0u32;
        for sample in &output_pcm {
            for output_channel in 0..=13 {
                let matrix_channel = ffmpeg_ch_assign[output_channel] as u32;
                let value = (sample[output_channel] as u32) & 0x00ff_ffff;
                ffmpeg_accumulator ^= value.wrapping_shl(matrix_channel);
            }
        }

        let mut repair_accumulator = 0u32;
        accumulate_decoded_pcm(
            &mut repair_accumulator,
            &output_pcm,
            &matrix_to_output,
            13,
        ).unwrap();
        assert_eq!(repair_accumulator, ffmpeg_accumulator);
    }

    #[test]
    fn bit_writer_preserves_adjacent_fields() {
        let mut bytes = [0b1010_0101, 0b0101_1010];
        write_bits(&mut bytes, 3, 5, 0b11100).unwrap();
        assert_eq!(read_bits(&bytes, 0, 3).unwrap(), 0b101);
        assert_eq!(read_bits(&bytes, 3, 5).unwrap(), 0b11100);
        assert_eq!(read_bits(&bytes, 8, 8).unwrap(), 0b0101_1010);
    }

    #[test]
    fn crc8_known_empty_ranges_return_initial_value() {
        assert_eq!(crc8_bits(&[0], BitRange { start: 0, len: 0 }, 0xa2, 0x63).unwrap(), 0xa2);
    }


    #[test]
    fn patches_lossless_check_and_all_enclosing_integrity_fields() {
        let mut data = [0u8; 6];
        let layout = RestartIntegrityLayout {
            header: BitRange { start: 0, len: 16 },
            lossless_check_bit: 0,
            restart_crc_bit: 16,
            substream_data: BitRange { start: 0, len: 32 },
            substream_parity_bit: 32,
            substream_crc_bit: 40,
        };
        patch_restart_integrity(&mut data, layout, 0x1234_5678).unwrap();
        assert_eq!(read_bits(&data, 0, 8).unwrap(), 0x08);
        assert_eq!(read_bits(&data, 16, 8).unwrap(),
            u64::from(crc8_bits(&data, layout.header, 0, 0x1d).unwrap()));
        assert_eq!(read_bits(&data, 32, 8).unwrap(),
            u64::from(substream_parity(&data, layout.substream_data).unwrap()));
        assert_eq!(read_bits(&data, 40, 8).unwrap(),
            u64::from(substream_crc8(&data, layout.substream_data).unwrap()));
    }

    #[test]
    fn rejects_integrity_fields_that_do_not_follow_protected_data() {
        let mut data = [0u8; 6];
        let layout = RestartIntegrityLayout {
            header: BitRange { start: 0, len: 16 },
            lossless_check_bit: 0,
            restart_crc_bit: 16,
            substream_data: BitRange { start: 0, len: 32 },
            substream_parity_bit: 40,
            substream_crc_bit: 48,
        };
        assert!(patch_restart_integrity(&mut data, layout, 0).is_err());
    }

    #[test]
    fn rejects_restart_crc_outside_protected_substream() {
        let mut data = [0u8; 6];
        let layout = RestartIntegrityLayout {
            header: BitRange { start: 0, len: 16 },
            lossless_check_bit: 0,
            restart_crc_bit: 16,
            substream_data: BitRange { start: 24, len: 8 },
            substream_parity_bit: 32,
            substream_crc_bit: 40,
        };
        assert!(patch_restart_integrity(&mut data, layout, 0).is_err());
    }

    #[test]
    fn accumulates_pcm_using_matrix_to_output_channel_assignment() {
        let pcm = [[0x123456, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]];
        let assignment = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut accumulator = 0;
        accumulate_decoded_pcm(&mut accumulator, &pcm, &assignment, 1).unwrap();
        assert_eq!(accumulator, 0x00ff_ffff ^ (0x123456u32 << 1));
    }

    #[test]
    fn locates_and_repairs_crc_valid_restart_header() {
        let mut data = [0u8; 17];
        let mut p = 0usize;
        for (width, value) in [
            (14, 0x31ea), (16, 0), (4, 0), (4, 1), (4, 1), (4, 0),
            (23, 0), (4, 0), (5, 0), (5, 1), (5, 1), (1, 0),
            (8, 0x55), (1, 0), (2, 0), (1, 0), (12, 0),
            (6, 0), (6, 1),
        ] {
            write_bits(&mut data, p, width, value).unwrap();
            p += width;
        }
        let header = BitRange { start: 0, len: p };
        let crc = crc8_bits(&data, header, 0, 0x1d).unwrap();
        write_bits(&mut data, p, 8, u64::from(crc)).unwrap();

        let found = locate_restart_headers(&data).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sync_word, 0x31ea);
        assert_eq!(found[0].lossless_check_bit, 89);
        assert_eq!(found[0].max_matrix_channel, 1);
        assert_eq!(found[0].channel_assignment[..2], [0, 1]);

        patch_restart_header_lossless(&mut data, found[0], 0x1234_5678).unwrap();
        let repaired = locate_restart_headers(&data).unwrap();
        assert_eq!(repaired.len(), 1);
        assert_eq!(read_bits(&data, repaired[0].lossless_check_bit, 8).unwrap(), 0x08);
    }

    #[test]
    fn refuses_stale_or_forged_restart_header_locations() {
        let mut data = [0u8; 17];
        let mut p = 0usize;
        for (width, value) in [
            (14, 0x31ea), (16, 0), (4, 0), (4, 1), (4, 1), (4, 0),
            (23, 0), (4, 0), (5, 0), (5, 1), (5, 1), (1, 0),
            (8, 0x55), (1, 0), (2, 0), (1, 0), (12, 0),
            (6, 0), (6, 1),
        ] {
            write_bits(&mut data, p, width, value).unwrap();
            p += width;
        }
        let crc = crc8_bits(&data, BitRange { start: 0, len: p }, 0, 0x1d).unwrap();
        write_bits(&mut data, p, 8, u64::from(crc)).unwrap();
        let location = locate_restart_headers(&data).unwrap()[0];

        let mut stale = data;
        stale[0] ^= 0x80;
        let before = stale;
        assert!(patch_restart_header_lossless(&mut stale, location, 0).is_err());
        assert_eq!(stale, before);

        let mut forged = location;
        forged.lossless_check_bit += 1;
        let mut candidate = data;
        assert!(patch_restart_header_lossless(&mut candidate, forged, 0).is_err());
        assert_eq!(candidate, data);
    }

    #[test]
    fn parity_includes_truehd_xor_constant() {
        assert_eq!(substream_parity(&[0x12, 0x34], BitRange { start: 0, len: 16 }).unwrap(), 0x8f);
    }

    #[test]
    fn verifies_all_integrity_fields_without_mutating_input() {
        let mut valid = [0u8; 6];
        let layout = RestartIntegrityLayout {
            header: BitRange { start: 0, len: 16 },
            lossless_check_bit: 0,
            restart_crc_bit: 16,
            substream_data: BitRange { start: 0, len: 32 },
            substream_parity_bit: 32,
            substream_crc_bit: 40,
        };
        patch_restart_integrity(&mut valid, layout, 0x1234_5678).unwrap();
        let before = valid;
        let report = verify_restart_integrity(&valid, layout, 0x1234_5678).unwrap();
        assert!(report.is_valid());
        assert_eq!(valid, before);

        valid[0] ^= 0x80;
        let report = verify_restart_integrity(&valid, layout, 0x1234_5678).unwrap();
        assert!(!report.is_valid());
        assert_ne!(report.lossless_check_expected, report.lossless_check_actual);
    }

    #[test]
    fn failed_patch_is_transactional() {
        let mut data = [0x5au8; 6];
        let before = data;
        let layout = RestartIntegrityLayout {
            header: BitRange { start: 0, len: 16 },
            lossless_check_bit: 0,
            restart_crc_bit: 16,
            substream_data: BitRange { start: 0, len: 32 },
            substream_parity_bit: 40,
            substream_crc_bit: 48,
        };
        assert!(patch_restart_integrity(&mut data, layout, 0).is_err());
        assert_eq!(data, before);
    }

    #[test]
    fn patches_major_sync_peak_rate_and_recalculates_dolby_crc16() {
        let mut au = vec![
            0xe1, 0xdd, 0x9d, 0x3c, 0xf8, 0x72, 0x6f, 0xba,
            0x00, 0x17, 0x80, 0x4f, 0xb7, 0x52, 0x00, 0x00,
            0x00, 0x00, 0x86, 0x14, 0x30, 0x7c, 0x00, 0x3f,
            0x4b, 0x4f, 0xe9, 0x07, 0xe3, 0x00, 0x6d, 0xd6,
        ];
        let original_check_nibble = au[0] & 0xf0;
        assert_eq!(
            patch_major_sync_peak_data_rate(&mut au, 1917).unwrap(),
            1556
        );
        assert_eq!(u16::from_be_bytes([au[18], au[19]]) & 0x7fff, 1917);
        assert_eq!(u16::from_be_bytes([au[30], au[31]]), 0x729d);
        assert_eq!(au[0] & 0xf0, original_check_nibble);
    }
}

/// Values observed in a restart/substream integrity envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartIntegrityReport {
    pub lossless_check_expected: u8,
    pub lossless_check_actual: u8,
    pub restart_crc_expected: u8,
    pub restart_crc_actual: u8,
    pub substream_parity_expected: u8,
    pub substream_parity_actual: u8,
    pub substream_crc_expected: u8,
    pub substream_crc_actual: u8,
}

impl RestartIntegrityReport {
    pub fn is_valid(self) -> bool {
        self.lossless_check_expected == self.lossless_check_actual
            && self.restart_crc_expected == self.restart_crc_actual
            && self.substream_parity_expected == self.substream_parity_actual
            && self.substream_crc_expected == self.substream_crc_actual
    }
}

/// Verify all four integrity values without modifying the supplied bytes.
/// The lossless accumulator must have been calculated from decoded PCM since
/// the preceding restart header; this function deliberately does not guess it.
pub fn verify_restart_integrity(
    data: &[u8],
    layout: RestartIntegrityLayout,
    lossless_accumulator: u32,
) -> Result<RestartIntegrityReport> {
    let mut expected = data.to_vec();
    patch_restart_integrity_inner(&mut expected, layout, lossless_accumulator)?;
    Ok(RestartIntegrityReport {
        lossless_check_expected: read_bits(&expected, layout.lossless_check_bit, 8)? as u8,
        lossless_check_actual: read_bits(data, layout.lossless_check_bit, 8)? as u8,
        restart_crc_expected: read_bits(&expected, layout.restart_crc_bit, 8)? as u8,
        restart_crc_actual: read_bits(data, layout.restart_crc_bit, 8)? as u8,
        substream_parity_expected: read_bits(&expected, layout.substream_parity_bit, 8)? as u8,
        substream_parity_actual: read_bits(data, layout.substream_parity_bit, 8)? as u8,
        substream_crc_expected: read_bits(&expected, layout.substream_crc_bit, 8)? as u8,
        substream_crc_actual: read_bits(data, layout.substream_crc_bit, 8)? as u8,
    })
}

/// Patch transactionally: malformed layouts or calculation errors leave the
/// caller's original buffer untouched.
pub fn patch_restart_integrity(
    data: &mut [u8],
    layout: RestartIntegrityLayout,
    lossless_accumulator: u32,
) -> Result<()> {
    let mut staged = data.to_vec();
    patch_restart_integrity_inner(&mut staged, layout, lossless_accumulator)?;
    data.copy_from_slice(&staged);
    Ok(())
}


/// A restart header whose 14-bit sync word and format CRC both validate.
/// All offsets are absolute bit positions in the containing byte slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartHeaderLocation {
    pub sync_word: u16,
    pub header: BitRange,
    pub lossless_check_bit: usize,
    pub restart_crc_bit: usize,
    pub max_matrix_channel: u8,
    pub channel_assignment: [u8; 16],
}

/// Locate restart headers by their 14-bit sync word and validate the complete
/// variable-length header (including its channel permutation and CRC).
///
/// This is a bounded syntax recognizer for restart headers, not a complete AU
/// parser: callers must still establish which candidates are actual block
/// restart headers before modifying a stream.
pub fn locate_restart_headers(data: &[u8]) -> Result<Vec<RestartHeaderLocation>> {
    let total_bits = data.len().checked_mul(8)
        .ok_or_else(|| anyhow::anyhow!("input bit length overflow"))?;
    let fixed_before_assignments = 113usize;
    let mut found = Vec::new();
    if total_bits < fixed_before_assignments + 8 {
        return Ok(found);
    }

    for start in 0..=total_bits - fixed_before_assignments - 8 {
        let sync = read_bits(data, start, 14)? as u16;
        if !matches!(sync, 0x31ea | 0x31eb | 0x31ec) {
            continue;
        }

        let min_chan = read_bits(data, start + 30, 4)? as u8;
        let max_chan = read_bits(data, start + 34, 4)? as u8;
        let max_matrix = read_bits(data, start + 38, 4)? as u8;
        let max_bits = read_bits(data, start + 78, 5)? as u8;
        let max_bits_repeat = read_bits(data, start + 83, 5)? as u8;
        if min_chan > max_chan.saturating_add(1)
            || max_bits != max_bits_repeat
            || (sync == 0x31ea && max_matrix > 13)
            || max_matrix > 15
        {
            continue;
        }

        let assignment_start = start + fixed_before_assignments;
        let crc_bit = assignment_start + (max_matrix as usize + 1) * 6;
        let header_end = crc_bit;
        let Some(crc_end) = crc_bit.checked_add(8) else { continue };
        if crc_end > total_bits {
            continue;
        }

        let mut assignment = [0u8; 16];
        let mut seen = 0u16;
        let mut valid = true;
        for index in 0..=max_matrix as usize {
            let value = read_bits(data, assignment_start + index * 6, 6)? as u8;
            if value > max_matrix || (seen & (1u16 << value)) != 0 {
                valid = false;
                break;
            }
            seen |= 1u16 << value;
            assignment[index] = value;
        }
        if !valid {
            continue;
        }

        let header = BitRange { start, len: header_end - start };
        let expected_crc = crc8_bits(data, header, 0x00, 0x1d)?;
        let actual_crc = read_bits(data, crc_bit, 8)? as u8;
        if expected_crc != actual_crc {
            continue;
        }

        found.push(RestartHeaderLocation {
            sync_word: sync,
            header,
            lossless_check_bit: start + 89,
            restart_crc_bit: crc_bit,
            max_matrix_channel: max_matrix,
            channel_assignment: assignment,
        });
    }

    Ok(found)
}

/// Rewrite only the lossless-check byte and restart-header CRC for a located
/// header. The caller must supply the PCM-derived accumulator. This function
/// does not update enclosing substream parity/CRC fields.
pub fn patch_restart_header_lossless(
    data: &mut [u8],
    location: RestartHeaderLocation,
    lossless_accumulator: u32,
) -> Result<()> {
    let mut staged = data.to_vec();
    let total_bits = staged.len().checked_mul(8)
        .ok_or_else(|| anyhow::anyhow!("input bit length overflow"))?;
    let header_end = location.header.end()?;
    ensure!(location.header.len >= 113, "restart header is shorter than its fixed syntax");
    ensure!(header_end == location.restart_crc_bit, "restart CRC offset does not follow header");
    ensure!(location.restart_crc_bit.checked_add(8).is_some_and(|end| end <= total_bits),
        "restart CRC byte is outside input");
    ensure!(location.lossless_check_bit == location.header.start + 89,
        "lossless-check offset does not match restart-header syntax");
    ensure!(read_bits(&staged, location.header.start, 14)? as u16 == location.sync_word
        && matches!(location.sync_word, 0x31ea | 0x31eb | 0x31ec),
        "restart-header location does not point to its declared sync word");

    let max_matrix = read_bits(&staged, location.header.start + 38, 4)? as u8;
    ensure!(max_matrix == location.max_matrix_channel,
        "restart-header channel count does not match supplied location");
    let expected_len = 113usize.checked_add((max_matrix as usize + 1) * 6)
        .ok_or_else(|| anyhow::anyhow!("restart-header length overflow"))?;
    ensure!(location.header.len == expected_len,
        "restart-header length does not match its channel-assignment syntax");
    for matrix_channel in 0..=max_matrix as usize {
        let actual = read_bits(&staged, location.header.start + 113 + matrix_channel * 6, 6)? as u8;
        ensure!(actual == location.channel_assignment[matrix_channel],
            "restart-header channel assignment does not match supplied location");
    }

    let original_crc = crc8_bits(&staged, location.header, 0x00, 0x1d)?;
    let stored_crc = read_bits(&staged, location.restart_crc_bit, 8)? as u8;
    ensure!(original_crc == stored_crc, "restart-header CRC is invalid before patching");

    write_bits(&mut staged, location.lossless_check_bit, 8,
        u64::from(fold_lossless_accumulator(lossless_accumulator)))?;
    let crc = crc8_bits(&staged, location.header, 0x00, 0x1d)?;
    write_bits(&mut staged, location.restart_crc_bit, 8, u64::from(crc))?;
    data.copy_from_slice(&staged);
    Ok(())
}


/// Rewrite the peak-data-rate declaration in an FBA/FBB major-sync header.
///
/// The peak rate is a 15-bit upper bound in the major-sync syntax. This helper
/// preserves the variable-rate flag and recalculates the major-sync CRC-16
/// (polynomial 0x002D, zero initial state) transactionally. The AU header
/// check nibble does not cover the major-sync payload and is therefore
/// unaffected.
pub fn patch_major_sync_peak_data_rate(data: &mut [u8], peak_data_rate: u16) -> Result<u16> {
    ensure!(peak_data_rate > 0 && peak_data_rate <= 0x7fff,
        "TrueHD peak data rate must fit the non-zero 15-bit field");
    ensure!(data.len() >= 32, "TrueHD major-sync AU is shorter than its fixed syntax");
    let sync = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    ensure!(matches!(sync, 0xf872_6fba | 0xf872_6fbb),
        "access unit does not begin with an FBA/FBB major-sync word");

    let mut staged = data.to_vec();
    let rate_word = u16::from_be_bytes([staged[18], staged[19]]);
    let previous_rate = rate_word & 0x7fff;
    if previous_rate == peak_data_rate {
        return Ok(previous_rate);
    }

    let crc_offset = if sync == 0xf872_6fba && (staged[29] & 0x01) != 0 {
        let upper = staged.len().saturating_sub(2).min(256);
        (32..=upper).step_by(2)
            .find(|offset| {
                mlp_crc16(&staged[4..*offset])
                    == u16::from_be_bytes([staged[*offset], staged[*offset + 1]])
            })
            .ok_or_else(|| anyhow::anyhow!(
                "could not locate CRC-16 after extended FBA channel-meaning data"
            ))?
    } else {
        30
    };
    ensure!(crc_offset + 2 <= staged.len(), "major-sync CRC-16 lies outside the access unit");
    let stored_crc = u16::from_be_bytes([staged[crc_offset], staged[crc_offset + 1]]);
    ensure!(mlp_crc16(&staged[4..crc_offset]) == stored_crc,
        "major-sync CRC-16 is invalid before peak-rate patching");

    let updated_word = (rate_word & 0x8000) | peak_data_rate;
    staged[18..20].copy_from_slice(&updated_word.to_be_bytes());
    let updated_crc = mlp_crc16(&staged[4..crc_offset]);
    staged[crc_offset..crc_offset + 2].copy_from_slice(&updated_crc.to_be_bytes());
    data.copy_from_slice(&staged);
    Ok(previous_rate)
}

fn mlp_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for byte in data {
        for _ in 0..8 {
            let top = crc & 0x8000 != 0;
            crc <<= 1;
            if top {
                crc ^= 0x002d;
            }
        }
        crc ^= u16::from(*byte);
    }
    crc
}

/// Accumulate the TrueHD lossless check from decoded, output-shifted PCM.
/// PCM is sample-major with output channels in their assigned positions;
/// channel_assignment[matrix_channel] maps each matrix channel to that
/// output channel. The caller supplies samples since the last restart header.
pub fn accumulate_decoded_pcm(
    accumulator: &mut u32,
    pcm: &[[i32; 16]],
    channel_assignment: &[u8; 16],
    max_matrix_channel: u8,
) -> Result<()> {
    ensure!(max_matrix_channel < 16, "matrix channel index exceeds 15");
    let mut seen = 0u16;
    for &channel in &channel_assignment[..=max_matrix_channel as usize] {
        ensure!(channel <= max_matrix_channel, "channel assignment exceeds matrix channel range");
        let bit = 1u16 << channel;
        ensure!(seen & bit == 0, "channel assignment is not a permutation");
        seen |= bit;
    }
    for sample in pcm {
        for matrix_channel in 0..=max_matrix_channel as usize {
            let output_channel = channel_assignment[matrix_channel] as usize;
            let value = (sample[output_channel] as u32) & 0x00ff_ffff;
            *accumulator ^= value.wrapping_shl(matrix_channel as u32);
        }
    }
    Ok(())
}
