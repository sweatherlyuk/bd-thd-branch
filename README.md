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
- `interleaved`: write `playlist.interleaved.thd`, containing selected TrueHD AUs and AC-3 core frames ordered by reconstructed presentation timestamps.
- `both`: write both layouts.

Processing uses temporary working files internally, which are removed automatically. It does not retain per-PlayItem intermediate clips or timing/debug sidecars.

### Generate timing reports

```sh
bd-thd-branch generate-timings /media/mydisc 00800 --output-dir timing-output
```

This command analyses the selected playlist without assembling audio output tracks. It generates video picture/PES timing, TrueHD and AC-3 frame timing, TrueHD branch-boundary and decoded PCM reports, TrueHD internal 16-bit clock reports, and combined audio/video boundary reports. It also writes Matroska v2 timestamp sidecars for the selected TrueHD, AC-3 and interleaved output frame sequences, together with the initial sync offsets needed when muxing. Timing reports and timecode sidecars are generated only by this command. The same PCM duplicate-removal decision is used by `process` and reported here.

## TrueHD duplicate-removal strategy

At each supported seamless PlayItem boundary, the processor compares the complete decoded PCM samples of the outgoing final TrueHD AU with the incoming first AU.

A pair is considered duplicate content only when PCM is available for both AUs, sample rates and channel layouts agree, sample counts match, relative RMS error is below 0.1%, and correlation is above 0.999.

When a duplicate pair is found, one copy is removed:
1. Prefer dropping the outgoing final AU when it is positively identified as a non-major-sync AU.
2. If the outgoing AU is a major sync, drop the incoming first AU only when it is positively identified as non-major-sync.
3. If neither copy can safely be removed, retain both.

Retained AU payloads and embedded timing fields are not retimed or rewritten by duplicate selection. Removing an AU shortens the elementary audio sample sequence by that AU's decoded duration.

AC-3 core frames are selected independently using the existing per-codec duration/overlap planner; the TrueHD PCM matcher is not applied to compressed AC-3 frames. This distinction is also reflected in the timing reports.

### Interpreting TrueHD boundary timing fields

The truehd-branch-timing.json and CSV diagnostics deliberately report two different outgoing-boundary quantities:

- **a_m_90khz_subticks (A_m)** is the raw boundary offset: OUT_TIME - PTS[m]. It measures from the outgoing final AU's PTS to the MPLS OUT boundary.
- **outgoing_excess_90khz_subticks** is the complementary outgoing duration contribution: duration[m] - A_m. This is the quantity added to the patent-style accumulated-excess calculation when the outgoing AU is retained. It is **not** the raw A_m offset.

For example, with a 75-tick AU and A_m = 60 ticks, the outgoing excess is 75 - 60 = 15 ticks. The two values are complements within the AU duration; they must not be used interchangeably.

The report's timing_definitions metadata repeats these definitions for JSON consumers. All fields suffixed _90khz_subticks are measured in 1/1568th of a 90 kHz tick. These are timing diagnostics; the current PCM-based TrueHD duplicate selector does not use A_m, B_n, or the patent-style accumulated excess to decide which AU to remove.

## TrueHD integrity validation

By default, `process` parses and decodes the assembled TrueHD stream, checks its lossless-check information, repairs affected restart-header lossless-check values and dependent substream integrity fields when necessary, then validates the repaired output again.

Use `--skip-output-file-validation` only to skip the final TrueHD parser/decoder audit, lossless-check repair, and post-repair validation. Transport checks, frame parsing, AC-3 CRC checks, timeline construction and branch selection still run.

## Build and test

Requires Rust 1.88 or later.

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo build --release
```

GitHub Actions runs formatting, tests and release builds on Linux and Windows for pull requests and the default branch.

## Limitations

- PCM duplicate detection uses the decoded matrix channels exposed by the TrueHD decoder dependency; it is not a speaker-remapped perceptual test or a complete independent Dolby decoder.
- A PCM match is a strong duplicate-content indicator, not a guarantee of player interoperability.
- Interleaved elementary-stream ordering has not yet been validated against a trusted real-disc reference stream.
- The tool does not create an MKV. Use MKVToolNix separately to mux the resulting elementary audio with video.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not automated.

## License

MIT.
