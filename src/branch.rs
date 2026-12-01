//! Per-codec seamless-branch audio-frame selection from the patent-described PTS model.
//!
//! PTS values are integer 90 kHz ticks. Durations and accumulated excess use a
//! rational sub-tick unit so 44.1 kHz-family audio does not accumulate rounding drift.
//! Exact AU/frame PTS mapping remains a separate prerequisite for playlist export.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

/// Common denominator for exact sample-to-90 kHz conversion across Blu-ray audio
/// sample-rate families (32/48/96/192 kHz and 44.1/88.2/176.4 kHz).
pub const PTS_SUBTICKS_PER_TICK: i64 = 1_568;

pub fn frame_duration_90khz_subticks(sample_count: u32, sample_rate_hz: u32) -> Result<i64> {
    ensure!(sample_count > 0, "audio frame sample count must be positive");
    ensure!(sample_rate_hz > 0, "audio sample rate must be positive");
    let numerator = i128::from(sample_count) * 90_000 * i128::from(PTS_SUBTICKS_PER_TICK);
    ensure!(numerator % i128::from(sample_rate_hz) == 0,
        "sample rate {sample_rate_hz} cannot be represented exactly in the selected PTS sub-tick timebase");
    i64::try_from(numerator / i128::from(sample_rate_hz))
        .map_err(|_| anyhow::anyhow!("audio frame duration exceeds signed 64-bit range"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFrameTiming {
    pub pts_90khz_subticks: i64,
    pub duration_90khz_subticks: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSelection {
    pub process_outgoing_previous: bool,
    pub process_outgoing_last: bool,
    pub process_incoming_first: bool,
    pub process_incoming_next: bool,
    pub outgoing_excess_90khz_subticks: i64,
    pub incoming_excess_90khz_subticks: i64,
    pub a_m_90khz_subticks: i64,
    pub b_n_90khz_subticks: i64,
    pub total_excess_before_90khz_subticks: i64,
    pub total_excess_after_90khz_subticks: i64,
}

/// Select the two boundary frames on each side for one codec.
///
/// OUT_TIME and IN_TIME are MPLS 45 kHz timestamps; PES/frame PTS are 90 kHz
/// ticks. Durations and the running excess are in 1/1568th of a 90 kHz tick.
/// A separate total_excess_audio value must be maintained for each codec.
///
/// Implements the described rules:
/// - always keep outgoing frame m-1 and incoming frame n+1;
/// - keep outgoing frame m only when A_m = 2*OUT_TIME - PTS[m] > 0;
/// - add duration[m] - A_m to accumulated excess when m is kept;
/// - keep incoming frame n only when B_n = 2*IN_TIME - PTS[n] < A_m and
///   the updated accumulated excess fits within duration[n];
/// - when incoming frame n is dropped, subtract its full duration from the
///   candidate excess so the removal compensates the accumulated timeline excess.
///
/// The caller must provide exact frame PTS values. A PTS copied from the PES
/// containing a frame is not automatically an exact frame PTS.
pub fn select_connection_frames(
    out_time_45khz: u64,
    outgoing_last: AudioFrameTiming,
    in_time_45khz: u64,
    incoming_first: AudioFrameTiming,
    total_excess_audio_90khz_subticks: i64,
) -> Result<ConnectionSelection> {
    ensure!(outgoing_last.duration_90khz_subticks > 0, "outgoing frame duration must be positive");
    ensure!(incoming_first.duration_90khz_subticks > 0, "incoming frame duration must be positive");

    let pts_out = i128::from(out_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
    let pts_in = i128::from(in_time_45khz) * 2 * i128::from(PTS_SUBTICKS_PER_TICK);
    let a_m = pts_out - i128::from(outgoing_last.pts_90khz_subticks);
    let b_n = pts_in - i128::from(incoming_first.pts_90khz_subticks);

    let process_outgoing_last = a_m > 0;
    let outgoing_excess = if process_outgoing_last {
        i128::from(outgoing_last.duration_90khz_subticks) - a_m
    } else {
        0
    };
    let total_after_outgoing = i128::from(total_excess_audio_90khz_subticks) + outgoing_excess;
    let candidate_total = total_after_outgoing + b_n;
    let process_incoming_first =
        b_n < a_m && candidate_total < i128::from(incoming_first.duration_90khz_subticks);
    // A dropped incoming AU is the compensation for excess carried into this
    // splice. Subtracting its duration keeps the running value bounded; carrying
    // the unadjusted candidate would make excess grow monotonically and cause
    // subsequent boundaries to drop AUs indefinitely.
    let total_after = if process_incoming_first {
        candidate_total
    } else {
        candidate_total - i128::from(incoming_first.duration_90khz_subticks)
    };
    let incoming_excess = if process_incoming_first { b_n } else { 0 };

    Ok(ConnectionSelection {
        process_outgoing_previous: true,
        process_outgoing_last,
        process_incoming_first,
        process_incoming_next: true,
        outgoing_excess_90khz_subticks: i64::try_from(outgoing_excess)
            .map_err(|_| anyhow::anyhow!("outgoing excess exceeds signed 64-bit range"))?,
        incoming_excess_90khz_subticks: i64::try_from(incoming_excess)
            .map_err(|_| anyhow::anyhow!("incoming excess exceeds signed 64-bit range"))?,
        a_m_90khz_subticks: i64::try_from(a_m)
            .map_err(|_| anyhow::anyhow!("A_m exceeds signed 64-bit range"))?,
        b_n_90khz_subticks: i64::try_from(b_n)
            .map_err(|_| anyhow::anyhow!("B_n exceeds signed 64-bit range"))?,
        total_excess_before_90khz_subticks: total_excess_audio_90khz_subticks,
        total_excess_after_90khz_subticks: i64::try_from(total_after)
            .map_err(|_| anyhow::anyhow!("accumulated excess exceeds signed 64-bit range"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_boundary_frames_when_excess_fits() {
        let d = 75 * PTS_SUBTICKS_PER_TICK;
        let result = select_connection_frames(
            1_000,
            AudioFrameTiming { pts_90khz_subticks: 1_990 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            1_000,
            AudioFrameTiming { pts_90khz_subticks: 1_992 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            0,
        ).unwrap();
        assert!(result.process_outgoing_previous);
        assert!(result.process_outgoing_last);
        assert!(result.process_incoming_first);
        assert!(result.process_incoming_next);
        assert_eq!(result.a_m_90khz_subticks, 10 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(result.b_n_90khz_subticks, 8 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(result.total_excess_after_90khz_subticks, 73 * PTS_SUBTICKS_PER_TICK);
    }

    #[test]
    fn drops_incoming_first_when_accumulated_excess_would_exceed_frame() {
        let d = 75 * PTS_SUBTICKS_PER_TICK;
        let result = select_connection_frames(
            1_000,
            AudioFrameTiming { pts_90khz_subticks: 2_005 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            1_000,
            AudioFrameTiming { pts_90khz_subticks: 1_995 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            73 * PTS_SUBTICKS_PER_TICK,
        ).unwrap();
        assert!(!result.process_outgoing_last);
        assert!(!result.process_incoming_first);
        assert!(result.process_incoming_next);
        assert_eq!(result.total_excess_after_90khz_subticks, 3 * PTS_SUBTICKS_PER_TICK);
    }

    #[test]
    fn drops_incoming_first_when_candidate_excess_equals_frame_duration() {
        let scale = PTS_SUBTICKS_PER_TICK;
        let d = 75 * scale;
        let result = select_connection_frames(
            1_000,
            AudioFrameTiming {
                pts_90khz_subticks: 2_000 * scale - 11 * scale,
                duration_90khz_subticks: d,
            },
            1_000,
            AudioFrameTiming {
                pts_90khz_subticks: 2_000 * scale - 10 * scale,
                duration_90khz_subticks: d,
            },
            1 * scale,
        ).unwrap();
        assert!(result.process_outgoing_last);
        assert!(!result.process_incoming_first);
        assert_eq!(result.total_excess_after_90khz_subticks, -10 * scale);
    }

    #[test]
    fn dropped_incoming_frames_compensate_excess_and_prevent_runaway() {
        let scale = PTS_SUBTICKS_PER_TICK;
        let d = 75 * scale;
        let mut excess = 0;
        let mut drop_count = 0;
        for _ in 0..12 {
            let result = select_connection_frames(
                1_000,
                AudioFrameTiming {
                    pts_90khz_subticks: 1_990 * scale,
                    duration_90khz_subticks: d,
                },
                1_000,
                AudioFrameTiming {
                    pts_90khz_subticks: 2_000 * scale,
                    duration_90khz_subticks: d,
                },
                excess,
            ).unwrap();
            if !result.process_incoming_first { drop_count += 1; }
            excess = result.total_excess_after_90khz_subticks;
            assert!(excess.abs() < 2 * d, "excess should stay bounded: {excess}");
        }
        assert!(drop_count > 0);
        assert!(drop_count < 12, "must not get stuck dropping every boundary");
    }

    #[test]
    fn applies_codec_specific_ac3_duration() {
        let d = 2_880 * PTS_SUBTICKS_PER_TICK;
        let result = select_connection_frames(
            10_000,
            AudioFrameTiming { pts_90khz_subticks: 19_900 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            10_000,
            AudioFrameTiming { pts_90khz_subticks: 19_950 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: d },
            0,
        ).unwrap();
        assert_eq!(result.outgoing_excess_90khz_subticks, 2_780 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(result.total_excess_after_90khz_subticks, 2_830 * PTS_SUBTICKS_PER_TICK);
        assert!(result.process_incoming_first);
    }

    #[test]
    fn represents_44100_hz_au_duration_exactly() {
        assert_eq!(frame_duration_90khz_subticks(40, 44_100).unwrap(), 128_000);
        assert_eq!(frame_duration_90khz_subticks(40, 48_000).unwrap(), 75 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(frame_duration_90khz_subticks(1_536, 48_000).unwrap(), 2_880 * PTS_SUBTICKS_PER_TICK);
        assert_eq!(frame_duration_90khz_subticks(1_536, 44_100).unwrap(), 4_915_200);
    }

    #[test]
    fn rejects_nonpositive_frame_durations() {
        assert!(select_connection_frames(
            10,
            AudioFrameTiming { pts_90khz_subticks: 10 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: 0 },
            10,
            AudioFrameTiming { pts_90khz_subticks: 10 * PTS_SUBTICKS_PER_TICK, duration_90khz_subticks: 75 * PTS_SUBTICKS_PER_TICK },
            0,
        ).is_err());
    }
}
