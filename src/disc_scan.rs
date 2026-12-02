use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::{Path, PathBuf}};

use crate::{discover_truehd_pids, load_mpls, parse_clpi, truehd_pids, AccessPoint};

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
            atc_start_spn, stc_start_spn, stc_presentation_range_45khz,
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
                        let stc_matches: Vec<(u32, u32, u32, u32, Option<u32>)> = info.atc_sequences.iter()
                            .filter_map(|atc| {
                                if item.stc_id < atc.offset_stc_id { return None; }
                                let index = (item.stc_id - atc.offset_stc_id) as usize;
                                let stc = atc.stc_sequences.get(index)?;
                                let next_spn = atc.stc_sequences.get(index + 1).map(|next| next.spn_stc_start);
                                Some((atc.spn_atc_start, stc.spn_stc_start,
                                    stc.presentation_start_time, stc.presentation_end_time, next_spn))
                            }).collect();
                        let mut lookups = Vec::new();
                        let mut ep_error = None;
                        let selected_stc = if stc_matches.len() == 1 { Some(stc_matches[0]) }
                            else {
                                if !matched.is_empty() { ep_error = Some(format!("STC ID {} resolves to {} ATC/STC sequence entries; refusing to guess", item.stc_id, stc_matches.len())); }
                                None
                            };
                        let atc_start = selected_stc.map(|s| s.0);
                        let stc_start = selected_stc.map(|s| s.1);
                        let stc_range = selected_stc.map(|s| (s.2, s.3));
                        let stc_time_valid = selected_stc.map(|s|
                            item.in_time_45khz >= s.2 as u64 && item.out_time_45khz <= s.3 as u64
                                && item.out_time_45khz > item.in_time_45khz).unwrap_or(false);
                        if selected_stc.is_some() && !stc_time_valid && !matched.is_empty() {
                            ep_error = Some(format!("PlayItem time range {}..{} is outside selected STC range {:?}",
                                item.in_time_45khz, item.out_time_45khz, stc_range));
                        }
                        if !matched.is_empty() && info.cpi.is_none() && ep_error.is_none() {
                            ep_error = Some(info.cpi_error.clone().unwrap_or_else(|| "CLPI has no CPI section; no EP_map lookup is available".to_string()));
                        }
                        if let (Some(cpi), Some(stc_start), Some(selected_stc)) = (&info.cpi, stc_start, selected_stc.filter(|_| stc_time_valid)) {
                            for pid in &matched {
                                let maps: Vec<_> = cpi.streams.iter().filter(|m| m.pid == *pid).collect();
                                if maps.len() != 1 {
                                    ep_error = Some(format!("TrueHD PID 0x{pid:04x} has {} CPI EP_map entries; refusing to guess", maps.len()));
                                    continue;
                                }
                                match maps[0].access_points() {
                                    Ok(points) => {
                                        let eligible: Vec<_> = points.into_iter().filter(|p|
                                            p.spn >= stc_start
                                                && selected_stc.4.map(|end| p.spn < end).unwrap_or(true)
                                                && p.pts_45khz >= selected_stc.2 as u64
                                                && p.pts_45khz <= selected_stc.3 as u64).collect();
                                        let before = |time: u64| eligible.iter().filter(|p| p.pts_45khz <= time).last().cloned();
                                        lookups.push(TrueHdEpLookup {
                                            pid: *pid,
                                            in_access_point: before(item.in_time_45khz),
                                            out_access_point: before(item.out_time_45khz),
                                        });
                                    }
                                    Err(error) => ep_error = Some(format!("CPI PID 0x{pid:04x}: {error:#}")),
                                }
                            }
                        }
                        (Some(info.programs.len()), pids, matched, atc_start, stc_start, stc_range, map_pids, lookups, ep_error, info.cpi_error.clone())
                    }
                    Err(error) => (None, Vec::new(), Vec::new(), None, None, None, Vec::new(), Vec::new(), None, Some(format!("{error:#}"))),
                }
            } else { (None, Vec::new(), Vec::new(), None, None, None, Vec::new(), Vec::new(), None, None) };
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
