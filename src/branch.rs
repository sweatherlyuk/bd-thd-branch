//! Per-codec seamless-branch audio-frame selection from the patent-described PTS model.
//!
//! This module implements the connection decision once exact PTS values for the
//! last/first frames are known. It does not infer AU PTS from PES timestamps; that
//! separate mapping must be proven before this algorithm is used for real exports.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFrameTiming {
    pub pts_90khz: i64,
    pub duration_90khz: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSelection {
    pub process_outgoing_previous: bool,
    pub process_outgoing_last: bool,
    pub process_incoming_first: bool,
    pub process_incoming_next: bool,
    pub outgoing_excess_90khz: i64,
    pub incoming_excess_90khz: i64,
    pub a_m_90khz: i64,
    pub b_n_90khz: i64,
    pub total_excess_before_90khz: i64,
    pub total_excess_after_90khz: i64,
}

/// Select the two boundary frames on each side for one codec.
///
/// OUT_TIME and IN_TIME are MPLS 45 kHz timestamps; PES/frame PTS and frame
/// durations are 90 kHz ticks. A separate total_excess_audio value must be
/// maintained for each codec (e.g. TrueHD and AC-3).
///
/// Implements the described rules:
/// - always keep outgoing frame m-1 and incoming frame n+1;
/// - keep outgoing frame m only when A_m = 2*OUT_TIME - PTS[m] > 0;
/// - add duration[m] - A_m to accumulated excess when m is kept;
/// - keep incoming frame n only when B_n = 2*IN_TIME - PTS[n] < A_m and
///   the updated accumulated excess does not exceed duration[n].
///
/// The caller must provide exact frame PTS values. A PTS copied from the PES
/// containing a frame is not automatically an exact frame PTS.
pub fn select_connection_frames(
    out_time_45khz: u64,
    outgoing_last: AudioFrameTiming,
    in_time_45khz: u64,
    incoming_first: AudioFrameTiming,
    total_excess_audio_90khz: i64,
) -> Result<ConnectionSelection> {
    ensure!(outgoing_last.duration_90khz > 0, "outgoing frame duration must be positive");
    ensure!(incoming_first.duration_90khz > 0, "incoming frame duration must be positive");

    let pts_out = i128::from(out_time_45khz) * 2;
    let pts_in = i128::from(in_time_45khz) * 2;
    let a_m = pts_out - i128::from(outgoing_last.pts_90khz);
    let b_n = pts_in - i128::from(incoming_first.pts_90khz);

    let process_outgoing_last = a_m > 0;
    let outgoing_excess = if process_outgoing_last {
        i128::from(outgoing_last.duration_90khz) - a_m
    } else {
        0
    };
    let total_after_outgoing = i128::from(total_excess_audio_90khz) + outgoing_excess;
    let candidate_total = total_after_outgoing + b_n;
    let process_incoming_first =
        b_n < a_m && candidate_total <= i128::from(incoming_first.duration_90khz);
    let total_after = if process_incoming_first {
        candidate_total
    } else {
        total_after_outgoing
    };
    let incoming_excess = if process_incoming_first { b_n } else { 0 };

    Ok(ConnectionSelection {
        process_outgoing_previous: true,
        process_outgoing_last,
        process_incoming_first,
        process_incoming_next: true,
        outgoing_excess_90khz: i64::try_from(outgoing_excess)
            .map_err(|_| anyhow::anyhow!("outgoing excess exceeds signed 64-bit range"))?,
        incoming_excess_90khz: i64::try_from(incoming_excess)
            .map_err(|_| anyhow::anyhow!("incoming excess exceeds signed 64-bit range"))?,
        a_m_90khz: i64::try_from(a_m)
            .map_err(|_| anyhow::anyhow!("A_m exceeds signed 64-bit range"))?,
        b_n_90khz: i64::try_from(b_n)
            .map_err(|_| anyhow::anyhow!("B_n exceeds signed 64-bit range"))?,
        total_excess_before_90khz: total_excess_audio_90khz,
        total_excess_after_90khz: i64::try_from(total_after)
            .map_err(|_| anyhow::anyhow!("accumulated excess exceeds signed 64-bit range"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_boundary_frames_when_excess_fits() {
        let result = select_connection_frames(
            1_000,
            AudioFrameTiming { pts_90khz: 1_990, duration_90khz: 75 },
            1_000,
            AudioFrameTiming { pts_90khz: 1_992, duration_90khz: 75 },
            0,
        ).unwrap();
        assert!(result.process_outgoing_previous);
        assert!(result.process_outgoing_last);
        assert!(result.process_incoming_first);
        assert!(result.process_incoming_next);
        assert_eq!(result.a_m_90khz, 10);
        assert_eq!(result.b_n_90khz, 8);
        assert_eq!(result.total_excess_after_90khz, 73);
    }

    #[test]
    fn drops_incoming_first_when_accumulated_excess_would_exceed_frame() {
        let result = select_connection_frames(
            1_000,
            AudioFrameTiming { pts_90khz: 2_005, duration_90khz: 75 },
            1_000,
            AudioFrameTiming { pts_90khz: 1_995, duration_90khz: 75 },
            73,
        ).unwrap();
        assert!(!result.process_outgoing_last);
        assert!(!result.process_incoming_first);
        assert!(result.process_incoming_next);
        assert_eq!(result.total_excess_after_90khz, 73);
    }

    #[test]
    fn applies_codec_specific_duration_for_ac3() {
        let result = select_connection_frames(
            10_000,
            AudioFrameTiming { pts_90khz: 19_900, duration_90khz: 2_880 },
            10_000,
            AudioFrameTiming { pts_90khz: 19_920, duration_90khz: 2_880 },
            0,
        ).unwrap();
        assert_eq!(result.outgoing_excess_90khz, 2_780);
        assert_eq!(result.total_excess_after_90khz, 2_800);
        assert!(!result.process_incoming_first);
    }

    #[test]
    fn rejects_nonpositive_frame_durations() {
        assert!(select_connection_frames(
            10,
            AudioFrameTiming { pts_90khz: 10, duration_90khz: 0 },
            10,
            AudioFrameTiming { pts_90khz: 10, duration_90khz: 75 },
            0,
        ).is_err());
    }
}
