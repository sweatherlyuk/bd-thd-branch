use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::{Path, PathBuf}};

use crate::{discover_truehd_pids, load_mpls, parse_clpi, truehd_pids, AccessPoint, ClpiAtcSequence};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrueHdEpLookup {
    pub pid: u16,
    pub in_access_point: Option<AccessPoint>,
    pub out_access_point: Option<AccessPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscPlayItemReport {
    pub index: usize,
    pub clip_id: String,
    pub in_time_45khz: u64,
    pub out_time_45khz: u64,
    pub connection_condition: u8,
    pub stream_path: String,
    pub stream_exists: bool,
    pub stream_bytes: Option<u64>,
    pub clpi_path: String,
    pub clpi_exists: bool,
    pub clpi_bytes: Option<u64>,
    pub clpi_program_count: Option<usize>,
    pub playlist_truehd_pids: Vec<u16>,
    pub clpi_truehd_pids: Vec<u16>,
    pub matched_truehd_pids: Vec<u16>,
    pub playlist_primary_video_pids: Vec<u16>,
    #[serde(default)]
    pub playlist_primary_video_coding_types: Vec<u8>,
    pub atc_start_spn: Option<u32>,
    pub stc_start_spn: Option<u32>,
    pub stc_end_spn: Option<u32>,
    pub stc_presentation_range_45khz: Option<(u32, u32)>,
    pub ep_map_pids: Vec<u16>,
    pub truehd_ep_lookups: Vec<TrueHdEpLookup>,
    pub ep_map_error: Option<String>,
    pub clpi_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscScanReport {
    pub disc_root: String,
    pub bdmv_root: String,
    pub playlist_path: String,
    pub playlist_version: String,
    pub play_item_count: usize,
    pub unique_clip_count: usize,
    pub missing_stream_count: usize,
    pub missing_clpi_count: usize,
    pub items: Vec<DiscPlayItemReport>,
}

#[derive(Debug, Clone, Copy)]
struct SelectedStc {
    atc_start_spn: u32,
    stc_start_spn: u32,
    stc_end_spn: Option<u32>,
    presentation_start_time: u32,
    presentation_end_time: u32,
}

/// Resolve a playlist STC ID to exactly one ATC/STC sequence and derive the
/// source-packet interval. The next STC in the same ATC is preferred as the
/// exclusive end; otherwise the next ATC's start bounds the final STC.
fn select_stc_sequence(
    atc_sequences: &[ClpiAtcSequence],
    stc_id: u8,
) -> Result<Option<SelectedStc>> {
    let mut selected = None;

    for (atc_index, atc) in atc_sequences.iter().enumerate() {
        let Some(stc_index) = stc_id
            .checked_sub(atc.offset_stc_id)
            .map(usize::from)
        else {
            continue;
        };
        let Some(stc) = atc.stc_sequences.get(stc_index) else {
            continue;
        };

        ensure!(
            selected.is_none(),
            "STC ID {stc_id} matches multiple ATC/STC sequence entries; refusing to guess"
        );

        let stc_end_spn = atc
            .stc_sequences
            .get(stc_index + 1)
            .map(|next| next.spn_stc_start)
            .or_else(|| {
                atc_sequences
                    .get(atc_index + 1)
                    .map(|next| next.spn_atc_start)
            });

        ensure!(
            stc.spn_stc_start >= atc.spn_atc_start,
            "STC ID {stc_id} starts at SPN {}, before its ATC starts at SPN {}",
            stc.spn_stc_start,
            atc.spn_atc_start
        );
        if let Some(end_spn) = stc_end_spn {
            ensure!(
                end_spn > stc.spn_stc_start,
                "STC ID {stc_id} has an invalid or non-increasing SPN range {}..{end_spn}",
                stc.spn_stc_start
            );
        }
        ensure!(
            stc.presentation_end_time > stc.presentation_start_time,
            "STC ID {stc_id} has an invalid presentation range {}..{}",
            stc.presentation_start_time,
            stc.presentation_end_time
        );

        selected = Some(SelectedStc {
            atc_start_spn: atc.spn_atc_start,
            stc_start_spn: stc.spn_stc_start,
            stc_end_spn,
            presentation_start_time: stc.presentation_start_time,
            presentation_end_time: stc.presentation_end_time,
        });
    }

    Ok(selected)
}

fn resolve_playlist(root: &Path, bdmv: &Path, supplied: &Path) -> Result<PathBuf> {
    if supplied.is_absolute() && supplied.is_file() {
        return Ok(supplied.to_path_buf());
    }
    if supplied.is_file() {
        return Ok(supplied.to_path_buf());
    }
    let candidates = [
        root.join(supplied),
        bdmv.join(supplied),
        bdmv.join("PLAYLIST").join(supplied),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("playlist '{}' was not found; supply its path or filename", supplied.display())
}

/// Audit the explicitly selected playlist and referenced M2TS/CLPI files.
/// Corroborates audio PIDs from MPLS STN and CLPI ProgramInfo, then resolves
/// CPI EP_map points against the selected ATC/STC sequence and PlayItem range.
/// Never auto-selects a playlist or decrypts content.
pub fn scan_disc_folder(disc_root: &Path, supplied_playlist: &Path) -> Result<DiscScanReport> {
    let root = disc_root.canonicalize()
        .with_context(|| format!("opening disc folder {}", disc_root.display()))?;
    ensure!(root.is_dir(), "disc root is not a directory: {}", root.display());
    let bdmv = if root.join("BDMV").is_dir() {
        root.join("BDMV")
    } else if root.join("PLAYLIST").is_dir() && root.join("STREAM").is_dir() {
        root.clone()
    } else {
        bail!("folder must be a Blu-ray disc root containing BDMV, or the BDMV folder itself");
    };
    let playlist_path = resolve_playlist(&root, &bdmv, supplied_playlist)?;
    ensure!(
        playlist_path.extension().and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("mpls")).unwrap_or(false),
        "selected playlist must have an .mpls extension"
    );
    let playlist = load_mpls(&playlist_path)?;
    let mut items = Vec::with_capacity(playlist.items.len());
    let mut unique = HashSet::new();
    let mut missing_stream_count = 0usize;
    let mut missing_clpi_count = 0usize;

    for item in &playlist.items {
        unique.insert(item.clip_id.clone());
        let stream = bdmv.join("STREAM").join(format!("{}.m2ts", item.clip_id));
        let clpi = bdmv.join("CLIPINF").join(format!("{}.clpi", item.clip_id));
        let stream_meta = fs::metadata(&stream).ok().filter(|m| m.is_file());
        let clpi_meta = fs::metadata(&clpi).ok().filter(|m| m.is_file());
        if stream_meta.is_none() { missing_stream_count += 1; }
        if clpi_meta.is_none() { missing_clpi_count += 1; }
        let playlist_truehd_pids: Vec<u16> = item.streams.iter()
            .filter(|s| matches!(s.category.as_str(), "primary_audio" | "secondary_audio") && s.coding_type == Some(0x83))
            .filter_map(|s| s.pid).collect();
        let (clpi_program_count, clpi_truehd_pids, matched_truehd_pids,
            atc_start_spn, stc_start_spn, stc_end_spn, stc_presentation_range_45khz,
            ep_map_pids, truehd_ep_lookups, ep_map_error, clpi_error) =
            if clpi_meta.is_some() {
                match fs::read(&clpi).with_context(|| format!("reading {}", clpi.display()))
                    .and_then(|bytes| parse_clpi(&bytes)) {
                    Ok(info) => {
                        let mut pids: Vec<u16> = truehd_pids(&info).into_iter().map(|s| s.pid).collect();
                        pids.sort_unstable(); pids.dedup();
                        let matched = discover_truehd_pids(&item.streams, &info);
                        let mut map_pids: Vec<u16> = info.cpi.as_ref().map(|c| c.streams.iter().map(|m| m.pid).collect()).unwrap_or_default();
                        map_pids.sort_unstable(); map_pids.dedup();
                        let mut lookups = Vec::new();
                        let mut ep_error = None;
                        let selected_stc = match select_stc_sequence(&info.atc_sequences, item.stc_id) {
                            Ok(Some(selected)) => Some(selected),
                            Ok(None) => {
                                if !matched.is_empty() {
                                    ep_error = Some(format!(
                                        "STC ID {} does not resolve to an ATC/STC sequence; refusing to guess",
                                        item.stc_id
                                    ));
                                }
                                None
                            }
                            Err(error) => {
                                if !matched.is_empty() {
                                    ep_error = Some(format!("{error:#}"));
                                }
                                None
                            }
                        };
                        let atc_start = selected_stc.map(|selected| selected.atc_start_spn);
                        let stc_start = selected_stc.map(|selected| selected.stc_start_spn);
                        let stc_end = selected_stc.and_then(|selected| selected.stc_end_spn);
                        let stc_range = selected_stc.map(|selected| (
                            selected.presentation_start_time,
                            selected.presentation_end_time,
                        ));
                        let stc_time_valid = selected_stc
                            .map(|selected| {
                                item.in_time_45khz >= selected.presentation_start_time as u64
                                    && item.out_time_45khz <= selected.presentation_end_time as u64
                                    && item.out_time_45khz > item.in_time_45khz
                            })
                            .unwrap_or(false);
                        if selected_stc.is_some() && !stc_time_valid && !matched.is_empty() && ep_error.is_none() {
                            ep_error = Some(format!(
                                "PlayItem time range {}..{} is outside selected STC range {:?}",
                                item.in_time_45khz, item.out_time_45khz, stc_range
                            ));
                        }
                        if !matched.is_empty() && info.cpi.is_none() && ep_error.is_none() {
                            ep_error = Some(info.cpi_error.clone().unwrap_or_else(|| {
                                "CLPI has no CPI section or EP_map; no indexed access-point lookup is available".to_string()
                            }));
                        }
                        if let (Some(cpi), Some(selected_stc)) =
                            (&info.cpi, selected_stc.filter(|_| stc_time_valid))
                        {
                            for pid in &matched {
                                let maps: Vec<_> = cpi.streams.iter().filter(|map| map.pid == *pid).collect();
                                if maps.len() != 1 {
                                    ep_error = Some(format!(
                                        "TrueHD PID 0x{pid:04x} has {} CPI EP_map entries; refusing to guess",
                                        maps.len()
                                    ));
                                    continue;
                                }
                                match maps[0].access_points() {
                                    Ok(points) => {
                                        let eligible: Vec<_> = points
                                            .into_iter()
                                            .filter(|point| {
                                                point.spn >= selected_stc.stc_start_spn
                                                    && selected_stc.stc_end_spn
                                                        .map(|end| point.spn < end)
                                                        .unwrap_or(true)
                                                    && point.pts_45khz >= selected_stc.presentation_start_time as u64
                                                    && point.pts_45khz <= selected_stc.presentation_end_time as u64
                                            })
                                            .collect();

                                        if eligible.is_empty() {
                                            ep_error = Some(format!(
                                                "TrueHD PID 0x{pid:04x} has no indexed access points inside the selected STC SPN/time range"
                                            ));
                                            continue;
                                        }
                                        if eligible.windows(2).any(|pair| {
                                            pair[0].pts_45khz > pair[1].pts_45khz
                                        }) {
                                            ep_error = Some(format!(
                                                "TrueHD PID 0x{pid:04x} has non-monotonic EP_map PTS values inside the selected STC sequence"
                                            ));
                                            continue;
                                        }

                                        let before = |time: u64| {
                                            eligible
                                                .iter()
                                                .filter(|point| point.pts_45khz <= time)
                                                .max_by_key(|point| (point.pts_45khz, point.spn))
                                                .cloned()
                                        };
                                        lookups.push(TrueHdEpLookup {
                                            pid: *pid,
                                            in_access_point: before(item.in_time_45khz),
                                            out_access_point: before(item.out_time_45khz),
                                        });
                                    }
                                    Err(error) => {
                                        ep_error = Some(format!("CPI PID 0x{pid:04x}: {error:#}"));
                                    }
                                }
                            }
                        }
                        (Some(info.programs.len()), pids, matched, atc_start, stc_start, stc_end, stc_range, map_pids, lookups, ep_error, info.cpi_error.clone())
                    }
                    Err(error) => (None, Vec::new(), Vec::new(), None, None, None, None, Vec::new(), Vec::new(), None, Some(format!("{error:#}"))),
                }
            } else { (None, Vec::new(), Vec::new(), None, None, None, None, Vec::new(), Vec::new(), None, None) };
        items.push(DiscPlayItemReport {
            index: item.index,
            clip_id: item.clip_id.clone(),
            in_time_45khz: item.in_time_45khz,
            out_time_45khz: item.out_time_45khz,
            connection_condition: item.connection_condition,
            stream_path: stream.display().to_string(),
            stream_exists: stream_meta.is_some(),
            stream_bytes: stream_meta.map(|m| m.len()),
            clpi_path: clpi.display().to_string(),
            clpi_exists: clpi_meta.is_some(),
            clpi_bytes: clpi_meta.map(|m| m.len()),
            clpi_program_count,
            playlist_truehd_pids,
            clpi_truehd_pids,
            matched_truehd_pids,
            playlist_primary_video_pids: item.streams.iter()
                .filter(|stream| stream.category == "primary_video")
                .filter_map(|stream| stream.pid).collect(),
            playlist_primary_video_coding_types: item.streams.iter()
                .filter(|stream| stream.category == "primary_video")
                .filter_map(|stream| stream.coding_type).collect(),
            atc_start_spn,
            stc_start_spn,
            stc_end_spn,
            stc_presentation_range_45khz,
            ep_map_pids,
            truehd_ep_lookups,
            ep_map_error,
            clpi_error,
        });
    }

    Ok(DiscScanReport {
        disc_root: root.display().to_string(),
        bdmv_root: bdmv.display().to_string(),
        playlist_path: playlist_path.display().to_string(),
        playlist_version: playlist.version,
        play_item_count: playlist.items.len(),
        unique_clip_count: unique.len(),
        missing_stream_count,
        missing_clpi_count,
        items,
    })
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClpiStcSequence;

    fn stc(spn: u32, start: u32, end: u32) -> ClpiStcSequence {
        ClpiStcSequence {
            pcr_pid: 0x1001,
            spn_stc_start: spn,
            presentation_start_time: start,
            presentation_end_time: end,
        }
    }

    #[test]
    fn resolves_stc_packet_bounds_within_and_between_atc_sequences() {
        let atcs = vec![
            ClpiAtcSequence {
                spn_atc_start: 10,
                offset_stc_id: 2,
                stc_sequences: vec![stc(20, 0, 100), stc(40, 100, 200)],
            },
            ClpiAtcSequence {
                spn_atc_start: 70,
                offset_stc_id: 4,
                stc_sequences: vec![stc(70, 200, 300)],
            },
        ];

        let first = select_stc_sequence(&atcs, 2).unwrap().unwrap();
        assert_eq!(first.atc_start_spn, 10);
        assert_eq!(first.stc_start_spn, 20);
        assert_eq!(first.stc_end_spn, Some(40));

        let last_in_first_atc = select_stc_sequence(&atcs, 3).unwrap().unwrap();
        assert_eq!(last_in_first_atc.stc_start_spn, 40);
        assert_eq!(last_in_first_atc.stc_end_spn, Some(70));

        let last = select_stc_sequence(&atcs, 4).unwrap().unwrap();
        assert_eq!(last.stc_start_spn, 70);
        assert_eq!(last.stc_end_spn, None);

        assert!(select_stc_sequence(&atcs, 9).unwrap().is_none());
    }

    #[test]
    fn refuses_ambiguous_or_malformed_stc_sequences() {
        let ambiguous = vec![
            ClpiAtcSequence {
                spn_atc_start: 0,
                offset_stc_id: 1,
                stc_sequences: vec![stc(0, 0, 100)],
            },
            ClpiAtcSequence {
                spn_atc_start: 200,
                offset_stc_id: 1,
                stc_sequences: vec![stc(200, 100, 200)],
            },
        ];
        assert!(select_stc_sequence(&ambiguous, 1).is_err());

        let before_atc = vec![ClpiAtcSequence {
            spn_atc_start: 10,
            offset_stc_id: 0,
            stc_sequences: vec![stc(9, 0, 100)],
        }];
        assert!(select_stc_sequence(&before_atc, 0).is_err());

        let invalid_time = vec![ClpiAtcSequence {
            spn_atc_start: 0,
            offset_stc_id: 0,
            stc_sequences: vec![stc(0, 100, 50)],
        }];
        assert!(select_stc_sequence(&invalid_time, 0).is_err());
    }
}
