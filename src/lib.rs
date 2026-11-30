//! Core, format-independent model for playlist-aware TrueHD branch plans.
//!
//! This crate intentionally does not claim to parse or rewrite Blu-ray/TrueHD
//! bitstreams yet. The model is designed so those readers can populate an
//! auditable plan without losing source provenance.

use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};

pub const PLAN_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BranchPlan {
    pub schema_version: u32,
    pub source_playlist: String,
    pub timebase_hz: u32,
    pub items: Vec<PlayItem>,
    #[serde(default)]
    pub access_units: Vec<AccessUnit>,
    #[serde(default)]
    pub decisions: Vec<AuDecision>,
    #[serde(default)]
    pub branches: Vec<BranchBoundary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayItem {
    pub ordinal: u32,
    pub clip_id: String,
    pub in_ticks: u64,
    pub out_ticks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccessUnit {
    pub id: String,
    pub clip_id: String,
    pub source_packet: u64,
    pub pts_90khz: u64,
    pub duration_ticks_90khz: u32,
    pub decoded_samples: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Keep,
    OmitDuplicateOverlap,
    OmitOutsidePlaylist,
    Unresolved,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuDecision {
    pub access_unit_id: String,
    pub decision: Decision,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BranchBoundary {
    pub after_play_item: u32,
    pub outgoing_clip: String,
    pub incoming_clip: String,
    pub estimated_excess_ticks_90khz: i64,
    pub accumulated_excess_ticks_90khz: i64,
    pub rationale: String,
}

impl BranchPlan {
    /// Validate structural and timeline invariants. This is not a bitstream
    /// conformance check and does not establish that a plan matches a disc.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == PLAN_SCHEMA_VERSION,
            "unsupported plan schema version {}", self.schema_version);
        ensure!(!self.source_playlist.trim().is_empty(), "source_playlist is empty");
        ensure!(self.timebase_hz > 0, "timebase_hz must be non-zero");
        ensure!(!self.items.is_empty(), "plan contains no PlayItems");

        for (i, item) in self.items.iter().enumerate() {
            ensure!(item.ordinal as usize == i + 1,
                "PlayItem ordinals must be contiguous and 1-based (expected {}, got {})", i + 1, item.ordinal);
            ensure!(!item.clip_id.trim().is_empty(), "PlayItem {} has empty clip_id", item.ordinal);
            ensure!(item.out_ticks > item.in_ticks, "PlayItem {} has invalid in/out interval", item.ordinal);
        }

        let mut seen = std::collections::HashSet::new();
        for au in &self.access_units {
            ensure!(seen.insert(&au.id), "duplicate access unit id {}", au.id);
            ensure!(!au.id.is_empty() && !au.clip_id.is_empty(), "AU id/clip_id must not be empty");
            ensure!(au.duration_ticks_90khz > 0, "AU {} has zero duration", au.id);
            ensure!(au.decoded_samples > 0, "AU {} has zero decoded samples", au.id);
        }

        let known: std::collections::HashSet<&str> =
            self.access_units.iter().map(|a| a.id.as_str()).collect();
        let mut decisions = std::collections::HashSet::new();
        for d in &self.decisions {
            ensure!(known.contains(d.access_unit_id.as_str()),
                "decision references unknown AU {}", d.access_unit_id);
            ensure!(decisions.insert(d.access_unit_id.as_str()),
                "multiple decisions for AU {}", d.access_unit_id);
            ensure!(!d.reason.trim().is_empty(), "decision for {} needs an auditable reason", d.access_unit_id);
            ensure!(d.decision != Decision::Unresolved,
                "AU {} still has an unresolved selection decision", d.access_unit_id);
        }
        for au in &self.access_units {
            ensure!(decisions.contains(au.id.as_str()),
                "AU {} has no explicit selection decision", au.id);
        }

        for b in &self.branches {
            ensure!(b.after_play_item > 0 && (b.after_play_item as usize) < self.items.len(),
                "branch after_play_item {} is outside the playlist", b.after_play_item);
            ensure!(!b.outgoing_clip.is_empty() && !b.incoming_clip.is_empty(),
                "branch clip identifiers must not be empty");
            ensure!(!b.rationale.trim().is_empty(), "branch boundary needs a rationale");
        }
        Ok(())
    }

    /// Return the number of decoded samples in AUs marked Keep.
    pub fn retained_sample_count(&self) -> Result<u64> {
        self.validate()?;
        let keep: std::collections::HashSet<&str> = self.decisions.iter()
            .filter(|d| d.decision == Decision::Keep)
            .map(|d| d.access_unit_id.as_str()).collect();
        Ok(self.access_units.iter().filter(|a| keep.contains(a.id.as_str()))
            .map(|a| a.decoded_samples as u64).sum())
    }
}

/// Refuse to build until a real playlist parser, AU extractor, branch selector,
/// and verified TrueHD writer are integrated. Fail closed; never emit a fake THD.
pub fn build_is_implemented() -> bool { false }

pub fn require_build_support() -> Result<()> {
    if !build_is_implemented() {
        bail!("stream construction is not implemented: no corrected TrueHD file was written.                See README.md for the implementation/acceptance status.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_plan() -> BranchPlan {
        BranchPlan {
            schema_version: PLAN_SCHEMA_VERSION,
            source_playlist: "00001.mpls".into(),
            timebase_hz: 90_000,
            items: vec![PlayItem { ordinal: 1, clip_id: "00001".into(), in_ticks: 0, out_ticks: 90_000 }],
            access_units: vec![AccessUnit {
                id: "au-1".into(), clip_id: "00001".into(), source_packet: 12,
                pts_90khz: 0, duration_ticks_90khz: 75, decoded_samples: 40,
            }],
            decisions: vec![AuDecision {
                access_unit_id: "au-1".into(), decision: Decision::Keep,
                reason: "inside selected PlayItem interval".into(),
            }],
            branches: vec![],
        }
    }

    #[test]
    fn accepts_complete_plan_and_counts_samples() {
        let p = valid_plan();
        p.validate().unwrap();
        assert_eq!(p.retained_sample_count().unwrap(), 40);
    }

    #[test]
    fn rejects_unaccounted_au() {
        let mut p = valid_plan();
        p.decisions.clear();
        assert!(p.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_au_identity() {
        let mut p = valid_plan();
        p.access_units.push(p.access_units[0].clone());
        assert!(p.validate().is_err());
    }

    #[test]
    fn refuses_to_create_unverified_stream() {
        assert!(require_build_support().is_err());
    }
}
