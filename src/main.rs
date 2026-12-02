use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use bd_thd_branch::{build_playlist_candidates, build_playlist_timing_diagnostics};

#[derive(Debug, Parser)]
#[command(
    name = "bd-thd-branch",
    version,
    about = "Reconstruct playlist-level TrueHD/AC-3 audio from Blu-ray seamless branching"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generate detailed audio, video, TrueHD-clock and AV timing reports without writing audio tracks.
    ///
    /// Example: bd-thd-branch generate-timings DISC 00800 --output-dir timing-output
    GenerateTimings {
        /// Root of the extracted BDMV folder/disc.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path (never auto-selected).
        playlist: PathBuf,
        /// Destination directory for timing JSON/CSV reports.
        #[arg(short, long)]
        output_dir: PathBuf,
    },
    /// Reconstruct playlist-level TrueHD/AC-3 audio using decoded-PCM duplicate detection.
    ///
    /// TrueHD duplicate AUs are removed only when their PCM matches at a PlayItem
    /// boundary and the removed AU is not a major-sync AU. Audio timestamps are
    /// not recalculated. Output validation and targeted lossless-check repair run
    /// by default; --skip-output-file-validation opts out of both.
    ///
    /// Example: bd-thd-branch process DISC 00800 --output-dir audio-output --audio-layout separate
    Process {
        /// Root of the extracted BDMV folder/disc.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path (never auto-selected).
        playlist: PathBuf,
        /// Destination directory for final audio elementary streams.
        #[arg(short, long)]
        output_dir: PathBuf,
        /// Output layout: separate TrueHD/AC-3 tracks, timestamp-interleaved stream, or both.
        #[arg(long, value_parser = ["separate", "interleaved", "both"])]
        audio_layout: String,
        /// Skip final TrueHD parser/decoder validation, lossless-check repair, and post-repair validation.
        #[arg(long)]
        skip_output_file_validation: bool,
    },
}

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

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(2);
    }
}

fn run() -> Result<()> {
    match Cli::parse().command {
        Command::GenerateTimings { disc_root, playlist, output_dir } => {
            let playlist = resolve_playlist_argument(&disc_root, &playlist);
            let report = build_playlist_timing_diagnostics(&disc_root, &playlist, &output_dir, 0)
                .with_context(|| format!("generating timing diagnostics for {}", playlist.display()))?;
            println!("Timing diagnostics complete: {} PlayItems, {} TrueHD AUs, {} AC-3 frames.",
                report.play_item_count, report.truehd_access_unit_count, report.ac3_frame_count);
            println!("TrueHD extractor errors: {}; parser errors: {}; decoder errors: {}.",
                report.truehd_extractor_errors, report.truehd_parse_errors, report.truehd_decode_errors);
            println!("Timing reports written to {}", output_dir.display());
            println!("Video: {}, {}", report.video_timing_json, report.video_timing_boundaries_csv);
            println!("Audio: {}, {}", report.audio_timing_json, report.audio_timing_csv);
            println!("TrueHD branches: {}, {}", report.truehd_branch_timing_json, report.truehd_branch_timing_csv);
            println!("TrueHD PCM boundaries: {}", report.truehd_pcm_boundary_json);
            println!("TrueHD internal clocks: {}, {}, {}",
                report.truehd_internal_timing_json, report.truehd_internal_timing_csv,
                report.truehd_internal_boundaries_csv);
            println!("AV boundaries: {}", report.av_boundaries_json);
            println!("No audio output tracks were created.");
        }
        Command::Process { disc_root, playlist, output_dir, audio_layout, skip_output_file_validation } => {
            let playlist = resolve_playlist_argument(&disc_root, &playlist);
            let report = build_playlist_candidates(
                &disc_root, &playlist, &output_dir, 0, &audio_layout, false,
                skip_output_file_validation,
            ).with_context(|| format!("processing playlist {}", playlist.display()))?;

            println!("Audio layout: {}", report.audio_layout);
            println!("Removed {} PCM-matching duplicate TrueHD AUs.", report.duplicate_truehd_aus_removed);
            if let Some(path) = &report.truehd_output {
                println!("Wrote TrueHD track: {path}");
            }
            if let Some(path) = &report.ac3_output {
                println!("Wrote AC-3 track: {path}");
            }
            if let Some(path) = &report.interleaved_output {
                println!("Wrote interleaved TrueHD/AC-3 track: {path}");
            }
            if report.truehd_inspection_performed {
                println!("TrueHD output validation: passed");
                println!("TrueHD lossless checks: {}; mismatches remaining: {}",
                    report.truehd_lossless_check_count.unwrap_or(0),
                    report.truehd_lossless_check_mismatch_count.unwrap_or(0));
                if let Some(repaired) = report.truehd_restart_headers_repaired {
                    println!("TrueHD restart headers repaired: {repaired}; substream integrity fields recalculated: {}",
                        report.truehd_substreams_reintegrity_updated.unwrap_or(0));
                }
            } else {
                println!("TrueHD output validation and lossless-check repair were skipped.");
            }
            if let Some(check) = &report.ac3_decode_check {
                println!("AC-3 decode validation: {}", check.status);
                if let Some(detail) = &check.detail {
                    println!("{detail}");
                }
            }
            println!("Processing complete. Timing reports are generated separately with generate-timings.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn exposes_only_process_and_generate_timings() {
        let help = Cli::try_parse_from(["bd-thd-branch", "--help"]).unwrap_err().to_string();
        assert!(help.contains("process"));
        assert!(help.contains("generate-timings"));
        for removed in ["analyse", "scan", "inspect", "split-clip", "plan", "collect", "assemble", "demux", "extract"] {
            assert!(!help.contains(removed), "removed command {removed} remains in CLI help");
        }
    }

    #[test]
    fn process_requires_audio_layout() {
        let error = Cli::try_parse_from([
            "bd-thd-branch", "process", "/disc", "00800", "--output-dir", "out",
        ]).unwrap_err();
        assert!(error.to_string().contains("--audio-layout"));
    }

    #[test]
    fn process_retains_validation_skip_flag_and_defaults_to_validation() {
        let args = ["bd-thd-branch", "process", "/disc", "00800",
            "--output-dir", "out", "--audio-layout", "separate"];
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Command::Process { skip_output_file_validation, .. } => assert!(!skip_output_file_validation),
            _ => panic!("expected process command"),
        }
        let cli = Cli::try_parse_from([
            "bd-thd-branch", "process", "/disc", "00800", "--output-dir", "out",
            "--audio-layout", "separate", "--skip-output-file-validation",
        ]).unwrap();
        match cli.command {
            Command::Process { skip_output_file_validation, .. } => assert!(skip_output_file_validation),
            _ => panic!("expected process command"),
        }
    }

    #[test]
    fn generate_timings_accepts_playlist_and_output_directory() {
        let cli = Cli::try_parse_from([
            "bd-thd-branch", "generate-timings", "/disc", "00800",
            "--output-dir", "timings",
        ]).unwrap();
        match cli.command {
            Command::GenerateTimings { disc_root, playlist, output_dir } => {
                assert_eq!(disc_root, PathBuf::from("/disc"));
                assert_eq!(playlist, PathBuf::from("00800"));
                assert_eq!(output_dir, PathBuf::from("timings"));
            }
            _ => panic!("expected generate-timings command"),
        }
    }
}
