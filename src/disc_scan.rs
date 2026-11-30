use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::{Path, PathBuf}};

use crate::{load_mpls, parse_clpi, truehd_pids};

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

/// Audit the explicitly selected playlist and its referenced M2TS and CLPI files.
/// Does not auto-select a playlist, parse CLPI, discover PIDs, or decrypt content.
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
        let (clpi_program_count, clpi_truehd_pids, matched_truehd_pids, clpi_error) =
            if clpi_meta.is_some() {
                match fs::read(&clpi).with_context(|| format!("reading {}", clpi.display()))
                    .and_then(|bytes| parse_clpi(&bytes)) {
                    Ok(info) => {
                        let mut pids: Vec<u16> = truehd_pids(&info).into_iter().map(|s| s.pid).collect();
                        pids.sort_unstable(); pids.dedup();
                        let mut playlist_pids = playlist_truehd_pids.clone();
                        playlist_pids.sort_unstable(); playlist_pids.dedup();
                        let matched = playlist_pids.iter().copied().filter(|pid| pids.contains(pid)).collect();
                        (Some(info.programs.len()), pids, matched, None)
                    }
                    Err(error) => (None, Vec::new(), Vec::new(), Some(format!("{error:#}"))),
                }
            } else { (None, Vec::new(), Vec::new(), None) };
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
