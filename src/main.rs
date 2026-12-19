use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use bd_thd_branch::truehd_stream::{TrueHdRestartCheckRecord, TrueHdStreamProcessor};
use bd_thd_branch::{
    build_playlist_candidates_with_strategy_and_reverse_drop,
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
        /// Frame-matching policy: PCM, native TrueHD duplicate-time flags, or none.
        #[arg(
            long,
            value_parser=["pcm","output-timing","none"],
            help="PCM matching at PlayItem joins, native TrueHD decoder duplicate-time flags, or no duplicate matching"
        )]
        frame_matching: String,
        /// Reverse the default TrueHD duplicate policy to use the outgoing AU's sync state:
        /// drop outgoing when it is minor-sync, and drop incoming when it is major-sync.
        #[arg(long)]
        reverse_duplicate_drop: bool,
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
        /// Export complete TrueHD/AC-3 frame data for one or more joins (comma-separated outgoing PlayItem numbers).
        #[arg(long, value_delimiter = ',')]
        boundary_capture: Vec<usize>,
    },
    /// Inventory every restart-header lossless-check byte in a standalone TrueHD stream.
    #[command(name = "diagnose-truehd")]
    DiagnoseTrueHd {
        /// Input TrueHD elementary stream (.thd).
        input: PathBuf,
        /// Destination for restart-check CSV and summary reports.
        #[arg(short, long)]
        output_dir: PathBuf,
        /// Optionally write a second CSV containing only this stored check byte (hex, e.g. 7b).
        #[arg(long, value_parser = parse_hex_byte)]
        filter_stored_check: Option<u8>,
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
        "none" => FrameMatchingStrategy::None,
        _ => unreachable!("clap validates the frame-matching value"),
    }
}

fn frame_matching_label(strategy: FrameMatchingStrategy) -> &'static str {
    match strategy {
        FrameMatchingStrategy::Pcm => "pcm",
        FrameMatchingStrategy::OutputTiming => "output-timing",
        FrameMatchingStrategy::None => "none",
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

/// Convert a codec-derived duration to the same nearest-millisecond value shown in stdout.
fn rounded_duration_millis(subticks: i64) -> i128 {
    const SUBTICKS_PER_SECOND: i128 = 90_000 * 1_568;
    (i128::from(subticks) * 1_000 + SUBTICKS_PER_SECOND / 2) / SUBTICKS_PER_SECOND
}

/// Compare the displayed audio and video durations, not their hidden sub-millisecond remainders.
fn format_duration_comparison(audio_subticks: Option<i64>, video_subticks: Option<i64>) -> String {
    let (Some(audio), Some(video)) = (audio_subticks, video_subticks) else {
        return "video duration comparison unavailable".to_owned();
    };
    let difference_millis = rounded_duration_millis(audio) - rounded_duration_millis(video);
    if difference_millis == 0 {
        return "matches video duration".to_owned();
    }
    if difference_millis > 0 {
        format!("overruns video duration by {difference_millis}ms")
    } else {
        format!("underruns video duration by {}ms", difference_millis.abs())
    }
}

fn format_count(value: impl ToString) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 { grouped.push(','); }
        grouped.push(character);
    }
    grouped.chars().rev().collect()
}


fn format_diagnostic_directory(path: &Path) -> String {
    let value = path.to_string_lossy();
    let trimmed = value.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        std::path::MAIN_SEPARATOR.to_string()
    } else {
        trimmed.to_owned()
    }
}

fn format_optional_count(value: Option<usize>) -> String {
    value.map(format_count).unwrap_or_else(|| "N/A".to_owned())
}

fn parse_hex_byte(value: &str) -> std::result::Result<u8, String> {
    let value = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).unwrap_or(value);
    if value.is_empty() || value.len() > 2 {
        return Err("expected a one- or two-digit hexadecimal byte (for example 7b)".to_owned());
    }
    u8::from_str_radix(value, 16)
        .map_err(|_| format!("invalid hexadecimal byte: {value}"))
}

fn format_codec_time(seconds: f64) -> String {
    let millis = (seconds.max(0.0) * 1_000.0).round() as u64;
    let hours = millis / 3_600_000;
    let minutes = (millis / 60_000) % 60;
    let secs = (millis / 1_000) % 60;
    let remainder = millis % 1_000;
    format!("{hours:02}:{minutes:02}:{secs:02}.{remainder:03}")
}

fn write_restart_check_records<W: Write>(
    records: Vec<TrueHdRestartCheckRecord>,
    all_csv: &mut W,
    filtered_csv: &mut Option<BufWriter<File>>,
    filter_value: Option<u8>,
    filtered_count: &mut u64,
    au_times: &BTreeMap<u64, f64>,
    value_counts: &mut BTreeMap<u8, u64>,
    total: &mut u64,
    calculated_mismatches: &mut u64,
) -> Result<()> {
    for record in records {
        *total = total.saturating_add(1);
        *value_counts.entry(record.stored_check).or_default() += 1;
        if record.calculated_check.is_some_and(|value| value != record.stored_check) {
            *calculated_mismatches = calculated_mismatches.saturating_add(1);
        }
        let codec_time = au_times.get(&record.output_access_unit_index).copied();
        let time_text = codec_time.map(format_codec_time).unwrap_or_default();
        let time_seconds = codec_time.map(|value| format!("{value:.6}")).unwrap_or_default();
        let calculated = record.calculated_check.map(|value| format!("{value:02x}")).unwrap_or_default();
        let accumulator = record.lossless_accumulator.map(|value| format!("{value:08x}")).unwrap_or_default();
        let row = format!(
            "{},{},{},{},{},{},{:04x},{},{:02x},{},{},{},{}\n",
            record.output_access_unit_index,
            record.output_access_unit_byte_offset,
            record.access_unit_length,
            record.presentation_index,
            record.block_index,
            time_text,
            record.restart_sync_word,
            record.output_timing_16,
            record.stored_check,
            calculated,
            accumulator,
            record.branch_restart,
            time_seconds,
        );
        all_csv.write_all(row.as_bytes())?;
        if filter_value == Some(record.stored_check) {
            if let Some(csv) = filtered_csv.as_mut() {
                csv.write_all(row.as_bytes())?;
                *filtered_count = filtered_count.saturating_add(1);
            }
        }
    }
    Ok(())
}

fn diagnose_truehd_stream(input: &Path, output_dir: &Path, filter_value: Option<u8>) -> Result<()> {
    fs::create_dir_all(output_dir)
        .with_context(|| format!("creating diagnostic directory {}", output_dir.display()))?;
    let all_path = output_dir.join("truehd-restart-checks.csv");
    let summary_path = output_dir.join("truehd-restart-checks-summary.json");
    let filtered_path = filter_value.map(|value| output_dir.join(format!("truehd-restart-checks-filter-{value:02x}.csv")));
    let mut all_csv = BufWriter::new(File::create(&all_path)
        .with_context(|| format!("creating {}", all_path.display()))?);
    let mut filtered_csv = filtered_path.as_ref().map(|path| {
        File::create(path).map(BufWriter::new)
            .with_context(|| format!("creating {}", path.display()))
    }).transpose()?;
    let header = "output_au_index,output_au_byte_offset,access_unit_length,presentation_index,block_index,codec_time,restart_sync_word,output_timing_16,stored_check,calculated_check,lossless_accumulator,branch_restart,codec_time_seconds\n";
    all_csv.write_all(header.as_bytes())?;
    if let Some(csv) = filtered_csv.as_mut() { csv.write_all(header.as_bytes())?; }

    let mut input_file = File::open(input)
        .with_context(|| format!("opening TrueHD input {}", input.display()))?;
    let mut processor = TrueHdStreamProcessor::new_diagnostic();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut au_index = 0u64;
    let mut codec_seconds = 0.0f64;
    let mut au_times = BTreeMap::<u64, f64>::new();
    let mut value_counts = BTreeMap::<u8, u64>::new();
    let mut total = 0u64;
    let mut filtered_count = 0u64;
    let mut calculated_mismatches = 0u64;

    loop {
        let count = input_file.read(&mut buffer)
            .with_context(|| format!("reading TrueHD input {}", input.display()))?;
        if count == 0 { break; }
        processor.push_bytes(&buffer[..count], |au| {
            if !au.restart_output_timings.is_empty() { au_times.insert(au_index, codec_seconds); }
            if let (Some(samples), Some(rate)) = (au.decoded_samples, au.sample_rate_hz) {
                if rate > 0 { codec_seconds += samples as f64 / rate as f64; }
            }
            au_index = au_index.saturating_add(1);
            Ok(())
        })?;
        write_restart_check_records(
            processor.take_restart_check_records(), &mut all_csv, &mut filtered_csv,
            filter_value, &mut filtered_count, &au_times, &mut value_counts, &mut total,
            &mut calculated_mismatches,
        )?;
        au_times.clear();
    }
    let stream_summary = processor.finish_diagnostic(|au| {
        if !au.restart_output_timings.is_empty() { au_times.insert(au_index, codec_seconds); }
        if let (Some(samples), Some(rate)) = (au.decoded_samples, au.sample_rate_hz) {
            if rate > 0 { codec_seconds += samples as f64 / rate as f64; }
        }
        au_index = au_index.saturating_add(1);
        Ok(())
    })?;
    write_restart_check_records(
        processor.take_restart_check_records(), &mut all_csv, &mut filtered_csv,
        filter_value, &mut filtered_count, &au_times, &mut value_counts, &mut total,
        &mut calculated_mismatches,
    )?;
    all_csv.flush()?;
    if let Some(csv) = filtered_csv.as_mut() { csv.flush()?; }

    let distribution = value_counts.iter().map(|(value, count)| (format!("{value:02x}"), *count))
        .collect::<BTreeMap<_, _>>();
    let summary_json = serde_json::json!({
        "input": input.display().to_string(),
        "input_bytes": stream_summary.input_bytes,
        "access_units": stream_summary.access_units,
        "extractor_errors": stream_summary.extractor_errors,
        "parse_errors": stream_summary.parse_errors,
        "decode_errors": stream_summary.decode_errors,
        "restart_headers": total,
        "stored_check_value_counts": distribution,
        "filter_stored_check": filter_value.map(|value| format!("{value:02x}")),
        "filtered_restart_headers": filter_value.map(|_| filtered_count),
        "calculated_mismatches_including_branch_restarts": calculated_mismatches,
        "calculated_mismatches_excluding_branch_restarts": stream_summary.lossless_check_mismatches,
        "branch_restart_checks": stream_summary.lossless_checks_skipped_after_branch,
        "codec_duration_seconds": codec_seconds,
        "playlist_pts_available": false,
        "playlist_pts_note": "A standalone TrueHD elementary stream does not contain the original playlist transport PTS mapping."
    });
    fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json)?)
        .with_context(|| format!("writing {}", summary_path.display()))?;

    println!("TrueHD input:  {}", input.display());
    println!("Access units:  {}", format_count(stream_summary.access_units));
    println!("Restart headers:  {}", format_count(total));
    println!("Calculated mismatches (including branch restarts):  {}", format_count(calculated_mismatches));
    println!("Parser / decoder errors:  {} / {}", format_count(stream_summary.parse_errors), format_count(stream_summary.decode_errors));
    println!("All restart checks:  {}", all_path.display());
    if let Some(path) = filtered_path {
        println!("Filtered restart checks ({:02x}):  {} ({} rows)", filter_value.unwrap(), path.display(), format_count(filtered_count));
    }
    println!("Summary:  {}", summary_path.display());
    Ok(())
}

fn main(){ if let Err(error)=run(){ eprintln!("error: {error:#}"); std::process::exit(2); } }

fn run()->Result<()> {
    match Cli::parse().command {
        Command::Process{disc_root,playlist,output_dir,audio_layout,frame_matching,reverse_duplicate_drop,skip_output_file_validation}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let strategy=parse_frame_matching_strategy(&frame_matching);
            println!("Frame matching strategy:  {}",frame_matching_label(strategy));
            if strategy == FrameMatchingStrategy::OutputTiming {
                println!("WARNING: output-timing matching uses native decoder duplicate-time flags across the trimmed TrueHD stream and produces a TrueHD-only elementary stream. The first trimmed AU is retained; --audio-layout is ignored and no AC-3 or interleaved output will be generated.");
            }
            println!("TrueHD duplicate-drop policy:  {}", if reverse_duplicate_drop { "reversed" } else { "default" });
            let report=build_playlist_candidates_with_strategy_and_reverse_drop(
                &disc_root,&playlist,&output_dir,&audio_layout,skip_output_file_validation,
                strategy,reverse_duplicate_drop,
            ).with_context(||format!("processing playlist {}",playlist.display()))?;
            println!("Playlist:  {}",playlist.display());
            println!("PlayItems:  {}",report.disc_scan.play_item_count);
            println!("Audio layout:  {}",report.audio_layout);
            match strategy {
                FrameMatchingStrategy::Pcm => {
                    println!("Removed {} PCM-matching duplicate TrueHD AUs.",report.duplicate_truehd_aus_removed);
                    println!("Removed {} PCM-matching duplicate AC-3 frames.",report.duplicate_ac3_frames_removed);
                }
                FrameMatchingStrategy::OutputTiming => {
                    println!("Removed {} decoder-identified duplicate-time TrueHD AUs.",report.duplicate_truehd_aus_removed);
                    println!("AC-3 output: not generated (output-timing matching is TrueHD-only).");
                }
                FrameMatchingStrategy::None => {
                    println!("Duplicate-frame analysis: disabled; no frames removed.");
                }
            }
            if let Some(path)=&report.truehd_output {println!("TrueHD output: {path}");}
            if let Some(path)=&report.ac3_output {println!("AC-3 output: {path}");}
            if let Some(path)=&report.interleaved_output {println!("Interleaved output: {path}");}
            if report.output_file_validation_skipped { println!("TrueHD output validation: skipped by request"); }
            else if report.truehd_inspection_performed {
                println!("TrueHD parser errors:  {}",report.truehd_parse_errors.unwrap_or(0));
                println!("TrueHD decoder errors:  {}",report.truehd_decode_errors.unwrap_or(0));
                println!("Lossless checks:  {} examined; {} mismatches before repair; {} after repair",
                    report.truehd_lossless_check_count.unwrap_or(0),
                    report.truehd_lossless_check_mismatches_before_repair.unwrap_or(0),
                    report.truehd_lossless_check_mismatch_count.unwrap_or(0));
                println!("Lossless checks skipped after branch:  {}",report.truehd_lossless_checks_skipped_after_branch.unwrap_or(0));
                if let Some(path) = &report.truehd_modifications_report {
                    println!("TrueHD modification audit:  {} ({} modified AUs, {} changed bytes, {} AU records omitted)",
                        path,
                        report.truehd_modified_access_unit_count.unwrap_or(0),
                        report.truehd_modified_byte_count.unwrap_or(0),
                        report.truehd_modified_access_units_omitted);
                } else {
                    println!("TrueHD modification audit:  unavailable (output validation/repair was disabled)");
                }
                println!("Restart headers rewritten:  {}",report.truehd_restart_headers_repaired.unwrap_or(0));
                println!("Restart-header integrity errors:  {}",report.truehd_restart_header_integrity_errors.unwrap_or(0));
                println!("Substream parity errors:  {}",report.truehd_substream_parity_errors.unwrap_or(0));
                println!("Substream CRC errors:  {}",report.truehd_substream_crc_errors.unwrap_or(0));
                println!("Substream layout errors:  {}",report.truehd_substream_layout_errors.unwrap_or(0));
            }
            if let Some(check)=&report.ac3_decode_check {
                println!("AC-3 decode validation:  {}",check.status);
                if let Some(detail)=&check.detail {println!("{detail}");}
            }
            match report.final_video_frame_count {
                Some(count) => println!("Final video stream size: {count} frames (length {})",
                    format_stream_length(report.final_video_duration_90khz_subticks)),
                None => println!("Final video stream size: unavailable (length {})",
                    format_stream_length(report.final_video_duration_90khz_subticks)),
            }
            println!("Final TrueHD size:  {} frames (length {}, {})",
                report.final_truehd_frame_count,
                format_stream_length(report.final_truehd_duration_90khz_subticks),
                format_duration_comparison(
                    report.final_truehd_duration_90khz_subticks,
                    report.final_video_duration_90khz_subticks,
                ));
            match report.final_ac3_frame_count {
                Some(count) => println!("Final AC-3 stream size: {count} frames (length {}, {})",
                    format_stream_length(report.final_ac3_duration_90khz_subticks),
                    format_duration_comparison(
                        report.final_ac3_duration_90khz_subticks,
                        report.final_video_duration_90khz_subticks,
                    )),
                None => println!("Final AC-3 stream size: unavailable (length unavailable)"),
            }
            println!("{}",report.warning);
        }
        Command::DiagnoseTrueHd{input,output_dir,filter_stored_check}=>{
            diagnose_truehd_stream(&input,&output_dir,filter_stored_check)
                .with_context(|| format!("diagnosing TrueHD stream {}", input.display()))?;
        }
        Command::ExtractFragment{disc_root,playlist,play_item,output}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let report=extract_truehd_fragment(&disc_root,&playlist,play_item,&output)
                .with_context(||format!("extracting TrueHD fragment for PlayItem {play_item} from {}",playlist.display()))?;
            println!("Playlist:  {}",report.playlist_path);
            println!("PlayItem:  {}",report.play_item);
            println!("Clip:  {}",report.clip_id);
            println!("Source M2TS:  {}",report.source_m2ts);
            println!("TrueHD PID:  0x{:04x}",report.truehd_pid);
            println!("Demultiplexed elementary stream:  {} bytes across {} PES packets",report.elementary_stream_bytes,report.pes_packet_count);
            println!("Transport packet size:  {} bytes",report.packet_size);
            println!("Continuity errors:  {}; transport errors:  {}",report.continuity_errors,report.transport_errors);
            println!("Fragment archive:  {}",report.output_zip);
        }
        Command::Diagnose{disc_root,playlist,output_dir,truehd_internal_timing,full_truehd_internal_timing,full_audio_timing,decoder_video_validation,boundary_capture}=>{
            let playlist=resolve_playlist_argument(&disc_root,&playlist);
            let include_truehd_internal_timing = truehd_internal_timing || full_truehd_internal_timing;
            let report=build_playlist_timing_diagnostics_with_strategy_and_boundary_captures(
                &disc_root,&playlist,&output_dir,include_truehd_internal_timing,
                full_truehd_internal_timing,full_audio_timing,decoder_video_validation,
                FrameMatchingStrategy::Pcm,&boundary_capture,
            ).with_context(||format!("diagnosing playlist {}",playlist.display()))?;
            println!("Playlist:  {}",playlist.display());
            println!("PlayItems:  {}",format_count(report.play_item_count));
            println!();
            println!("STREAM EXTRACTION");
            println!("=================");
            println!();

            println!("Video:");
            println!("  Pictures scanned across selected PlayItem sources:  {} (Duration {})",
                format_optional_count(report.video_extracted_frame_count),
                format_stream_length(report.video_extracted_duration_90khz_subticks));
            println!("  Playlist-eligible picture candidates:               {} (Duration {})",
                format_optional_count(report.video_frame_count),
                format_stream_length(report.video_selected_duration_90khz_subticks));
            println!();

            println!("TrueHD:");
            println!("  Access units extracted before MPLS IN/OUT trimming:  {} (Duration {}, {})",
                format_count(report.truehd_access_unit_count),
                format_stream_length(report.truehd_extracted_duration_90khz_subticks),
                format_duration_comparison(
                    report.truehd_extracted_duration_90khz_subticks,
                    report.video_extracted_duration_90khz_subticks,
                ));
            println!("  Access units retained after MPLS IN/OUT trimming:    {} (Duration {}, {})",
                format_count(report.truehd_trimmed_access_unit_count),
                format_stream_length(report.truehd_trimmed_duration_90khz_subticks),
                format_duration_comparison(
                    report.truehd_trimmed_duration_90khz_subticks,
                    report.video_selected_duration_90khz_subticks,
                ));
            println!();

            println!("AC-3:");
            println!("  Frames extracted before MPLS IN/OUT trimming:  {} (Duration {}, {})",
                format_count(report.ac3_frame_count),
                format_stream_length(report.ac3_extracted_duration_90khz_subticks),
                format_duration_comparison(
                    report.ac3_extracted_duration_90khz_subticks,
                    report.video_extracted_duration_90khz_subticks,
                ));
            println!("  Frames retained after MPLS IN/OUT trimming:    {} (Duration {}, {})",
                format_count(report.ac3_trimmed_frame_count),
                format_stream_length(report.ac3_trimmed_duration_90khz_subticks),
                format_duration_comparison(
                    report.ac3_trimmed_duration_90khz_subticks,
                    report.video_selected_duration_90khz_subticks,
                ));
            println!();
            println!("FRAME MATCHING RESULTS");
            println!("======================");
            println!();

            let matching = &report.frame_matching_diagnostics;
            println!("PCM duplicate detection");
            println!("-----------------------");
            println!("  {:<34} {}", "TrueHD comparisons made:", format_count(matching.pcm_truehd.boundary_comparisons));
            println!("  {:<34} {}", "TrueHD duplicate AUs identified:", format_count(matching.pcm_truehd.duplicate_candidates));
            println!("  {:<34} {}", "AC-3 comparisons made:", format_count(matching.pcm_ac3.boundary_comparisons));
            println!("  {:<34} {}", "AC-3 duplicate frames identified:", format_count(matching.pcm_ac3.duplicate_candidates));
            println!();
            println!("  {:<46} {} (Duration {}, {})", "TrueHD AUs retained after duplicate removal:",
                format_count(report.pcm_truehd_output.output_frame_count),
                format_stream_length(report.pcm_truehd_output.output_duration_90khz_subticks),
                format_duration_comparison(
                    report.pcm_truehd_output.output_duration_90khz_subticks,
                    report.video_selected_duration_90khz_subticks,
                ));
            println!("  {:<46} {} (Duration {}, {})", "AC-3 frames retained after duplicate removal:",
                format_count(report.pcm_ac3_output.output_frame_count),
                format_stream_length(report.pcm_ac3_output.output_duration_90khz_subticks),
                format_duration_comparison(
                    report.pcm_ac3_output.output_duration_90khz_subticks,
                    report.video_selected_duration_90khz_subticks,
                ));
            println!();
            println!("Output_timing comparison");
            println!("------------------------");
            println!("  {:<34} {}", "TrueHD comparisons made:", format_count(matching.output_timing_truehd.aus_examined));
            println!("  {:<34} {}", "TrueHD duplicate AUs identified:", format_count(matching.output_timing_truehd.decoder_flag_true));
            println!("  {:<34} {}", "AC-3 comparisons made:", "N/A (native duplicate-time flag is TrueHD-specific)");
            println!("  {:<34} {}", "AC-3 duplicate frames identified:", "N/A (native duplicate-time flag is TrueHD-specific)");
            println!();
            println!("  {:<46} {} (Duration {}, {})", "TrueHD AUs retained after duplicate removal:",
                format_count(report.output_timing_truehd_output.output_frame_count),
                format_stream_length(report.output_timing_truehd_output.output_duration_90khz_subticks),
                format_duration_comparison(
                    report.output_timing_truehd_output.output_duration_90khz_subticks,
                    report.video_selected_duration_90khz_subticks,
                ));
            println!("  {:<46} {}", "AC-3 frames retained after duplicate removal:",
                "N/A (native duplicate-time flag is TrueHD-specific)");
            println!();
            println!("EXTRACTION AND BOUNDARY DIAGNOSTICS");
            println!("====================================");
            println!();
            println!("TrueHD extractor / parser / decoder errors:  {} / {} / {}",
                format_count(report.truehd_extractor_errors),
                format_count(report.truehd_parse_errors),
                format_count(report.truehd_decode_errors));
            println!("TrueHD frames crossing PlayItem / M2TS boundaries:  {} / {}",
                format_count(report.truehd_frame_provenance.frames_crossing_play_item_boundaries),
                format_count(report.truehd_frame_provenance.frames_crossing_physical_m2ts_boundaries));
            println!("AC-3 frames crossing PlayItem / M2TS boundaries:  {} / {}",
                format_count(report.ac3_frame_provenance.frames_crossing_play_item_boundaries),
                format_count(report.ac3_frame_provenance.frames_crossing_physical_m2ts_boundaries));
            let continued_pes_bytes: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.pes_started_in_previous_play_item_payload_bytes).sum();
            println!("PES continuation from earlier PlayItem:  {} bytes", format_count(continued_pes_bytes));
            let unanchored_prefix_bytes: usize = report.pusi_prefix_play_items.iter()
                .map(|row| row.leading_unanchored_bytes).sum();
            println!("Unanchored PUSI prefix:  {} bytes", format_count(unanchored_prefix_bytes));
            println!();
            println!("DETAILED REPORTS");
            println!("================");
            println!();
            println!("Frame matching:          {}", report.frame_matching_json);
            println!("Audio timing:            {}", report.audio_timing_json);
            println!("Video timing:            {}", report.video_timing_json);
            println!("TrueHD branch timing:    {}", report.truehd_branch_timing_json);
            if report.truehd_internal_timing_json.is_empty() {
                println!("TrueHD internal timing:  N/A (not requested)");
            } else {
                println!("TrueHD internal timing:  {}", report.truehd_internal_timing_json);
            }
            println!("TrueHD PCM boundaries:   {}", report.truehd_pcm_boundary_json);
            if report.ac3_branch_timing_json.is_empty() {
                println!("AC-3 branch timing:      N/A");
            } else {
                println!("AC-3 branch timing:      {}", report.ac3_branch_timing_json);
            }
            if report.ac3_pcm_boundary_json.is_empty() {
                println!("AC-3 PCM boundaries:     N/A");
            } else {
                println!("AC-3 PCM boundaries:     {}", report.ac3_pcm_boundary_json);
            }
            println!("A/V boundaries:          {}", report.av_boundaries_json);
            println!();
            println!("Additional diagnostic files:  {}", format_diagnostic_directory(&output_dir));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn diagnostic_directory_has_no_trailing_separator() {
        assert_eq!(super::format_diagnostic_directory(Path::new("output/mu-diag/")), "output/mu-diag");
        assert_eq!(super::format_diagnostic_directory(Path::new("output/mu-diag")), "output/mu-diag");
        assert_eq!(super::format_diagnostic_directory(Path::new("/")), std::path::MAIN_SEPARATOR.to_string());
    }

    #[test]
    fn audio_duration_comparison_uses_the_displayed_millisecond_values() {
        const TENTH_MS: i64 = 9 * 1_568;
        let video = 7_216 * TENTH_MS; // 721.6ms is displayed as 722ms.
        let audio = 7_694 * TENTH_MS; // 769.4ms is displayed as 769ms.
        assert_eq!(
            super::format_duration_comparison(Some(audio), Some(video)),
            "overruns video duration by 47ms",
        );

        // Hidden sub-millisecond remainders differ, but both durations display as 722ms.
        let audio = 7_224 * TENTH_MS; // 722.4ms
        let video = 7_221 * TENTH_MS; // 722.1ms
        assert_eq!(
            super::format_duration_comparison(Some(audio), Some(video)),
            "matches video duration",
        );

        const MS: i64 = 90 * 1_568;
        let video = 1_000 * MS;
        assert_eq!(
            super::format_duration_comparison(Some(video - 22 * MS), Some(video)),
            "underruns video duration by 22ms",
        );
        assert_eq!(
            super::format_duration_comparison(Some(video), Some(video)),
            "matches video duration",
        );
    }

    #[test]
    fn audio_duration_comparison_reports_unavailable_when_either_duration_is_unknown() {
        assert_eq!(
            super::format_duration_comparison(None, Some(0)),
            "video duration comparison unavailable",
        );
        assert_eq!(
            super::format_duration_comparison(Some(0), None),
            "video duration comparison unavailable",
        );
    }

    #[test]
    fn diagnostic_counts_use_thousands_separators() {
        assert_eq!(super::format_count(0), "0");
        assert_eq!(super::format_count(999), "999");
        assert_eq!(super::format_count(1_000), "1,000");
        assert_eq!(super::format_count(9_375_567), "9,375,567");
        assert_eq!(super::format_optional_count(None), "N/A");
    }

    use super::*;
    #[test]
    fn only_supported_commands_are_exposed() {
        let help = Cli::try_parse_from(["bd-thd-branch", "--help"])
            .unwrap_err()
            .to_string();
        for command in ["process", "diagnose", "diagnose-truehd", "extract-fragment"] {
            assert!(help.contains(command), "top-level help should expose {command}");
        }
        for removed_command in ["analyse", "split-clip", "inspect", "demux", "validate-plan"] {
            assert!(!help.contains(removed_command), "top-level help should not expose {removed_command}");
        }

        let truehd_help = Cli::try_parse_from(["bd-thd-branch", "diagnose-truehd", "--help"])
            .unwrap_err()
            .to_string();
        assert!(truehd_help.contains("--filter-stored-check"));
    }
    #[test]
    fn diagnose_truehd_accepts_an_elementary_stream_and_output_directory() {
        let parsed = Cli::try_parse_from([
            "bd-thd-branch", "diagnose-truehd", "playlist.thd", "--output-dir", "reports",
        ]).unwrap();
        assert!(matches!(parsed.command, Command::DiagnoseTrueHd { .. }));
    }
    #[test]
    fn restart_check_filter_parses_hex_bytes_without_special_cases() {
        assert_eq!(parse_hex_byte("7b").unwrap(), 0x7b);
        assert_eq!(parse_hex_byte("0x00").unwrap(), 0x00);
        assert_eq!(parse_hex_byte("FF").unwrap(), 0xff);
        assert!(parse_hex_byte("100").is_err());
        assert!(parse_hex_byte("zz").is_err());
    }
    #[test]
    fn diagnose_truehd_filter_is_optional() {
        let parsed = Cli::try_parse_from([
            "bd-thd-branch", "diagnose-truehd", "playlist.thd", "--output-dir", "reports",
        ]).unwrap();
        assert!(matches!(parsed.command, Command::DiagnoseTrueHd { filter_stored_check: None, .. }));
    }

    #[test]
    fn codec_time_format_is_millisecond_readable() {
        assert_eq!(format_codec_time(257.5234), "00:04:17.523");
    }
    #[test] fn extract_fragment_requires_play_item_and_output(){
        let parsed=Cli::try_parse_from(["bd-thd-branch","extract-fragment","/disc","00945","--play-item","1","--output","fragment.zip"]).unwrap();
        assert!(matches!(parsed.command,Command::ExtractFragment{play_item:1,..}));
        assert!(Cli::try_parse_from(["bd-thd-branch","extract-fragment","/disc","00945","--output","fragment.zip"]).is_err());
    }
    #[test] fn boundary_capture_option_is_accepted(){
        let parsed=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00945","--output-dir","out","--boundary-capture","131"]).unwrap();
        match parsed.command {Command::Diagnose{boundary_capture,..}=>assert_eq!(boundary_capture,vec![131]),_=>panic!()}
        let parsed=Cli::try_parse_from(["bd-thd-branch","diagnose","/disc","00945","--output-dir","out","--boundary-capture","3,7,131"]).unwrap();
        match parsed.command {Command::Diagnose{boundary_capture,..}=>assert_eq!(boundary_capture,vec![3,7,131]),_=>panic!()}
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