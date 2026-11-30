use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{fs, path::PathBuf};

use bd_thd_branch::{require_build_support, BranchPlan};

#[derive(Debug, Parser)]
#[command(name = "bd-thd-branch", version, about = "Analyse Blu-ray playlists for TrueHD seamless-branch audio handling")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect an MPLS playlist (parser integration is not yet implemented).
    Analyse { playlist: PathBuf },
    /// Create a branch plan (requires the future MPLS/CLPI/M2TS readers).
    Plan {
        playlist: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Validate plan structure and explicit AU decisions.
    ValidatePlan { plan: PathBuf },
    /// Build a corrected TrueHD elementary stream (currently disabled).
    Build {
        playlist: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(2);
    }
}

fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Analyse { playlist } => {
            anyhow::ensure!(playlist.is_file(), "playlist does not exist: {}", playlist.display());
            anyhow::bail!("MPLS/CLPI parsing is not implemented yet; no playlist analysis was performed");
        }
        Command::Plan { playlist, output: _ } => {
            anyhow::ensure!(playlist.is_file(), "playlist does not exist: {}", playlist.display());
            anyhow::bail!("plan generation is not implemented until MPLS/CLPI parsing and AU extraction exist; no plan was written");
        }
        Command::ValidatePlan { plan } => {
            let raw = fs::read_to_string(&plan)
                .with_context(|| format!("reading {}", plan.display()))?;
            let parsed: BranchPlan = serde_json::from_str(&raw)
                .with_context(|| format!("parsing plan JSON {}", plan.display()))?;
            parsed.validate().context("plan validation failed")?;
            println!("Plan structure valid.");
            println!("{} PlayItems, {} access units, {} branch boundaries.",
                parsed.items.len(), parsed.access_units.len(), parsed.branches.len());
            println!("{} decoded samples retained by explicit Keep decisions.",
                parsed.retained_sample_count()?);
            println!("Note: structural validity is not TrueHD conformance or reference-PCM validation.");
        }
        Command::Build { playlist, plan, output } => {
            anyhow::ensure!(playlist.is_file(), "playlist does not exist: {}", playlist.display());
            anyhow::ensure!(plan.is_file(), "plan does not exist: {}", plan.display());
            let _ = output;
            require_build_support()?;
        }
    }
    Ok(())
}
