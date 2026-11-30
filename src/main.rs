use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{fs, path::PathBuf};

use bd_thd_branch::{inspect_file, load_mpls, write_json};

#[derive(Debug, Parser)]
#[command(name = "bd-thd-branch", version, about = "Blu-ray MPLS and TrueHD seamless-branch diagnostics")]
struct Cli { #[command(subcommand)] command: Command }

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse and report the primary PlayItem sequence from an MPLS playlist.
    Analyse { playlist: PathBuf, #[arg(long)] json: Option<PathBuf> },
    /// Parse and report an extracted TrueHD elementary stream (.thd/.truehd).
    Inspect { input: PathBuf, #[arg(long, default_value_t = 0)] presentation: usize, #[arg(long)] json: Option<PathBuf> },
    /// Build a conventional TrueHD stream. Disabled until branch-aware AU selection is proven.
    Build { playlist: PathBuf, #[arg(long)] plan: Option<PathBuf>, #[arg(short, long)] output: PathBuf },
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
        Command::Build { playlist: _, plan: _, output } => {
            let _ = output;
            anyhow::bail!("build is intentionally unavailable: no playlist-aware AU selection and validated TrueHD writer has been implemented; no output was created");
        }
    }
    Ok(())
}
