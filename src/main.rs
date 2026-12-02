use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{fs, path::PathBuf};

use bd_thd_branch::{demux_pid, inspect_file, inspect_mixed_payload, inspect_mixed_payload_with_pts, load_mpls, scan_disc_folder, split_mixed_clip, plan_playlist_frames, truehd_timeline_from_frames, ac3_timeline_from_frames, trim_playitem_timeline, assemble_selected_track, find_ac3_candidates, inspect_truehd, build_playlist_candidates, build_playlist_timing_diagnostics, PlaylistFrameSelectionPlan, PlayItemAudioTimeline, PesSegment, write_json};

#[derive(Debug, Parser)]
#[command(name = "bd-thd-branch", version, about = "Reconstruct playlist-level TrueHD/AC-3 audio from Blu-ray seamless branching")]
struct Cli { #[command(subcommand)] command: Command }

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse and report the primary PlayItem sequence from an MPLS playlist.
    Analyse { playlist: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Audit one explicitly selected playlist and its referenced disc files.
    Scan { disc_root: PathBuf, playlist: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Parse and report an extracted TrueHD elementary stream (.thd/.truehd).
    Inspect { input: PathBuf, #[arg(long, default_value_t = 0)] presentation: usize, #[arg(long)] json: Option<PathBuf> },
    /// Inspect a combined TrueHD/AC-3 elementary payload without writing corrected tracks.
    InspectMixed { input: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Split one extracted clip into per-clip THD and AC3 elementary streams (not playlist-corrected).
    SplitClip { input: PathBuf, #[arg(short, long)] output_dir: PathBuf, #[arg(long)] pes_report: Option<PathBuf>, #[arg(long)] item_report: Option<PathBuf>, #[arg(long)] play_item_index: Option<usize>, #[arg(long)] connection_condition: Option<u8>, #[arg(long)] in_time_45khz: Option<u64>, #[arg(long)] out_time_45khz: Option<u64>, #[arg(long)] json: Option<PathBuf> },
    /// Apply the per-codec branch planner to a JSON array of exact PlayItem frame timelines.
    Plan { input: PathBuf, #[arg(short, long)] output: PathBuf, #[arg(long, default_value_t = 0)] initial_excess_subticks: i64 },
    /// Collect per-PlayItem timelines from split-clip JSON reports in playlist order.
    Collect { #[arg(long, value_parser = ["truehd", "ac3"])] codec: String, #[arg(required = true, num_args = 1..)] reports: Vec<PathBuf>, #[arg(short, long)] output: PathBuf },
    /// Assemble selected original frames into a playlist-level TrueHD or AC-3 candidate track.
    Assemble { timelines: PathBuf, plan: PathBuf, #[arg(long, value_parser = ["truehd", "ac3"])] codec: String, #[arg(short, long)] output: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Extract one PID's PES elementary payload from a 188-byte TS or 192-byte M2TS file.
    Demux { input: PathBuf, #[arg(long, value_parser = parse_pid)] pid: u16, #[arg(long, default_value_t = 0)] pes_prefix: usize, #[arg(short, long)] output: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Extract the uniquely corroborated TrueHD PID from each selected PlayItem's M2TS clip.
    /// This writes per-PlayItem elementary payloads; it does not trim to MPLS times or join branches.
    Extract { disc_root: PathBuf, playlist: PathBuf, #[arg(short, long)] output_dir: PathBuf,
        #[arg(long, default_value_t = 0)] pes_prefix: usize, #[arg(long)] json: Option<PathBuf> },
    /// Collect video, audio AU, TrueHD internal-clock, PCM-boundary and AV timing reports only.
    /// No per-clip elementary streams or playlist candidate tracks are written.
    /// Example: bd-thd-branch timings DISC 00800 --output-dir timing-output
    Timings {
        /// Root of the extracted BDMV folder/disc.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path.
        playlist: PathBuf,
        /// Destination for timing JSON/CSV reports.
        #[arg(short, long)]
        output_dir: PathBuf,
        /// Strip N bytes at the start of each PES payload only when independently identified.
        #[arg(long, default_value_t = 0, help = "Known private PES payload prefix length (default: 0; never guessed)")]
        pes_prefix: usize,
    },
    /// Reconstruct playlist-level audio from an explicitly selected MPLS playlist.
    ///
    /// By default, final TrueHD parser/decoder validation runs. AC-3 frame headers and CRCs
    /// are validated during splitting and output assembly; this is not a full AC-3 decode.
    /// Audio-frame timing is preserved; reconstructed timestamps are exported separately for MKV muxing.
    ///
    /// Examples:
    ///   bd-thd-branch process DISC 00800 --output-dir out --audio-layout separate
    ///   bd-thd-branch process DISC 00800 --output-dir out --audio-layout both --debug
    ///   bd-thd-branch process DISC 00800 --output-dir out --audio-layout interleaved --skip-output-file-validation
    Process {
        /// Root of the extracted BDMV folder/disc.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path (never auto-selected).
        playlist: PathBuf,
        /// Destination for final candidate elementary streams and (optionally) reports.
        #[arg(short, long, help = "Destination directory for candidate audio outputs")]
        output_dir: PathBuf,
        /// Output layout: separate TrueHD/AC-3 tracks, timestamp-interleaved stream, or both.
        #[arg(long, value_parser = ["separate", "interleaved", "both"], help = "Output layout: separate, interleaved, or both")]
        audio_layout: String,
        /// Keep per-PlayItem .es/.thd/.ac3 files and PES/PlayItem/split JSON diagnostics.
        /// Without this option, intermediates use a temporary directory and are deleted.
        #[arg(long, help = "Retain per-PlayItem intermediates and diagnostic sidecars")]
        debug: bool,
        /// Skip final assembled TrueHD parser/decoder validation (enabled by default).
        /// This does not skip demux, frame parsing, AC-3 CRC, timeline, or branch checks.
        #[arg(long, help = "Skip final TrueHD parser/decoder validation (runs by default)")]
        skip_output_file_validation: bool,
        /// Strip N bytes at the start of each PES payload only when independently identified.
        #[arg(long, default_value_t = 0, help = "Known private PES payload prefix length (default: 0; never guessed)")]
        pes_prefix: usize,
        /// Write the JSON build report to this path. With --debug and no path, defaults to output-dir/build-report.json.
        #[arg(long, help = "Write JSON report (with --debug defaults to output-dir/build-report.json)")]
        json: Option<PathBuf>,
    },
}



#[cfg(test)]
mod cli_tests {
    use super::*;

    fn process_args() -> Vec<&'static str> {
        vec![
            "bd-thd-branch",
            "process",
            "/disc",
            "00800",
            "--output-dir",
            "output",
        ]
    }

    #[test]
    fn process_help_documents_debug_and_validation_skip_flags() {
        let error = Cli::try_parse_from(["bd-thd-branch", "process", "--help"]).unwrap_err();
        let help = error.to_string();
        assert!(help.contains("--debug"), "process help must list --debug");
        assert!(help.contains("--skip-output-file-validation"), "process help must list validation skip option");
        assert!(help.contains("Retain per-PlayItem"), "debug option should be described");
        assert!(help.contains("Skip final TrueHD parser/decoder validation"), "validation-skip option should be described: {help}");
    }

    #[test]
    fn timings_command_accepts_explicit_playlist_and_output_directory() {
        let cli = Cli::try_parse_from([
            "bd-thd-branch", "timings", "/disc", "00800", "--output-dir", "timing-output",
        ]).unwrap();
        match cli.command {
            Command::Timings { disc_root, playlist, output_dir, pes_prefix } => {
                assert_eq!(disc_root, PathBuf::from("/disc"));
                assert_eq!(playlist, PathBuf::from("00800"));
                assert_eq!(output_dir, PathBuf::from("timing-output"));
                assert_eq!(pes_prefix, 0);
            }
            _ => panic!("expected timings command"),
        }
    }

    #[test]
    fn process_requires_audio_layout() {
        let error = Cli::try_parse_from(process_args()).unwrap_err();
        assert!(error.to_string().contains("--audio-layout"));
    }

    #[test]
    fn process_accepts_each_audio_layout() {
        for layout in ["separate", "interleaved", "both"] {
            let mut args = process_args();
            args.extend(["--audio-layout", layout]);
            let cli = Cli::try_parse_from(args).unwrap();
            match cli.command {
                Command::Process { audio_layout, .. } => assert_eq!(audio_layout, layout),
                _ => panic!("expected process command"),
            }
        }
    }

    #[test]
    fn output_validation_is_default_and_independent_of_debug() {
        let mut args = process_args();
        args.extend(["--audio-layout", "separate"]);
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Command::Process { debug, skip_output_file_validation, .. } => {
                assert!(!debug);
                assert!(!skip_output_file_validation);
            }
            _ => panic!("expected process command"),
        }

        let mut args = process_args();
        args.extend(["--audio-layout", "separate", "--skip-output-file-validation"]);
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Command::Process { debug, skip_output_file_validation, .. } => {
                assert!(!debug);
                assert!(skip_output_file_validation);
            }
            _ => panic!("expected process command"),
        }
    }
}


/// Resolve a playlist identifier, filename, or explicit path.
fn resolve_playlist_argument(disc_root: &std::path::Path, playlist: &std::path::Path) -> PathBuf {
    let raw = playlist.to_string_lossy();
    if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
        return disc_root.join("BDMV").join("PLAYLIST").join(format!("{raw}.mpls"));
    }
    if playlist.extension().is_none() {
        return playlist.with_extension("mpls");
    }
    playlist.to_path_buf()
}

fn parse_pid(s: &str) -> Result<u16, String> {
    let v = if let Some(hex) = s.strip_prefix("0x") { u16::from_str_radix(hex, 16) } else { s.parse::<u16>() };
    v.map_err(|e| format!("invalid PID: {e}"))
}

fn main() {
    if let Err(e) = run() { eprintln!("error: {e:#}"); std::process::exit(2); }
}

fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Analyse { playlist, json } => {
            let p = load_mpls(&playlist)?;
            if let Some(path) = json { write_json(&p, &path)?; }
            else {
                println!("MPLS version: {}", p.version);
                println!("PlayItems: {}", p.items.len());
                for i in &p.items {
                    println!("{:03} clip={} codec={} stc={} in={} out={} duration={} ticks(90k) connection={} multi-angle={}",
                        i.index, i.clip_id, i.codec_id, i.stc_id, i.in_time_45khz,
                        i.out_time_45khz, i.duration_90khz, i.connection_condition, i.is_multi_angle);
                }
            }
        }
        Command::Scan { disc_root, playlist, json } => {
            let playlist = resolve_playlist_argument(&disc_root, &playlist);
            let report = scan_disc_folder(&disc_root, &playlist)?;
            println!("Selected playlist: {}", report.playlist_path);
            println!("PlayItems: {}; unique clips: {}", report.play_item_count, report.unique_clip_count);
            println!("Missing M2TS files: {}; missing CLPI files: {}", report.missing_stream_count, report.missing_clpi_count);
            for item in &report.items {
                println!("{:03} clip={} stream={}{} clpi={}{} in={} out={} connection={}",
                    item.index, item.clip_id,
                    if item.stream_exists { "present" } else { "MISSING" },
                    item.stream_bytes.map(|n| format!(" ({} bytes)", n)).unwrap_or_default(),
                    if item.clpi_exists { "present" } else { "MISSING" },
                    item.clpi_bytes.map(|n| format!(" ({} bytes)", n)).unwrap_or_default(),
                    item.in_time_45khz, item.out_time_45khz, item.connection_condition);
                println!("    playlist TrueHD PIDs: {:?}; CLPI TrueHD PIDs: {:?}; matched: {:?}",
                    item.playlist_truehd_pids, item.clpi_truehd_pids, item.matched_truehd_pids);
                println!("    ATC start SPN: {:?}; STC SPN range: {:?}..{:?}; STC time range: {:?}; CPI EP_map streams (PID/type/coarse/fine): {:?}",
                    item.atc_start_spn, item.stc_start_spn, item.stc_end_spn, item.stc_presentation_range_45khz, item.ep_map_streams);
                for lookup in &item.truehd_ep_lookups {
                    println!("    PID 0x{:04x} EP_map type={} seek points at/before IN/OUT: in={:?} out={:?}",
                        lookup.pid, lookup.ep_stream_type, lookup.in_access_point, lookup.out_access_point);
                }
                if let Some(error) = &item.ep_map_error {
                    println!("    EP_map resolution warning: {error}");
                }
                if let Some(error) = &item.clpi_error {
                    println!("    CLPI parse warning: {error}");
                }
            }
            if let Some(path) = json { write_json(&report, &path)?; }
        }
        Command::Inspect { input, presentation, json } => {
            let report = inspect_file(&input, presentation).with_context(|| format!("inspecting {}", input.display()))?;
            if let Some(path) = json { write_json(&report, &path)?; }
            else {
                println!("Input: {}", report.input);
                println!("Access units: {}", report.access_units.len());
                println!("Decoded samples: {}", report.total_decoded_samples);
                println!("Sample rate: {:?}", report.sample_rate);
                println!("Parse errors: {}; decode errors: {}", report.parse_errors, report.decode_errors);
                println!("Branch points: {}", report.branches.len());
                for b in &report.branches {
                    println!("branch AU={} byte={} sample={} advance={} valid={} failed={:?}",
                        b.au_index, b.byte_offset, b.sample_position, b.decoder_advance, b.valid, b.failed_conditions);
                }
            }
            anyhow::ensure!(report.parse_errors == 0 && report.decode_errors == 0,
                "TrueHD stream had parse/decode errors; see JSON report for details");
        }
        Command::InspectMixed { input, json } => {
            let bytes = fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let report = inspect_mixed_payload(&bytes);
            let crc_valid_ac3 = report.ac3_candidates.iter().filter(|frame| frame.crc_valid()).count();
            println!("TrueHD access units: {}; AC-3 candidates: {} (CRC-valid: {}); extractor errors: {}; parse errors: {}; decode errors: {}",
                report.truehd_access_units.len(), report.ac3_candidates.len(), crc_valid_ac3,
                report.extractor_errors, report.truehd_parse_errors, report.truehd_decode_errors);
            println!("{}", report.note);
            if let Some(path) = json { write_json(&report, &path)?; }
        }
        Command::SplitClip { input, output_dir, pes_report, item_report, play_item_index, connection_condition, in_time_45khz, out_time_45khz, json } => {
            let bytes = fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let pes_report_path = if let Some(path) = pes_report {
                anyhow::ensure!(path.is_file(), "PES report does not exist: {}", path.display());
                Some(path)
            } else {
                let adjacent = input.with_extension("pes.json");
                adjacent.is_file().then_some(adjacent)
            };
            let pes_segments: Vec<PesSegment> = if let Some(report_path) = &pes_report_path {
                let report_bytes = fs::read(report_path)
                    .with_context(|| format!("reading {}", report_path.display()))?;
                let report: bd_thd_branch::DemuxReport = serde_json::from_slice(&report_bytes)
                    .with_context(|| format!("parsing {}", report_path.display()))?;
                report.pes_segments
            } else {
                Vec::new()
            };
            let item_report_path = if let Some(path) = item_report {
                anyhow::ensure!(path.is_file(), "PlayItem report does not exist: {}", path.display());
                Some(path)
            } else {
                let adjacent = input.with_extension("item.json");
                adjacent.is_file().then_some(adjacent)
            };
            let item_metadata: Option<serde_json::Value> = if let Some(path) = &item_report_path {
                let metadata_bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
                Some(serde_json::from_slice(&metadata_bytes)
                    .with_context(|| format!("parsing {}", path.display()))?)
            } else {
                None
            };
            let metadata_u64 = |key: &str| item_metadata.as_ref()
                .and_then(|value| value.get(key))
                .and_then(serde_json::Value::as_u64);
            let metadata_index = metadata_u64("play_item_index").and_then(|value| usize::try_from(value).ok());
            let metadata_connection = metadata_u64("connection_condition").and_then(|value| u8::try_from(value).ok());
            let effective_in = in_time_45khz.or_else(|| metadata_u64("in_time_45khz"));
            let effective_out = out_time_45khz.or_else(|| metadata_u64("out_time_45khz"));
            anyhow::ensure!(effective_in.is_some() == effective_out.is_some(),
                "supply both --in-time-45khz and --out-time-45khz, or use an extract-generated .item.json report");
            let effective_connection = connection_condition.or(metadata_connection);
            let split = split_mixed_clip(&bytes, &pes_segments)
                .with_context(|| format!("splitting mixed elementary payload {}", input.display()))?;
            fs::create_dir_all(&output_dir)
                .with_context(|| format!("creating output directory {}", output_dir.display()))?;
            let source_path = input.canonicalize().with_context(|| format!("resolving source path {}", input.display()))?;
            let stem = input.file_stem().and_then(|value| value.to_str()).unwrap_or("clip");
            let play_item_index = play_item_index.or(metadata_index).or_else(|| stem.split('-').next().and_then(|value| value.parse::<usize>().ok()));
            let truehd_output = output_dir.join(format!("{stem}.thd"));
            fs::write(&truehd_output, &split.truehd_bytes)
                .with_context(|| format!("writing {}", truehd_output.display()))?;
            let ac3_output = if split.ac3_bytes.is_empty() {
                None
            } else {
                let path = output_dir.join(format!("{stem}.ac3"));
                fs::write(&path, &split.ac3_bytes)
                    .with_context(|| format!("writing {}", path.display()))?;
                Some(path)
            };
            let (mut truehd_timeline, mut ac3_timeline, timeline_errors) =
                if let (Some(in_time), Some(out_time)) = (effective_in, effective_out) {
                    let truehd = truehd_timeline_from_frames(
                        stem, in_time, out_time, &split.report.truehd_access_units,
                    ).and_then(|timeline| trim_playitem_timeline(&timeline));
                    let ac3 = ac3_timeline_from_frames(
                        stem, in_time, out_time, &split.report.ac3_frames,
                    ).and_then(|timeline| trim_playitem_timeline(&timeline));
                    let mut errors = Vec::new();
                    if let Err(error) = &truehd { errors.push(format!("TrueHD timeline: {error:#}")); }
                    if let Err(error) = &ac3 { errors.push(format!("AC-3 timeline: {error:#}")); }
                    (truehd.ok(), ac3.ok(), errors)
                } else {
                    (None, None, Vec::new())
                };
            if let Some(timeline) = &mut truehd_timeline {
                timeline.source_path = Some(source_path.clone());
                timeline.play_item_index = play_item_index;
                timeline.connection_condition = effective_connection;
            }
            if let Some(timeline) = &mut ac3_timeline {
                timeline.source_path = Some(source_path.clone());
                timeline.play_item_index = play_item_index;
            }
            println!("Wrote per-clip TrueHD {} ({} bytes); AC-3: {}",
                truehd_output.display(), split.truehd_bytes.len(),
                ac3_output.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "no CRC-valid core frames found".to_string()));
            if let Some(path) = json {
                write_json(&serde_json::json!({
                    "input": input,
                    "truehd_output": truehd_output,
                    "ac3_output": ac3_output,
                    "pes_report": pes_report_path,
                    "item_report": item_report_path,
                    "split_report": split.report,
                    "truehd_timeline": truehd_timeline,
                    "ac3_timeline": ac3_timeline,
                    "timeline_errors": timeline_errors,
                    "warning": "per-clip split only; timeline objects are branch-planner inputs, not corrected playlist outputs"
                }), &path)?;
            }
        }
        Command::Plan { input, output, initial_excess_subticks } => {
            let bytes = fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let timelines: Vec<PlayItemAudioTimeline> = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing frame timelines from {}", input.display()))?;
            let plan = plan_playlist_frames(&timelines, initial_excess_subticks)?;
            write_json(&plan, &output)?;
            println!("Wrote branch plan for {} PlayItems and {} connections to {}",
                plan.play_items.len(), plan.connections.len(), output.display());
        }
        Command::Collect { codec, reports, output } => {
            let key = if codec == "truehd" { "truehd_timeline" } else { "ac3_timeline" };
            let mut timelines = Vec::with_capacity(reports.len());
            for report_path in &reports {
                let bytes = fs::read(report_path)
                    .with_context(|| format!("reading {}", report_path.display()))?;
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing {}", report_path.display()))?;
                let timeline_value = value.get(key).cloned()
                    .with_context(|| format!("{} has no {key} field", report_path.display()))?;
                anyhow::ensure!(!timeline_value.is_null(),
                    "{} has no usable {key}; inspect its timeline_errors", report_path.display());
                let timeline: PlayItemAudioTimeline = serde_json::from_value(timeline_value)
                    .with_context(|| format!("decoding {key} from {}", report_path.display()))?;
                timelines.push(timeline);
            }
            anyhow::ensure!(timelines.iter().all(|timeline| timeline.connection_condition.is_some()),
                "every split report must include connection_condition metadata (normally read from the adjacent .item.json)");
            anyhow::ensure!(timelines.iter().all(|timeline| timeline.play_item_index.is_some()),
                "every split report must include a PlayItem index (derived from extract filenames or --play-item-index)");
            timelines.sort_by_key(|timeline| timeline.play_item_index);
            for (index, timeline) in timelines.iter().enumerate() {
                anyhow::ensure!(timeline.play_item_index == Some(index + 1),
                    "missing, duplicate, or out-of-order PlayItem index; expected {} but got {:?}",
                    index + 1, timeline.play_item_index);
            }
            write_json(&timelines, &output)?;
            println!("Collected {} {} PlayItem timelines to {}",
                timelines.len(), codec, output.display());
        }
        Command::Assemble { timelines, plan, codec, output, json } => {
            let timeline_bytes = fs::read(&timelines)
                .with_context(|| format!("reading {}", timelines.display()))?;
            let timeline_items: Vec<PlayItemAudioTimeline> = serde_json::from_slice(&timeline_bytes)
                .with_context(|| format!("parsing {}", timelines.display()))?;
            let plan_bytes = fs::read(&plan).with_context(|| format!("reading {}", plan.display()))?;
            let selection: PlaylistFrameSelectionPlan = serde_json::from_slice(&plan_bytes)
                .with_context(|| format!("parsing {}", plan.display()))?;
            let assembled = assemble_selected_track(&timeline_items, &selection)?;
            let validation = if codec == "ac3" {
                let frames = find_ac3_candidates(&assembled.bytes, &[]);
                let mut cursor = 0usize;
                for frame in &frames {
                    anyhow::ensure!(frame.offset == cursor && frame.crc_valid(),
                        "assembled AC-3 stream has an invalid or non-contiguous frame at byte {}", frame.offset);
                    cursor += frame.header.frame_size_bytes;
                }
                anyhow::ensure!(cursor == assembled.bytes.len(),
                    "assembled AC-3 stream has {} unclassified trailing bytes",
                    assembled.bytes.len().saturating_sub(cursor));
                serde_json::json!({"ac3_crc_valid": true, "ac3_frames": frames.len()})
            } else {
                let report = inspect_truehd(&assembled.bytes, &output.display().to_string(), 0)?;
                serde_json::json!({
                    "truehd_parse_errors": report.parse_errors,
                    "truehd_decode_errors": report.decode_errors,
                    "truehd_access_units": report.access_units.len(),
                    "warning": "TrueHD decoder/lossless-check warnings are reported, not repaired"
                })
            };
            fs::write(&output, &assembled.bytes)
                .with_context(|| format!("writing {}", output.display()))?;
            let recommended_sync_ms = assembled.report.initial_offset_90khz_subticks as f64
                / (90.0 * bd_thd_branch::PTS_SUBTICKS_PER_TICK as f64);
            println!("Wrote {} selected {} frames ({} bytes) to {}; recommended mkvmerge sync: {:.6} ms",
                assembled.report.selected_frame_count, codec, assembled.report.output_bytes,
                output.display(), recommended_sync_ms);
            if let Some(path) = json {
                write_json(&serde_json::json!({
                    "codec": codec,
                    "output": output,
                    "assembly": assembled.report,
                    "recommended_mkvmerge_sync_ms": recommended_sync_ms,
                    "validation": validation,
                    "warning": "candidate playlist track; real-disc PCM and player validation are still required"
                }), &path)?;
            }
        }
        Command::Demux { input, pid, pes_prefix, output, json } => {
            let bytes = fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let (es, report) = demux_pid(&bytes, pid, pes_prefix)?;
            fs::write(&output, es).with_context(|| format!("writing {}", output.display()))?;
            println!("Wrote {} PES packets from PID 0x{:04x}; {} elementary bytes; {} continuity errors; {} transport errors.", report.pes_packets, report.pid, report.elementary_bytes, report.continuity_errors, report.transport_errors);
            if let Some(path) = json { write_json(&report, &path)?; }
        }
        Command::Extract { disc_root, playlist, output_dir, pes_prefix, json } => {
            let scan = scan_disc_folder(&disc_root, &playlist)?;
            fs::create_dir_all(&output_dir)
                .with_context(|| format!("creating output directory {}", output_dir.display()))?;
            let mut extracted = Vec::new();
            for item in &scan.items {
                anyhow::ensure!(item.stream_exists,
                    "PlayItem {} references missing M2TS file {}", item.index, item.stream_path);
                anyhow::ensure!(item.matched_truehd_pids.len() == 1,
                    "PlayItem {} clip {} has {} corroborated TrueHD PIDs; refusing to guess",
                    item.index, item.clip_id, item.matched_truehd_pids.len());
                let pid = item.matched_truehd_pids[0];
                let bytes = fs::read(&item.stream_path)
                    .with_context(|| format!("reading {}", item.stream_path))?;
                let (es, report) = demux_pid(&bytes, pid, pes_prefix)
                    .with_context(|| format!("extracting PID 0x{pid:04x} from PlayItem {} clip {}",
                        item.index, item.clip_id))?;
                let mixed = inspect_mixed_payload_with_pts(&es, &report.pes_segments);
                let output = output_dir.join(format!("{:03}-clip-{}-pid-{:04x}.es",
                    item.index, item.clip_id, pid));
                let pes_report_path = output.with_extension("pes.json");
                write_json(&report, &pes_report_path)?;
                let item_report_path = output.with_extension("item.json");
                write_json(&serde_json::json!({
                    "play_item_index": item.index,
                    "clip_id": item.clip_id,
                    "connection_condition": item.connection_condition,
                    "in_time_45khz": item.in_time_45khz,
                    "out_time_45khz": item.out_time_45khz
                }), &item_report_path)?;
                fs::write(&output, &es)
                    .with_context(|| format!("writing {}", output.display()))?;
                let split_report_path = output.with_extension("split.json");
                let split_status = match split_mixed_clip(&es, &report.pes_segments) {
                    Ok(split) => {
                        let stem = output.file_stem().and_then(|value| value.to_str()).unwrap_or("clip");
                        let truehd_output = output_dir.join(format!("{stem}.thd"));
                        fs::write(&truehd_output, &split.truehd_bytes)?;
                        let ac3_output = if split.ac3_bytes.is_empty() {
                            None
                        } else {
                            let path = output_dir.join(format!("{stem}.ac3"));
                            fs::write(&path, &split.ac3_bytes)?;
                            Some(path)
                        };
                        let source_path = output.canonicalize()?;
                        let truehd_timeline = truehd_timeline_from_frames(
                            &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                            &split.report.truehd_access_units,
                        ).and_then(|timeline| trim_playitem_timeline(&timeline));
                        let ac3_timeline = ac3_timeline_from_frames(
                            &item.clip_id, item.in_time_45khz, item.out_time_45khz,
                            &split.report.ac3_frames,
                        ).and_then(|timeline| trim_playitem_timeline(&timeline));
                        let mut timeline_errors = Vec::new();
                        if let Err(error) = &truehd_timeline { timeline_errors.push(format!("TrueHD: {error:#}")); }
                        if let Err(error) = &ac3_timeline { timeline_errors.push(format!("AC-3: {error:#}")); }
                        let mut truehd_timeline = truehd_timeline.ok();
                        let mut ac3_timeline = ac3_timeline.ok();
                        if let Some(timeline) = &mut truehd_timeline {
                            timeline.source_path = Some(source_path.clone());
                            timeline.play_item_index = Some(item.index);
                            timeline.connection_condition = Some(item.connection_condition);
                        }
                        if let Some(timeline) = &mut ac3_timeline {
                            timeline.source_path = Some(source_path);
                            timeline.play_item_index = Some(item.index);
                            timeline.connection_condition = Some(item.connection_condition);
                        }
                        let split_report = serde_json::json!({
                            "input": output,
                            "truehd_output": truehd_output,
                            "ac3_output": ac3_output,
                            "split_report": split.report,
                            "truehd_timeline": truehd_timeline,
                            "ac3_timeline": ac3_timeline,
                            "timeline_errors": timeline_errors,
                            "warning": "per-clip split and timing only; playlist branch selection has not yet been applied"
                        });
                        write_json(&split_report, &split_report_path)?;
                        serde_json::json!({"split_report": split_report_path, "split_error": null})
                    }
                    Err(error) => {
                        let split_report = serde_json::json!({
                            "input": output,
                            "truehd_timeline": null,
                            "ac3_timeline": null,
                            "split_error": format!("{error:#}"),
                            "warning": "mixed stream could not be safely separated; no per-clip THD/AC3 output was written"
                        });
                        write_json(&split_report, &split_report_path)?;
                        serde_json::json!({"split_report": split_report_path, "split_error": format!("{error:#}")})
                    }
                };
                println!("PlayItem {} clip {} PID 0x{:04x}: {} PES packets, {} bytes -> {}",
                    item.index, item.clip_id, pid, report.pes_packets,
                    report.elementary_bytes, output.display());
                extracted.push(serde_json::json!({
                    "play_item": item.index, "clip_id": item.clip_id, "pid": pid,
                    "output": output, "pes_report": pes_report_path, "item_report": item_report_path,
                    "split": split_status, "demux": report,
                    "playlist_in_45khz": item.in_time_45khz,
                    "playlist_out_45khz": item.out_time_45khz,
                    "mixed_audio_inspection": mixed,
                    "note": "full clip combined elementary payload; not trimmed to PlayItem timestamps; .es does not claim pure TrueHD"
                }));
            }
            if let Some(path) = json { write_json(&extracted, &path)?; }
        }
        Command::Timings { disc_root, playlist, output_dir, pes_prefix } => {
            let playlist = resolve_playlist_argument(&disc_root, &playlist);
            let report = build_playlist_timing_diagnostics(&disc_root, &playlist, &output_dir, pes_prefix)?;
            println!("Timing diagnostics complete: {} PlayItems, {} TrueHD AUs, {} AC-3 frames.",
                report.play_item_count, report.truehd_access_unit_count, report.ac3_frame_count);
            println!("TrueHD extractor errors: {}; parser errors: {}; decoder errors: {}.",
                report.truehd_extractor_errors, report.truehd_parse_errors, report.truehd_decode_errors);
            println!("Video timing JSON: {}", report.video_timing_json);
            println!("Video boundary CSV: {}", report.video_timing_boundaries_csv);
            println!("Video PES timing CSV: {}", report.video_timing_pes_csv);
            println!("Video access-unit timing CSV: {}", report.video_timing_access_units_csv);
            println!("Audio timing JSON: {}", report.audio_timing_json);
            println!("Audio timing CSV: {}", report.audio_timing_csv);
            println!("TrueHD branch timing JSON: {}", report.truehd_branch_timing_json);
            println!("TrueHD branch timing CSV: {}", report.truehd_branch_timing_csv);
            println!("TrueHD PCM boundary JSON: {}", report.truehd_pcm_boundary_json);
            println!("TrueHD internal timing JSON: {}", report.truehd_internal_timing_json);
            println!("TrueHD internal timing CSV: {}", report.truehd_internal_timing_csv);
            println!("TrueHD internal boundary CSV: {}", report.truehd_internal_boundaries_csv);
            println!("AV boundary JSON: {}", report.av_boundaries_json);
            println!("No per-clip .es/.thd/.ac3 files or playlist output tracks were created.");
        }
        Command::Process { disc_root, playlist, output_dir, audio_layout, debug, skip_output_file_validation, pes_prefix, json } => {
            let playlist = resolve_playlist_argument(&disc_root, &playlist);
            let report = build_playlist_candidates(
                &disc_root, &playlist, &output_dir, pes_prefix, &audio_layout, debug, skip_output_file_validation,
            )?;
            let report_path = json.or_else(|| debug.then(|| output_dir.join("build-report.json")));
            if let Some(path) = &report_path {
                write_json(&report, path)?;
            }
            println!("Audio layout: {}", report.audio_layout);
            println!("Audio change audit (JSON): {}", report.audio_audit_json);
            println!("Audio change audit (CSV): {}", report.audio_audit_csv);
            println!("Audio AU timing diagnostics (JSON): {}", report.audio_timing_json);
            println!("Audio AU timing diagnostics (CSV): {}", report.audio_timing_csv);
            println!("TrueHD branch timing audit (JSON): {}", report.truehd_branch_timing_json);
            println!("TrueHD branch timing audit (CSV): {}", report.truehd_branch_timing_csv);
            println!("TrueHD internal timing (JSON): {}", report.truehd_internal_timing_json);
            println!("TrueHD internal timing (CSV): {}", report.truehd_internal_timing_csv);
            println!("TrueHD internal boundary timing (CSV): {}", report.truehd_internal_boundaries_csv);
            println!("Video timing audit (JSON): {}", report.video_timing_json);
            println!("Video boundary audit (CSV): {}", report.video_timing_csv);
            println!("Video PES timing audit (CSV): {}", report.video_timing_pes_csv);
            println!("AV boundary timing report (JSON): {}", report.av_timing_json);
            if !report.video_timing_pes_csv.is_empty() {
                println!("Detailed video PES timing (CSV): {}", report.video_timing_pes_csv);
            }
            if !report.video_timing_access_units_csv.is_empty() {
                println!("Detailed video access-unit timing (CSV): {}", report.video_timing_access_units_csv);
            }
            if !report.audio_timing_csv.is_empty() {
                println!("Detailed audio AU timing (CSV): {}", report.audio_timing_csv);
            }
            for item in &report.play_items {
                let video = &item.video;
                println!("Video PI {:03} clip={} status={} selected_pictures={:?} timestamped_PES={:?} whole_M2TS_TS_packets={:?} video_PES={:?} video_AUs={:?} average_rate={:?} median_picture_interval_subticks={:?} first_picture_pts_subticks={:?} last_picture_pts_subticks={:?}",
                    video.play_item_index, video.clip_id, video.status, video.selected_picture_count,
                    video.selected_timestamped_video_pes_count, video.whole_clip_ts_packet_count,
                    video.whole_clip_video_pes_count, video.whole_clip_video_access_unit_count, video.frame_rate,
                    video.median_picture_interval_90khz_subticks, video.first_picture_pts_clip_90khz_subticks,
                    video.last_picture_pts_clip_90khz_subticks);
            }
            for boundary in &report.video_timing.boundaries {
                println!("Video boundary PI {}->{} natural_picture_gap_overlap_subticks={:?} playlist_OUT_to_incoming_picture_gap_subticks={:?}",
                    boundary.outgoing_play_item, boundary.incoming_play_item,
                    boundary.gap_overlap_90khz_subticks, boundary.playlist_boundary_gap_90khz_subticks);
            }
            if let Some(path) = &report.truehd_output {
                println!("Wrote candidate TrueHD track: {path}");
            }
            if let Some(path) = &report.ac3_output {
                println!("Wrote candidate AC-3 track: {path}");
            }
            if let Some(path) = &report.interleaved_output {
                println!("Wrote interleaved TrueHD/AC-3 track: {path}");
            }
            if let Some(path) = &report.truehd_timecodes { println!("TrueHD MKV v2 timecodes: {path}"); }
            if let Some(path) = &report.ac3_timecodes { println!("AC-3 MKV v2 timecodes: {path}"); }
            if let Some(path) = &report.interleaved_timecodes { println!("Interleaved MKV v2 timecodes: {path}"); }
            if report.debug_files_retained {
                println!("Per-PlayItem diagnostic files retained in {}", output_dir.display());
            } else {
                println!("Per-PlayItem diagnostic files suppressed (use --debug to retain them).");
            }
            if let Some(path) = report_path {
                println!("Build report: {}", path.display());
            }
            if let Some(check) = &report.ac3_decode_check {
                println!("AC-3 decode validation: {}", check.status);
                if let Some(detail) = &check.detail { println!("AC-3 decoder detail: {detail}"); }
            }
            println!("TrueHD timeline continuity: {} ({} frames, {} gaps, {} overlaps)",
                report.truehd_timeline_continuity.status, report.truehd_timeline_continuity.frame_count,
                report.truehd_timeline_continuity.gap_count, report.truehd_timeline_continuity.overlap_count);
            if let Some(check) = &report.ac3_timeline_continuity {
                println!("AC-3 timeline continuity: {} ({} frames, {} gaps, {} overlaps)",
                    check.status, check.frame_count, check.gap_count, check.overlap_count);
            }
            if let Some(check) = &report.interleaved_timeline_continuity {
                println!("Interleaved timestamp ordering: {} ({} frames)", check.status, check.frame_count);
            }
            if report.truehd_inspection_performed {
                println!("TrueHD inspection: performed");
                println!("TrueHD parser errors: {}; decoder/audit errors: {}",
                    report.truehd_parse_errors.unwrap_or(0), report.truehd_decode_errors.unwrap_or(0));
                println!("TrueHD lossless checks: {}; remaining mismatches: {}",
                    report.truehd_lossless_check_count.unwrap_or(0),
                    report.truehd_lossless_check_mismatch_count.unwrap_or(0));
                if let Some(repaired) = report.truehd_restart_headers_repaired {
                    println!("TrueHD restart headers repaired: {repaired} ({} substream integrity recalculations; {} mismatches before repair)",
                        report.truehd_substreams_reintegrity_updated.unwrap_or(0),
                        report.truehd_lossless_check_mismatches_before_repair.unwrap_or(0));
                }
                if let Some(elapsed_ms) = report.truehd_validation_elapsed_ms {
                    println!("TrueHD incremental validation time: {elapsed_ms} ms");
                }
            } else {
                println!("TrueHD output validation: skipped (--skip-output-file-validation was supplied).");
            }
            println!("mkvmerge command: {}", report.mkvmerge_command);
        }
    }
    Ok(())
}
