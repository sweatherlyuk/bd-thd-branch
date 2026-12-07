use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use bd_thd_branch::{
    build_playlist_candidates_with_strategy,
    build_playlist_timing_diagnostics_with_strategy_and_boundary_captures,
    extract_truehd_fragment,
    FrameMatchingStrategy,
};

#[derive(Debug, Parser)]
#[command(name="bd-thd-branch", version, about="Reconstruct TrueHD and AC-3 audio from Blu-ray seamless-branch playlists")]
struct Cli { #[command(subcommand)] command: Command }

#[derive(Debug, Subcommand)]
enum Command {
    /// Produce separate or interleaved playlist-level audio elementary streams.
    Process {
        /// Root of the extracted Blu-ray disc or BDMV folder.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path.
        playlist: PathBuf,
        /// Destination for final audio elementary streams.
        #[arg(short, long)]
        output_dir: PathBuf,
        /// Output layout: separate THD/AC3 tracks, interleaved stream, or both.
        #[arg(long, value_parser=["separate","interleaved","both"])]
        audio_layout: String,
        /// Mandatory boundary frame-matching algorithm.
        #[arg(long, value_parser=["pcm","output-timing"])]
        frame_matching: String,
        /// Skip final TrueHD parser/decoder validation and lossless-check repair.
        /// By default validation runs and safely repairable lossless checks are fixed.
        #[arg(long)]
        skip_output_file_validation: bool,
    },
    /// Diagnose source video, audio, internal-clock and A/V timing.
    Diagnose {
        /// Root of the extracted Blu-ray disc or BDMV folder.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path.
        playlist: PathBuf,
        /// Destination for diagnostic JSON/CSV reports.
        #[arg(short, long)]
        output_dir: PathBuf,
        /// Include compact TrueHD internal-clock records for the first/last two AUs at each PlayItem.
        #[arg(long, conflicts_with = "full_truehd_internal_timing")]
        truehd_internal_timing: bool,
        /// Include internal timing metadata for every TrueHD AU (very large and slow).
        #[arg(long)]
        full_truehd_internal_timing: bool,
        /// Write the all-frame audio-timing.csv (millions of rows on long playlists).
        #[arg(long)]
        full_audio_timing: bool,
        /// Independently decode each selected primary-video PID with FFmpeg and count
        /// displayed frames inside the exact MPLS IN/OUT interval (can be slow).
        #[arg(long)]
        decoder_video_validation: bool,
        /// Export AU-aligned raw TrueHD data for one or more joins (comma-separated outgoing PlayItem numbers).
        #[arg(long, value_delimiter = ',')]
        truehd_boundary_capture: Vec<usize>,
    },
    /// Extract small raw fragments and PES timing metadata for one selected TrueHD PlayItem.
    ExtractFragment {
        /// Root of the extracted Blu-ray disc or BDMV folder.
        disc_root: PathBuf,
        /// Explicit playlist number, MPLS filename, or path.
        playlist: PathBuf,
        /// One-based PlayItem number within the selected playlist.
        #[arg(long)]
        play_item: usize,
        /// Destination ZIP archive for the extracted fragments.
        #[arg(short, long)]
        output: PathBuf,
    },
}

fn resolve_playlist_argument(disc_root:&Path, playlist:&Path)->PathBuf {
    let raw=playlist.to_string_lossy();
    if !raw.is_empty() && raw.chars().all(|c|c.is_ascii_digit()) {
        return disc_root.join("BDMV").join("PLAYLIST").join(format!("{raw}.mpls"));
    }
    if playlist.extension().is_none() { return playlist.with_extension("mpls"); }
    playlist.to_path_buf()
}

fn parse_frame_matching_strategy(value: &str) -> FrameMatchingStrategy {
    match value {
        "pcm" => FrameMatchingStrategy::Pcm,
        "output-timing" => FrameMatchingStrategy::OutputTiming,
        _ => unreachable!("clap validates the frame-matching value"),
    }
}

fn frame_matching_label(strategy: FrameMatchingStrategy) -> &'static str {
    match strategy {
        FrameMatchingStrategy::Pcm => "pcm",
        FrameMatchingStrategy::OutputTiming => "output-timing",
    }
}

fn format_stream_length(subticks: Option<i64>) -> String {
    const SUBTICKS_PER_SECOND: i128 = 90_000 * 1_568;
    let Some(subticks) = subticks else { return "unavailable".to_owned(); };
    let millis = (i128::from(subticks).saturating_mul(1_000)
        + SUBTICKS_PER_SECOND / 2) / SUBTICKS_PER_SECOND;
    let total_seconds = millis / 1_000;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    let milliseconds = millis % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{milliseconds:03}")
}

fn main(){ if let Err(error)=run(){ eprintln!("error: {error:#}"); std::process::exit(2); } }

fn run()->Result<()> {
    match Cli::parse().command {
        Command::Process{disc_root,playlist,output_dir,audio_layout,frame_matching,skip_output_file_validation}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let strategy=parse_frame_matching_strategy(&frame_matching);
            println!("Frame matching strategy: {}",frame_matching_label(strategy));
            if strategy == FrameMatchingStrategy::OutputTiming {
                println!("WARNING: output-timing matching produces a TrueHD-only elementary stream. The requested --audio-layout is ignored; no AC-3 or interleaved output will be generated.");
            }
            let report=build_playlist_candidates_with_strategy(
                &disc_root,&playlist,&output_dir,&audio_layout,skip_output_file_validation,strategy,
            ).with_context(||format!("processing playlist {}",playlist.display()))?;
            println!("Playlist: {}",playlist.display());
            println!("PlayItems: {}",report.disc_scan.play_item_count);
            println!("Audio layout: {}",report.audio_layout);
            match strategy {
                FrameMatchingStrategy::Pcm => {
                    println!("Removed {} PCM-matching duplicate TrueHD AUs.",report.duplicate_truehd_aus_removed);
                    println!("Removed {} PCM-matching duplicate AC-3 frames.",report.duplicate_ac3_frames_removed);
                }
                FrameMatchingStrategy::OutputTiming => {
                    println!("TrueHD output-timing boundary comparisons: {}",report.output_timing_boundary_count);
                    println!("TrueHD boundaries with overlapping output intervals: {}",report.output_timing_overlap_boundary_count);
                    println!("TrueHD boundaries with exactly matching output intervals: {}",report.output_timing_exact_duplicate_boundary_count);
                    println!("TrueHD boundaries with disjoint output intervals: {}",report.output_timing_disjoint_boundary_count);
                    println!("Removed {} TrueHD AUs using output-timing matching.",report.duplicate_truehd_aus_removed);
                    println!("AC-3 output: not generated (output-timing matching is TrueHD-only).");
                }
            }
            if let Some(path)=&report.truehd_output {println!("TrueHD output: {path}");}
            if let Some(path)=&report.ac3_output {println!("AC-3 output: {path}");}
            if let Some(path)=&report.interleaved_output {println!("Interleaved output: {path}");}
            if report.output_file_validation_skipped { println!("TrueHD output validation: skipped by request"); }
            else if report.truehd_inspection_performed {
                println!("TrueHD parser errors: {}",report.truehd_parse_errors.unwrap_or(0));
                println!("TrueHD decoder errors: {}",report.truehd_decode_errors.unwrap_or(0));
                println!("Lossless checks: {} examined; {} mismatches before repair; {} after repair",
                    report.truehd_lossless_check_count.unwrap_or(0),
                    report.truehd_lossless_check_mismatches_before_repair.unwrap_or(0),
                    report.truehd_lossless_check_mismatch_count.unwrap_or(0));
                println!("Restart headers repaired: {}",report.truehd_restart_headers_repaired.unwrap_or(0));
            }
            if let Some(check)=&report.ac3_decode_check {
                println!("AC-3 decode validation: {}",check.status);
                if let Some(detail)=&check.detail {println!("{detail}");}
            }
            match report.final_video_frame_count {
                Some(count) => println!("Final video stream size: {count} frames (length {})",
                    format_stream_length(report.final_video_duration_90khz_subticks)),
                None => println!("Final video stream size: unavailable (length {})",
                    format_stream_length(report.final_video_duration_90khz_subticks)),
            }
            println!("Final TrueHD size: {} frames (length {})",
                report.final_truehd_frame_count,
                format_stream_length(report.final_truehd_duration_90khz_subticks));
            match report.final_ac3_frame_count {
                Some(count) => println!("Final AC-3 stream size: {count} frames (length {})",
                    format_stream_length(report.final_ac3_duration_90khz_subticks)),
                None => println!("Final AC-3 stream size: unavailable (length unavailable)"),
            }
            println!("{}",report.warning);
        }
        Command::ExtractFragment{disc_root,playlist,play_item,output}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let report=extract_truehd_fragment(&disc_root,&playlist,play_item,&output)
                .with_context(||format!("extracting TrueHD fragment for PlayItem {play_item} from {}",playlist.display()))?;
            println!("Playlist: {}",report.playlist_path);
            println!("PlayItem: {}",report.play_item);
            println!("Clip: {}",report.clip_id);
            println!("Source M2TS: {}",report.source_m2ts);
            println!("TrueHD PID: 0x{:04x}",report.truehd_pid);
            println!("Demultiplexed elementary stream: {} bytes across {} PES packets",report.elementary_stream_bytes,report.pes_packet_count);
            println!("Transport packet size: {} bytes",report.packet_size);
            println!("Continuity errors: {}; transport errors: {}",report.continuity_errors,report.transport_errors);
            println!("Fragment archive: {}",report.output_zip);
        }
        Command::Diagnose{disc_root,playlist,output_dir,truehd_internal_timing,full_truehd_internal_timing,full_audio_timing,decoder_video_validation,truehd_boundary_capture}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let include_truehd_internal_timing = truehd_internal_timing || full_truehd_internal_timing;
            let report=build_playlist_timing_diagnostics_with_strategy_and_boundary_captures(
                &disc_root,&playlist,&output_dir,include_truehd_internal_timing,
                full_truehd_internal_timing,full_audio_timing,decoder_video_validation,
                FrameMatchingStrategy::Pcm,&truehd_boundary_capture,
            ).with_context(||format!("diagnosing playlist {}",playlist.display()))?;
            println!("Playlist: {}",playlist.display());
            println!("PlayItems: {}",report.play_item_count);
            match report.video_extracted_frame_count {
                Some(count) => println!("Video frames extracted before MPLS IN/OUT trimming (native parser): {count} (estimated length {})",
                    format_stream_length(report.video_extracted_duration_90khz_subticks)),
                None => println!("Video frames extracted before MPLS IN/OUT trimming (native parser): unavailable (picture units are not confirmed as frames; estimated length {})",
                    format_stream_length(report.video_extracted_duration_90khz_subticks)),
            }
            match report.video_frame_count {
                Some(count) => println!("Video frames retained after MPLS IN/OUT trimming (native parser): {count} (length {})",
                    format_stream_length(report.video_selected_duration_90khz_subticks)),
                None => println!("Video frames retained after MPLS IN/OUT trimming (native parser): unavailable (incomplete picture timing); {} timestamp-anchored coded pictures counted (length {})",
                    report.video_timestamp_anchored_picture_count,
                    format_stream_length(report.video_selected_duration_90khz_subticks)),
            }
            match (report.video_decoder_frame_count, report.video_decoder_validation_status.as_str()) {
                (Some(count), "match") => println!("FFmpeg decoder cross-check: {count} selected frames (length {}; matches native parser)", format_stream_length(report.video_selected_duration_90khz_subticks)),
                (Some(count), "mismatch") => println!("WARNING: FFmpeg decoder counted {count} selected frames (length {}); this differs from the native parser count", format_stream_length(report.video_selected_duration_90khz_subticks)),
                (Some(count), _) => println!("FFmpeg decoder counted {count} selected frames (length {}); native parser count is incomplete", format_stream_length(report.video_selected_duration_90khz_subticks)),
                (None, "not_requested") => println!("FFmpeg decoder cross-check: not run (use --decoder-video-validation)"),
                (None, status) => println!("FFmpeg decoder cross-check: unavailable ({status})"),
            }
            println!("TrueHD access units extracted before MPLS IN/OUT trimming: {} (length {})",
                report.truehd_access_unit_count, format_stream_length(report.truehd_extracted_duration_90khz_subticks));
            println!("TrueHD access units retained after MPLS IN/OUT trimming: {} (length {})",
                report.truehd_trimmed_access_unit_count, format_stream_length(report.truehd_trimmed_duration_90khz_subticks));
            println!("AC-3 frames extracted before MPLS IN/OUT trimming: {} (length {})",
                report.ac3_frame_count, format_stream_length(report.ac3_extracted_duration_90khz_subticks));
            println!("AC-3 frames retained after MPLS IN/OUT trimming: {} (length {})",
                report.ac3_trimmed_frame_count, format_stream_length(report.ac3_trimmed_duration_90khz_subticks));
            let matching = &report.frame_matching_diagnostics;
            println!("Frame matching diagnostics (one shared source pass):");
            println!("  PCM / TrueHD: {} boundary comparisons; {} duplicate candidates; {} AUs removed; {} retained; {} inconclusive",
                matching.pcm_truehd.boundary_comparisons,
                matching.pcm_truehd.duplicate_candidates,
                matching.pcm_truehd.removed_outgoing_frames + matching.pcm_truehd.removed_incoming_frames,
                matching.pcm_truehd.retained_outgoing_frames + matching.pcm_truehd.retained_incoming_frames,
                matching.pcm_truehd.inconclusive_comparisons);
            println!("  PCM / AC-3: {} boundary comparisons; {} duplicate candidates; {} frames removed; {} retained; {} inconclusive",
                matching.pcm_ac3.boundary_comparisons,
                matching.pcm_ac3.duplicate_candidates,
                matching.pcm_ac3.removed_outgoing_frames + matching.pcm_ac3.removed_incoming_frames,
                matching.pcm_ac3.retained_outgoing_frames + matching.pcm_ac3.retained_incoming_frames,
                matching.pcm_ac3.inconclusive_comparisons);
            println!("  Output timing / TrueHD: {} comparisons; {} exact-interval candidates; {} partial overlaps; {} disjoint; {} inconclusive; {} AUs removed; {} retained",
                matching.output_timing_truehd.boundary_comparisons,
                matching.output_timing_truehd.duplicate_candidates,
                matching.output_timing_truehd.partial_overlaps,
                matching.output_timing_truehd.disjoint_intervals,
                matching.output_timing_truehd.inconclusive_comparisons,
                matching.output_timing_truehd.removed_outgoing_frames + matching.output_timing_truehd.removed_incoming_frames,
                matching.output_timing_truehd.retained_outgoing_frames + matching.output_timing_truehd.retained_incoming_frames);
            println!("  Output timing / AC-3: not applicable (TrueHD-specific clock)");
            println!("Frame-matching detail report: {}", report.frame_matching_json);
            println!("TrueHD extractor/parse/decode errors: {}/{}/{}",
                report.truehd_extractor_errors,report.truehd_parse_errors,report.truehd_decode_errors);
            println!("TrueHD extractor error details: {}", report.truehd_extractor_error_json);
            let prefix_bytes: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.leading_unanchored_bytes).sum();
            let prefix_aus: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.truehd_access_units_overlapping_prefix).sum();
            let prefix_bytes_before_first_au: usize = report.pusi_prefix_play_items.iter()
                .filter_map(|row| row.prefix_bytes_before_first_truehd_au).sum();
            println!("Leading unanchored PUSI=0 payload (no active PES): {} bytes across {} PlayItems; {} TrueHD AUs overlap those prefixes; {} prefix bytes precede the first complete AU",
                prefix_bytes,
                report.pusi_prefix_play_items.iter()
                    .filter(|row| row.leading_unanchored_bytes > 0).count(),
                prefix_aus,
                prefix_bytes_before_first_au);
            let continued_pes_bytes: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.pes_started_in_previous_play_item_payload_bytes).sum();
            let continued_pes_packets: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.pes_started_in_previous_play_item_payload_packets).sum();
            println!("PES payload continued from an earlier PlayItem: {} bytes in {} TS payload packets",
                continued_pes_bytes, continued_pes_packets);
            println!("Frames crossing PlayItem / physical M2TS boundaries (TrueHD): {} / {}",
                report.truehd_frame_provenance.frames_crossing_play_item_boundaries,
                report.truehd_frame_provenance.frames_crossing_physical_m2ts_boundaries);
            println!("Frames crossing PlayItem / physical M2TS boundaries (AC-3): {} / {}",
                report.ac3_frame_provenance.frames_crossing_play_item_boundaries,
                report.ac3_frame_provenance.frames_crossing_physical_m2ts_boundaries);
            match report.video_frame_count {
                Some(count) => println!("Final video stream size: {count} frames (length {})",
                    format_stream_length(report.video_selected_duration_90khz_subticks)),
                None => println!("Final video stream size: unavailable (length {})",
                    format_stream_length(report.video_selected_duration_90khz_subticks)),
            }
            let output_timing_removed = report.frame_matching_diagnostics.output_timing_truehd
                .removed_outgoing_frames + report.frame_matching_diagnostics.output_timing_truehd.removed_incoming_frames;
            println!("PCM-reference TrueHD selection: {} AUs retained ({} removed; length {})",
                report.truehd_trimmed_access_unit_count.saturating_sub(report.duplicate_truehd_aus_removed),
                report.duplicate_truehd_aus_removed,
                format_stream_length(report.truehd_output_duration_90khz_subticks));
            println!("Output-timing TrueHD selection: {} AUs retained ({} removed)",
                report.truehd_trimmed_access_unit_count.saturating_sub(output_timing_removed),
                output_timing_removed);
            println!("PCM-reference AC-3 selection: {} frames retained ({} removed; length {})",
                report.ac3_trimmed_frame_count.saturating_sub(report.duplicate_ac3_frames_removed),
                report.duplicate_ac3_frames_removed,
                format_stream_length(report.ac3_output_duration_90khz_subticks));
            println!("Timing reports: {}",output_dir.display());
            println!("PUSI/PES continuation: {}, {}",report.pusi_prefix_json,report.pusi_prefix_csv);
            println!("Frame provenance: {}",report.frame_provenance_json);
            println!("Video: {}, {}",report.video_timing_json,report.video_timing_boundaries_csv);
            println!("Audio timing summary: {}",report.audio_timing_json);
            if !report.audio_timing_csv.is_empty() { println!("Full audio timing CSV: {}",report.audio_timing_csv); }
            println!("TrueHD branch: {}, {}",report.truehd_branch_timing_json,report.truehd_branch_timing_csv);
            if include_truehd_internal_timing {
                println!("TrueHD internal clocks: {}, {}, {}",report.truehd_internal_timing_json,report.truehd_internal_timing_csv,report.truehd_internal_boundaries_csv);
                if full_truehd_internal_timing { println!("Full per-AU TrueHD internal timing enabled."); }
            } else {
                println!("TrueHD internal-clock reports: omitted (use --truehd-internal-timing or --full-truehd-internal-timing).");
            }
            if !full_audio_timing { println!("Full audio timing CSV: omitted (use --full-audio-timing)."); }
            println!("TrueHD PCM boundaries: {}",report.truehd_pcm_boundary_json);
            if !report.ac3_pcm_boundary_json.is_empty() { println!("AC-3 PCM boundaries: {}",report.ac3_pcm_boundary_json); }
            if !report.ac3_branch_timing_json.is_empty() { println!("AC-3 branch timing: {}, {}",report.ac3_branch_timing_json,report.ac3_branch_timing_csv); }
            println!("A/V boundaries: {}",report.av_boundaries_json);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn only_two_commands_are_exposed(){
        let help=Cli::try_parse_from(["bd-thd-branch","--help"]).unwrap_err().to_string();
        for word in ["process","diagnose","extract-fragment"] {assert!(help.contains(word));}
        for word in ["analyse","split-clip","inspect","demux","validate-plan"] {assert!(!help.contains(word));}
    }
    #[test] fn extract_fragment_requires_play_item_and_output(){
        let parsed=Cli::try_parse_from(["bd-thd-branch","extract-fragment","/disc","00945","--play-item","1","--output","fragment.zip"]).unwrap();
        assert!(matches!(parsed.command,Command::ExtractFragment{play_item:1,..}));
        assert!(Cli::try_parse_from(["bd-thd-branch","extract-fragment","/disc","00945","--output","fragment.zip"]).is_err());
    }
    #[test] fn truehd_boundary_capture_option_is_accepted(){
        let parsed=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00945","--output-dir","out","--truehd-boundary-capture","131"]).unwrap();
        match parsed.command {Command::Diagnose{truehd_boundary_capture,..}=>assert_eq!(truehd_boundary_capture,vec![131]),_=>panic!()}
        let parsed=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00945","--output-dir","out","--truehd-boundary-capture","3,7,131"]).unwrap();
        match parsed.command {Command::Diagnose{truehd_boundary_capture,..}=>assert_eq!(truehd_boundary_capture,vec![3,7,131]),_=>panic!()}
    }
    #[test] fn process_requires_audio_layout(){
        let e=Cli::try_parse_from(["bd-thd-branch","process","/disc","00800","--output-dir","out","--frame-matching","pcm"]).unwrap_err().to_string();
        assert!(e.contains("--audio-layout"));
    }
    #[test] fn process_requires_frame_matching(){
        let e=Cli::try_parse_from(["bd-thd-branch","process","/disc","00800","--output-dir","out","--audio-layout","separate"]).unwrap_err().to_string();
        assert!(e.contains("--frame-matching"));
    }
    #[test] fn diagnose_does_not_require_or_accept_a_single_frame_matching_strategy(){
        let parsed=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00800","--output-dir","out"]).unwrap();
        assert!(matches!(parsed.command,Command::Diagnose{..}));
        assert!(Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00800","--output-dir","out","--frame-matching","pcm"]).is_err());
    }
    #[test] fn removed_debug_json_and_pes_prefix_flags_are_not_exposed(){
        let help=Cli::try_parse_from(["bd-thd-branch","process","--help"]).unwrap_err().to_string();
        assert!(help.contains("--audio-layout"));
        for flag in ["--debug","--json","--pes-prefix"] { assert!(!help.contains(flag)); }
    }
    #[test] fn validation_is_enabled_by_default(){
        let c=Cli::try_parse_from(["bd-thd-branch","process","/disc","00800","--output-dir","out","--audio-layout","separate","--frame-matching","pcm"]).unwrap();
        match c.command {Command::Process{skip_output_file_validation,..}=>assert!(!skip_output_file_validation),_=>panic!()}
    }
    #[test] fn validation_skip_is_explicit(){
        let c=Cli::try_parse_from(["bd-thd-branch","process","/disc","00800","--output-dir","out","--audio-layout","both","--frame-matching","pcm","--skip-output-file-validation"]).unwrap();
        match c.command {Command::Process{skip_output_file_validation,..}=>assert!(skip_output_file_validation),_=>panic!()}
    }
    #[test] fn diagnose_command_replaces_generate_timings(){
        let c=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00800","--output-dir","diagnostics"]).unwrap();
        assert!(matches!(c.command,Command::Diagnose{..}));
        let decoder = Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00800","--output-dir","diagnostics","--decoder-video-validation"]).unwrap();
        assert!(matches!(decoder.command,Command::Diagnose{decoder_video_validation:true,..}));
        assert!(Cli::try_parse_from(["bd-thd-branch","generate-timings","/disc","00800","--output-dir","diagnostics"]).is_err());
    }
    #[test]
    fn expensive_diagnostic_reports_are_opt_in() {
        let default = Cli::try_parse_from([
            "bd-thd-branch", "diagnose", "/disc", "00800", "--output-dir", "diagnostics",
        ]).unwrap();
        match default.command {
            Command::Diagnose {
                truehd_internal_timing,
                full_truehd_internal_timing,
                full_audio_timing,
                ..
            } => {
                assert!(!truehd_internal_timing);
                assert!(!full_truehd_internal_timing);
                assert!(!full_audio_timing);
            }
            _ => panic!("expected diagnose command"),
        }

        let compact = Cli::try_parse_from([
            "bd-thd-branch", "diagnose", "/disc", "00800", "--output-dir", "diagnostics",
            "--truehd-internal-timing",
        ]).unwrap();
        assert!(matches!(compact.command, Command::Diagnose { truehd_internal_timing: true, .. }));

        let full = Cli::try_parse_from([
            "bd-thd-branch", "diagnose", "/disc", "00800", "--output-dir", "diagnostics",
            "--full-truehd-internal-timing", "--full-audio-timing",
        ]).unwrap();
        assert!(matches!(full.command, Command::Diagnose {
            full_truehd_internal_timing: true, full_audio_timing: true, ..
        }));
    }

}
