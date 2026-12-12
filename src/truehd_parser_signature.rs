//! Optional parser-assisted TrueHD residual fingerprints for boundary diagnostics.
//!
//! The fingerprint excludes AU input timing, restart output timing, lossless-check
//! fields, CRCs and transport framing. It includes parsed residual samples,
//! bypassed LSBs, effective parser restart configuration, and DRC state. It is
//! a residual/configuration fingerprint, not a proof of identical decoder output:
//! the parser API does not expose every persistent DSP/filter/matrix state variable.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use truehd::{
    process::decode::DecodedAccessUnit,
    process::parse::Parser,
    structs::access_unit::AccessUnit,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrueHdParserFingerprint {
    digest: [u8; 32],
    pub substream_count: usize,
    pub block_count: usize,
    /// Number of sample rows represented across all parsed substream blocks.
    pub residual_sample_frames: usize,
    canonical_residual_digest: [u8; 32],
    bypassed_lsb_digest: [u8; 32],
    restart_configuration_digest: [u8; 32],
    block_layout_digest: [u8; 32],
    decoded_pcm_digest: [u8; 32],
    pub block_layout: Vec<TrueHdSubstreamBlockLayout>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrueHdSubstreamBlockLayout {
    pub presentation_index: usize,
    pub block_sample_rows: Vec<usize>,
    pub bypassed_lsb_rows: Vec<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TrueHdParserSignatureSchema {
    #[serde(rename = "truehd-parser-residual-v1")]
    TrueHdParserResidualV1,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TrueHdParserSignatureAlgorithm {
    #[serde(rename = "sha256")]
    Sha256,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrueHdParserSignature {
    pub schema: TrueHdParserSignatureSchema,
    pub algorithm: TrueHdParserSignatureAlgorithm,
    pub digest: String,
    pub substream_count: usize,
    pub block_count: usize,
    pub residual_sample_frames: usize,
    pub canonical_residual_sha256: String,
    pub bypassed_lsb_sha256: String,
    pub restart_configuration_sha256: String,
    pub block_layout_sha256: String,
    pub decoded_pcm_sha256: String,
    pub block_layout: Vec<TrueHdSubstreamBlockLayout>,
}

fn digest_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut digest = String::with_capacity(64);
    for byte in bytes {
        digest.push(HEX[(byte >> 4) as usize] as char);
        digest.push(HEX[(byte & 0x0f) as usize] as char);
    }
    digest
}

impl TrueHdParserFingerprint {
    /// Materialise the human-readable report form only for retained boundary AUs.
    pub fn into_signature(self) -> TrueHdParserSignature {
        TrueHdParserSignature {
            schema: TrueHdParserSignatureSchema::TrueHdParserResidualV1,
            algorithm: TrueHdParserSignatureAlgorithm::Sha256,
            digest: digest_hex(&self.digest),
            substream_count: self.substream_count,
            block_count: self.block_count,
            residual_sample_frames: self.residual_sample_frames,
            canonical_residual_sha256: digest_hex(&self.canonical_residual_digest),
            bypassed_lsb_sha256: digest_hex(&self.bypassed_lsb_digest),
            restart_configuration_sha256: digest_hex(&self.restart_configuration_digest),
            block_layout_sha256: digest_hex(&self.block_layout_digest),
            decoded_pcm_sha256: digest_hex(&self.decoded_pcm_digest),
            block_layout: self.block_layout,
        }
    }
}

fn add_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn add_debug(hasher: &mut Sha256, value: &impl std::fmt::Debug) {
    add_bytes(hasher, format!("{value:?}").as_bytes());
}

fn add_u64(hasher: &mut Sha256, value: u64) {
    hasher.update(value.to_le_bytes());
}

fn add_u8_array<const N: usize>(hasher: &mut Sha256, values: &[u8; N]) {
    add_u64(hasher, N as u64);
    hasher.update(values);
}

fn add_bool_array<const N: usize>(hasher: &mut Sha256, values: &[bool; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        hasher.update([u8::from(*value)]);
    }
}

fn add_u16_array<const N: usize>(hasher: &mut Sha256, values: &[u16; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        hasher.update(value.to_le_bytes());
    }
}

fn add_u32_array<const N: usize>(hasher: &mut Sha256, values: &[u32; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        hasher.update(value.to_le_bytes());
    }
}

fn add_i32_array<const N: usize>(hasher: &mut Sha256, values: &[i32; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        hasher.update(value.to_le_bytes());
    }
}

fn add_usize_array<const N: usize>(hasher: &mut Sha256, values: &[usize; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        add_u64(hasher, *value as u64);
    }
}

fn add_i8_array<const N: usize>(hasher: &mut Sha256, values: &[i8; N]) {
    add_u64(hasher, N as u64);
    for value in values {
        hasher.update([*value as u8]);
    }
}

fn add_canonical_sample_rows<'a, I>(hasher: &mut Sha256, rows: I)
where
    I: IntoIterator<Item = &'a [i32; 16]>,
{
    for row in rows {
        for sample in row {
            hasher.update(sample.to_le_bytes());
        }
    }
}

/// Build a fixed-size fingerprint from an already parsed and decoded AU.
/// Call only when the optional diagnostic is enabled; this walks every residual
/// sample in the AU and is intentionally not part of normal processing.
pub fn signature(
    au: &AccessUnit,
    parser: &Parser,
    decoded: &DecodedAccessUnit,
) -> Option<TrueHdParserFingerprint> {
    let mut hasher = Sha256::new();
    add_bytes(&mut hasher, b"bd-thd-branch/truehd-parser-residual-v1");
    add_u64(&mut hasher, decoded.sampling_frequency as u64);
    add_u64(&mut hasher, decoded.channel_count as u64);
    add_debug(&mut hasher, &decoded.channel_labels);

    let mut canonical_residual = Sha256::new();
    let mut bypassed_lsb = Sha256::new();
    let mut restart_configuration = Sha256::new();
    let mut block_layout_hasher = Sha256::new();
    let mut decoded_pcm = Sha256::new();
    add_bytes(&mut canonical_residual, b"bd-thd-branch/truehd-canonical-residual-v1");
    add_bytes(&mut bypassed_lsb, b"bd-thd-branch/truehd-bypassed-lsb-v1");
    add_bytes(&mut restart_configuration, b"bd-thd-branch/truehd-restart-config-v1");
    add_bytes(&mut block_layout_hasher, b"bd-thd-branch/truehd-block-layout-v1");
    add_bytes(&mut decoded_pcm, b"bd-thd-branch/truehd-decoded-pcm-v1");

    add_u64(&mut decoded_pcm, decoded.sampling_frequency as u64);
    add_u64(&mut decoded_pcm, decoded.channel_count as u64);
    add_debug(&mut decoded_pcm, &decoded.channel_labels);
    add_u64(&mut decoded_pcm, decoded.sample_length as u64);
    for row in decoded.pcm_data.iter().take(decoded.sample_length) {
        for sample in row { decoded_pcm.update(sample.to_le_bytes()); }
    }

    let mut substream_count = 0usize;
    let mut block_count = 0usize;
    let mut residual_sample_frames = 0usize;
    let mut block_layout = Vec::new();

    for (presentation, segment) in au.substream_segment.iter().enumerate() {
        if segment.block.is_empty() {
            continue;
        }
        let state = parser.substream_state(presentation)?;
        substream_count += 1;
        add_u64(&mut hasher, presentation as u64);
        add_u64(&mut canonical_residual, presentation as u64);
        add_u64(&mut bypassed_lsb, presentation as u64);
        add_u64(&mut restart_configuration, presentation as u64);
        add_u64(&mut block_layout_hasher, presentation as u64);

        // Hash effective restart parameters, excluding block index and AU timing.
        let restart = &state.restart;
        for value in [
            restart.restart_sync_word as u64,
            restart.min_chan as u64,
            restart.max_chan as u64,
            restart.max_matrix_chan as u64,
            restart.max_shift as i64 as u64,
            restart.max_lsbs as u64,
            restart.error_protect as u64,
            restart.block_size as u64,
            restart.primitive_matrices as u64,
        ] {
            add_u64(&mut hasher, value);
        }
        add_debug(&mut hasher, &restart.guards);
        add_u8_array(&mut hasher, &restart.matrix_ch);
        add_u8_array(&mut hasher, &restart.frac_bits);
        add_bool_array(&mut hasher, &restart.lsb_bypass_used);
        add_u16_array(&mut hasher, &restart.cf_mask);
        add_u8_array(&mut hasher, &restart.delta_bits);
        add_u8_array(&mut hasher, &restart.lsb_bypass_bit_count);
        add_i32_array(&mut hasher, &restart.huff_offset);
        add_usize_array(&mut hasher, &restart.huff_type);
        add_u32_array(&mut hasher, &restart.huff_lsbs);
        add_i8_array(&mut hasher, &restart.output_shift);
        add_u32_array(&mut hasher, &restart.quantiser_step_size);
        add_u64(&mut hasher, state.drc_active as u64);
        add_u64(&mut hasher, state.drc_gain_update as i64 as u64);
        add_u64(&mut hasher, state.drc_time_update as u64);
        add_u64(&mut hasher, state.heavy_drc_active as u64);
        add_u64(&mut hasher, state.heavy_drc_present as u64);
        add_u64(&mut hasher, state.heavy_drc_gain_update as i64 as u64);
        add_u64(&mut hasher, state.heavy_drc_time_update as u64);

        // The same restart/DRC configuration is fingerprinted independently.
        for value in [
            restart.restart_sync_word as u64, restart.min_chan as u64,
            restart.max_chan as u64, restart.max_matrix_chan as u64,
            restart.max_shift as i64 as u64, restart.max_lsbs as u64,
            restart.error_protect as u64, restart.block_size as u64,
            restart.primitive_matrices as u64,
        ] { add_u64(&mut restart_configuration, value); }
        add_debug(&mut restart_configuration, &restart.guards);
        add_u8_array(&mut restart_configuration, &restart.matrix_ch);
        add_u8_array(&mut restart_configuration, &restart.frac_bits);
        add_bool_array(&mut restart_configuration, &restart.lsb_bypass_used);
        add_u16_array(&mut restart_configuration, &restart.cf_mask);
        add_u8_array(&mut restart_configuration, &restart.delta_bits);
        add_u8_array(&mut restart_configuration, &restart.lsb_bypass_bit_count);
        add_i32_array(&mut restart_configuration, &restart.huff_offset);
        add_usize_array(&mut restart_configuration, &restart.huff_type);
        add_u32_array(&mut restart_configuration, &restart.huff_lsbs);
        add_i8_array(&mut restart_configuration, &restart.output_shift);
        add_u32_array(&mut restart_configuration, &restart.quantiser_step_size);
        for value in [
            state.drc_active as u64, state.drc_gain_update as i64 as u64,
            state.drc_time_update as u64, state.heavy_drc_active as u64,
            state.heavy_drc_present as u64, state.heavy_drc_gain_update as i64 as u64,
            state.heavy_drc_time_update as u64,
        ] { add_u64(&mut restart_configuration, value); }

        let mut layout = TrueHdSubstreamBlockLayout {
            presentation_index: presentation,
            block_sample_rows: Vec::with_capacity(segment.block.len()),
            bypassed_lsb_rows: Vec::with_capacity(segment.block.len()),
        };
        let total_residual_rows: usize = segment.block.iter().map(|b| b.block_data.len()).sum();
        let total_lsb_rows: usize = segment.block.iter().map(|b| b.bypassed_lsb.len()).sum();
        add_u64(&mut canonical_residual, total_residual_rows as u64);
        add_u64(&mut bypassed_lsb, total_lsb_rows as u64);

        for block in &segment.block {
            block_count += 1;
            // Persistent decoder filter/matrix coefficients are not exposed here.
            // Canonical hashes concatenate rows across blocks: block boundaries
            // cannot change these digests when the underlying row sequence is equal.
            // Preserve the original v1 digest's block-sensitive encoding.
            add_u64(&mut hasher, block.block_data.len() as u64);
            for row in &block.block_data {
                for sample in row { hasher.update(sample.to_le_bytes()); }
            }
            add_u64(&mut hasher, block.bypassed_lsb.len() as u64);
            for row in &block.bypassed_lsb {
                for sample in row { hasher.update(sample.to_le_bytes()); }
            }
            add_canonical_sample_rows(&mut canonical_residual, block.block_data.iter());
            add_canonical_sample_rows(&mut bypassed_lsb, block.bypassed_lsb.iter());
            layout.block_sample_rows.push(block.block_data.len());
            layout.bypassed_lsb_rows.push(block.bypassed_lsb.len());
            residual_sample_frames = residual_sample_frames.saturating_add(block.block_data.len());
        }

        add_u64(&mut block_layout_hasher, layout.block_sample_rows.len() as u64);
        for rows in &layout.block_sample_rows { add_u64(&mut block_layout_hasher, *rows as u64); }
        for rows in &layout.bypassed_lsb_rows { add_u64(&mut block_layout_hasher, *rows as u64); }
        block_layout.push(layout);

        if let Some(terminator) = &segment.terminator {
            add_u64(&mut hasher, 1);
            add_u64(&mut hasher, terminator.zero_samples_indicated as u64);
            add_u64(&mut hasher, terminator.zero_samples as u64);
        } else {
            add_u64(&mut hasher, 0);
        }
    }

    let digest_bytes = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&digest_bytes);
    let mut canonical_residual_digest = [0u8; 32];
    canonical_residual_digest.copy_from_slice(&canonical_residual.finalize());
    let mut bypassed_lsb_digest = [0u8; 32];
    bypassed_lsb_digest.copy_from_slice(&bypassed_lsb.finalize());
    let mut restart_configuration_digest = [0u8; 32];
    restart_configuration_digest.copy_from_slice(&restart_configuration.finalize());
    let mut block_layout_digest = [0u8; 32];
    block_layout_digest.copy_from_slice(&block_layout_hasher.finalize());
    let mut decoded_pcm_digest = [0u8; 32];
    decoded_pcm_digest.copy_from_slice(&decoded_pcm.finalize());
    Some(TrueHdParserFingerprint {
        digest,
        substream_count,
        block_count,
        residual_sample_frames,
        canonical_residual_digest,
        bypassed_lsb_digest,
        restart_configuration_digest,
        block_layout_digest,
        decoded_pcm_digest,
        block_layout,
    })
}


#[cfg(test)]
mod canonical_fingerprint_tests {
    use super::*;

    #[test]
    fn canonical_residual_hash_ignores_block_partitioning() {
        let rows = vec![
            [1; 16],
            [2; 16],
            [3; 16],
            [4; 16],
            [5; 16],
            [6; 16],
        ];
        let mut split = Sha256::new();
        let mut joined = Sha256::new();
        add_canonical_sample_rows(&mut split, rows[..2].iter());
        add_canonical_sample_rows(&mut split, rows[2..].iter());
        add_canonical_sample_rows(&mut joined, rows.iter());
        assert_eq!(split.finalize(), joined.finalize());
    }

    #[test]
    fn canonical_residual_hash_detects_sample_changes() {
        let rows = vec![[1; 16], [2; 16], [3; 16]];
        let mut original = Sha256::new();
        let mut changed = Sha256::new();
        add_canonical_sample_rows(&mut original, rows.iter());
        let mut altered = rows.clone();
        altered[1][7] = 99;
        add_canonical_sample_rows(&mut changed, altered.iter());
        assert_ne!(original.finalize(), changed.finalize());
    }
}
