//! Timestamp helpers for MPEG presentation timestamps.

use anyhow::{ensure, Result};

pub const PTS_MODULUS: u64 = 1 << 33;
const PTS_HALF: i128 = (PTS_MODULUS as i128) / 2;

/// Unwrap a sequence of 33-bit PTS values in decode/transport order.
///
/// The nearest modulo epoch is selected for each value. A half-wrap jump is
/// mathematically ambiguous and is rejected. Discontinuities smaller than half
/// the clock range remain visible as backward/forward jumps; this does not hide
/// timestamp discontinuities or establish a relationship to MPLS/STC time.
pub fn unwrap_pts_33(values: &[u64]) -> Result<Vec<i64>> {
    let mut result = Vec::with_capacity(values.len());
    let mut previous_raw: Option<i128> = None;
    let mut previous_unwrapped: Option<i128> = None;

    for &raw in values {
        ensure!(raw < PTS_MODULUS, "PTS value {raw} exceeds the 33-bit clock");
        let raw_i = raw as i128;
        let unwrapped = match (previous_raw, previous_unwrapped) {
            (Some(prev_raw), Some(prev_unwrapped)) => {
                let mut delta = raw_i - prev_raw;
                if delta > PTS_HALF {
                    delta -= PTS_MODULUS as i128;
                } else if delta < -PTS_HALF {
                    delta += PTS_MODULUS as i128;
                } else {
                    ensure!(delta.abs() != PTS_HALF, "ambiguous half-wrap PTS jump");
                }
                prev_unwrapped + delta
            }
            _ => raw_i,
        };
        let value = i64::try_from(unwrapped)
            .map_err(|_| anyhow::anyhow!("unwrapped PTS exceeds signed 64-bit range"))?;
        result.push(value);
        previous_raw = Some(raw_i);
        previous_unwrapped = Some(unwrapped);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_forward_wrap() {
        let values = [PTS_MODULUS - 10, 5, 20];
        assert_eq!(
            unwrap_pts_33(&values).unwrap(),
            vec![(PTS_MODULUS - 10) as i64, PTS_MODULUS as i64 + 5, PTS_MODULUS as i64 + 20]
        );
    }

    #[test]
    fn preserves_small_backward_discontinuity() {
        assert_eq!(unwrap_pts_33(&[1000, 990]).unwrap(), vec![1000, 990]);
    }

    #[test]
    fn rejects_out_of_range_and_ambiguous_half_wrap() {
        assert!(unwrap_pts_33(&[PTS_MODULUS]).is_err());
        assert!(unwrap_pts_33(&[0, PTS_MODULUS / 2]).is_err());
    }
}
