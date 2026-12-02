# bd-thd-branch

Reconstruct playlist-level TrueHD and AC-3 audio from an explicitly selected playlist in an accessible, extracted Blu-ray BDMV folder.

The tool does not decrypt discs or circumvent DRM. It preserves compressed audio payloads, removes repeated TrueHD boundary audio when confirmed by decoded PCM, and repairs dependent TrueHD integrity fields when required.

## Commands

### Process audio

```sh
bd-thd-branch process /media/mydisc 00800 --output-dir audio-output --audio-layout separate
```

The playlist must be supplied explicitly as a numeric identifier, MPLS filename, or path. A numeric identifier is resolved under `BDMV/PLAYLIST`.

The required `--audio-layout` accepts:

- `separate`: write `playlist.thd` and, when present, `playlist.ac3`.
- `interleaved`: write `playlist.interleaved.thd`, an elementary stream containing selected TrueHD AUs and AC-3 core frames ordered by their reconstructed presentation timestamps.
- `both`: write both layouts.

No per-PlayItem intermediate files, JSON build reports, PES sidecars, or timing reports are retained by `process`.

### Generate timing diagnostics

```sh
bd-thd-branch generate-timings /media/mydisc 00800 --output-dir timing-output
```

This command analyses the selected playlist without creating audio output tracks. It generates:

- Video picture/PES timing and boundary reports.
- TrueHD and AC-3 per-PlayItem AU/frame timing reports.
- TrueHD branch-boundary timing and decoded PCM boundary reports.
- TrueHD internal 16-bit input-clock and restart-header output-clock reports.
- Combined audio/video boundary reports.

The timing command is the place to collect diagnostic JSON/CSV files. It does not create per-clip elementary streams or playlist candidate tracks.

## TrueHD duplicate-removal strategy

For each connection-condition-5 PlayItem boundary, the processor compares the complete decoded PCM samples of the outgoing final TrueHD AU with the incoming first AU.

A pair is treated as duplicate content only when the sample rates and channel layouts agree, the decoded sample counts match, relative RMS error is below 0.1%, and correlation is above 0.999. These are the thresholds used in the Monsters University boundary dataset analysis.

When a duplicate pair is found, one copy is removed:

1. Prefer the outgoing final AU.
2. Never remove a major-sync AU.
3. If the outgoing AU is a major sync, remove the incoming first AU only if that AU is not a major sync.
4. If neither copy can safely be removed, retain both.

The retained AU payloads and their embedded timing fields are not retimed or rewritten as part of duplicate removal. Removing an AU naturally shortens the elementary audio stream by that AU's decoded duration.

AC-3 core-frame selection remains a separate per-codec timeline operation; TrueHD PCM matching is not incorrectly applied to AC-3 compressed frames.

## TrueHD integrity validation

By default, `process` parses and decodes the assembled TrueHD stream, checks its lossless-check information, repairs affected restart-header lossless-check values and dependent substream integrity fields when necessary, then validates the repaired output again.

Use `--skip-output-file-validation` only to skip the final TrueHD parser/decoder audit, lossless-check repair, and post-repair validation:

```sh
bd-thd-branch process /media/mydisc 00800 --output-dir audio-output --audio-layout separate --skip-output-file-validation
```

Transport checks, frame parsing, AC-3 CRC checks, timeline construction, and branch selection still run when validation is skipped.

## Build and test

Requires Rust 1.88 or later.

```sh
cargo test --all-targets
cargo build --release
```

GitHub Actions checks formatting, tests, and release builds on Linux and Windows, and uploads the binaries as workflow artifacts.

## Limitations

- PCM duplicate detection is based on decoded samples exposed by the TrueHD decoder dependency; it is not a complete independent Dolby TrueHD decoder.
- A PCM match is a strong duplicate-content indicator, not a guarantee of player interoperability.
- Interleaved elementary-stream ordering has not yet been validated against a trusted real-disc reference stream.
- The tool does not create an MKV. Use MKVToolNix separately to mux the resulting elementary audio with video.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not automated.

## License

This application is MIT-licensed. Dependencies retain their own licenses.
