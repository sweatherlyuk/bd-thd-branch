# bd-thd-branch

Reconstruct playlist-level TrueHD and AC-3 audio from an explicitly selected playlist in an accessible, extracted Blu-ray BDMV folder.

The tool does not decrypt discs or circumvent DRM. It preserves compressed audio payloads, removes repeated TrueHD and AC-3 boundary audio only when presentation timing and decoded PCM confirm the same content, and repairs dependent TrueHD integrity fields when required.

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

### Diagnose playlist timing and continuity

```sh
bd-thd-branch diagnose /media/mydisc 00800 --output-dir timing-output
```

The expensive, high-volume reports are opt-in:

- `--truehd-internal-timing` writes compact TrueHD internal-clock reports containing the first two and final two trimmed AUs from each PlayItem, plus the join calculations. This is the four-AU window used by the PCM and branch-timing boundary reports.
- `--full-truehd-internal-timing` writes every TrueHD AU's internal-clock metadata. This is a very large and slow diagnostic mode.
- `--full-audio-timing` writes `audio-timing.csv`, with one row for every trimmed TrueHD AU and AC-3 frame. It can contain millions of rows.

The TrueHD internal timing CSV now writes one row per AU. Restart-header details are retained as JSON arrays in dedicated columns, so a major-sync AU with multiple restart headers is no longer rendered as several apparently duplicate rows. These options affect diagnostic output only; they do not affect AU selection or rewrite TrueHD timing fields.

This command analyses the selected playlist without assembling audio output tracks. By default it generates compact reports only: video picture/PES timing, per-PlayItem audio timing summaries, TrueHD and AC-3 branch-boundary timing reports, TrueHD decoded PCM reports, AC-3 boundary PCM/CRC reports, and combined audio/video boundary reports. It does not create audio streams or Matroska v2 timecode sidecars. When the MPLS identifies a single primary-video PID/coding type, `diagnose` demultiplexes that PID together with the selected TrueHD PID in one M2TS packet pass. Each clip is analysed as the playlist loop reaches it: video timing is collected immediately, and audio elementary-stream spools are retained only until the final PlayItem that reuses the same source/PID selection has been processed. Video spools are deleted immediately after probing, and audio spools are deleted after their final use. This bounds temporary disk usage to the current clip plus any clip spool needed for a later repeated PlayItem, rather than accumulating extracted streams for the whole playlist. The compact timing/PCM evidence remains in memory for playlist-wide boundary analysis. TrueHD and its AC-3 core are still separated together from the audio elementary stream. Both `process` and `diagnose` now route demux output through a stateful AC-3 scanner: only complete frames passing both CRC regions are removed, while invalid or incomplete candidates remain in the filtered payload for normal TrueHD AU accounting and fail-closed checks. The original elementary stream and filtered TrueHD payload are written to separate disk-backed spools; the playlist paths no longer memory-map or accumulate the full elementary stream. After demux reaches logical EOF (including any look-ahead PlayItem segment), the TrueHD extractor/parser/decoder consumes the filtered spool in fixed-size chunks, preserving AU state across chunk boundaries, and the completed PES index is used to attach timing provenance. AC-3 boundary PCM reads only the required source frames by offset from the original spool. The same PCM duplicate-removal decisions are used by `process` and reported here. The `truehd-extractor-errors.json` report includes an `events` array with per-PlayItem context for unexpected extractor errors and incomplete EOF tails: the extractor error variant, filtered-input end offset, last complete AU end offset, remaining unconsumed byte count, and the corresponding source-spool offsets when they can be mapped. A terminal `InsufficientData` result is normal termination and is omitted when the last complete AU ends exactly at the filtered-input frontier; it remains reportable when bytes are left unconsumed. Records are capped at 64 per PlayItem, with any additional records counted separately. These offsets describe the input frontier and last complete AU, not an asserted exact failing byte.

### Extract a targeted TrueHD fragment

When a playlist diagnostic fails and a small source sample is needed, extract only the relevant PlayItem's selected TrueHD PID:

```sh
bd-thd-branch extract-fragment /media/mydisc 00945 --play-item 1 --output fragment-debug.zip
```

The command resolves the selected PlayItem's clip and requires exactly one TrueHD PID corroborated between its MPLS audio STN and CLPI ProgramInfo. It demultiplexes that PID directly from the source M2TS (no FFmpeg required) and writes a ZIP containing:

- The first 64 KiB and final 256 KiB of the raw, unmodified elementary-stream payload.
- The final 351 raw elementary-stream bytes as a separate convenience sample.
- A separate copy of any leading unanchored payload (also included in the first-64-KiB fragment), plus per-packet source M2TS byte offsets, payload offsets/lengths and elementary-stream coordinate ranges.
- PES payload boundaries and associated PTS values in elementary-stream byte coordinates.
- The complete demux report and metadata identifying the playlist, PlayItem, clip, PID, source file, and transport counters.

The command uses a temporary spool and retains only the bounded fragments and metadata in memory. It does not change the diagnose command, create reports during ordinary runs, decode or filter the audio, or modify source files. The final 351 raw bytes are **not** assumed to be identical to the 351 trailing/unclassified bytes reported after AC-3 removal by the mixed splitter; the larger tail fragment and PES map provide the context needed to correlate them. PES offsets are elementary-stream offsets, not source M2TS packet offsets.
## TrueHD duplicate-removal strategy

At each supported seamless PlayItem boundary, the processor compares the outgoing final TrueHD AU with the incoming first AU. If their playlist-mapped PTS and durations are equal, they are two views of the same presentation unit; PCM must still match before one view is omitted from assembly. For distinct presentation timestamps, the PCM comparison continues to identify repeated content across the splice.

A pair is considered duplicate content only when PCM is available for both AUs, sample rates and channel layouts agree, sample counts match, relative RMS error is below 0.1%, and correlation is above 0.999.

When a duplicate pair is found, one copy is removed:
1. Prefer dropping the outgoing final AU when it is positively identified as a non-major-sync AU.
2. If the outgoing AU is a major sync, drop the incoming first AU only when it is positively identified as non-major-sync.
3. If neither copy can safely be removed, retain both.

Retained AU payloads and embedded timing fields are not retimed or rewritten by duplicate selection. Removing an AU shortens the elementary audio sample sequence by that AU's decoded duration.

## AC-3 duplicate-removal strategy

AC-3 frames start selected. At each supported CC=5 or CC=6 seamless boundary, the processor independently decodes the outgoing final frame and incoming first frame with the native AC-3 decoder, then applies the same PCM comparison thresholds as TrueHD: relative RMS error below 0.1% and Pearson correlation above 0.999. When mapped PTS and duration identify the same presentation unit, a PCM match causes the outgoing view to be dropped so that the unit is emitted once; for distinct presentation timestamps, a confirmed duplicate also causes the outgoing frame to be dropped and the incoming frame retained. AC-3 has no TrueHD major-sync restriction. Unsupported/non-seamless connection conditions fail closed.

Each AC-3 boundary frame is decoded with a fresh decoder instance. This deliberately removes dependency on the preceding frame's IMDCT overlap history, so the comparison tests the PCM represented by the frame itself. It is not the same as the continuous decoder output around the splice; final assembled AC-3 output is still decoded sequentially for integrity validation.

The ac3-pcm-boundary.json report includes the final two outgoing and first two incoming frames at every join, source offsets, PTS/durations, frame completeness, both CRC results, channel/sample counts, decoded PCM, comparison metrics, and the keep/drop decision. The companion ac3-branch-timing.json and ac3-branch-timing.csv reports contain four AC-3 frame timing records per connection, with PTS provenance, MPLS IN/OUT offsets, selection state, and the PCM duplicate-removal decision. These timing values are diagnostic only and do not control selection. A missing decode or invalid CRC fails closed: no duplicate is removed from that comparison. Both process and diagnose report the total AC-3 frames removed.

The patent accumulated-excess planner is not used for either codec's PCM-based duplicate decisions. TrueHD A_m/B_n and accumulated-excess values remain historical timing diagnostics only; they do not control selection.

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

- PCM duplicate detection uses decoded channel matrices from the in-process TrueHD and AC-3 decoders; it is not a speaker-remapped perceptual test or a guarantee of player interoperability.
- A PCM match is a strong duplicate-content indicator, not a guarantee of player interoperability.
- Interleaved elementary-stream ordering has not yet been validated against a trusted real-disc reference stream.
- The tool does not create an MKV. Use MKVToolNix separately to mux the resulting elementary audio with video.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not automated.

## License

MIT.
