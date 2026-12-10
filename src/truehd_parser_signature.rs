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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrueHdParserFingerprint {
    digest: [u8; 32],
    pub substream_count: usize,
    pub block_count: usize,
    /// Number of sample rows represented across all parsed substream blocks.
    pub residual_sample_frames: usize,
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
}

impl TrueHdParserFingerprint {
    /// Materialise the human-readable report form only for retained boundary AUs.
    pub fn into_signature(self) -> TrueHdParserSignature {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut digest = String::with_capacity(64);
        for byte in self.digest {
            digest.push(HEX[(byte >> 4) as usize] as char);
            digest.push(HEX[(byte & 0x0f) as usize] as char);
        }
        TrueHdParserSignature {
            schema: TrueHdParserSignatureSchema::TrueHdParserResidualV1,
            algorithm: TrueHdParserSignatureAlgorithm::Sha256,
            digest,
            substream_count: self.substream_count,
            block_count: self.block_count,
            residual_sample_frames: self.residual_sample_frames,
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

    let mut substream_count = 0usize;
    let mut block_count = 0usize;
    let mut residual_sample_frames = 0usize;

    for (presentation, segment) in au.substream_segment.iter().enumerate() {
        if segment.block.is_empty() {
            continue;
        }
        let state = parser.substream_state(presentation)?;
        substream_count += 1;
        add_u64(&mut hasher, presentation as u64);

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

        for block in &segment.block {
            block_count += 1;
            // Persistent decoder filter/matrix coefficients are not exposed here.
            add_u64(&mut hasher, block.block_data.len() as u64);
            for row in &block.block_data {
                for sample in row {
                    hasher.update(sample.to_le_bytes());
                }
            }
            add_u64(&mut hasher, block.bypassed_lsb.len() as u64);
            for row in &block.bypassed_lsb {
                for sample in row {
                    hasher.update(sample.to_le_bytes());
                }
            }
            residual_sample_frames = residual_sample_frames.saturating_add(block.block_data.len());
        }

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
    Some(TrueHdParserFingerprint {
        digest,
        substream_count,
        block_count,
        residual_sample_frames,
    })
}
