# bd-thd-branch

Reconstruct playlist-level TrueHD and AC-3 audio from an explicitly selected playlist in an accessible, extracted Blu-ray BDMV folder.

The tool does not decrypt discs or circumvent DRM. It preserves compressed audio payloads and uses an explicitly selected frame-matching strategy for processing. Diagnostics evaluate all implemented strategies in one source traversal. Retained TrueHD output is integrity-checked and repaired when required.

**Core correctness rule:** audio frames are trimmed against their complete presentation intervals on the concatenated playlist timeline, not merely by comparing a frame's clip-local start PTS with its source PlayItem's IN/OUT. This preserves incoming preroll that fills the preceding PlayItem's timeline and complete frames that straddle the playlist's first IN or final OUT. Timeline eligibility is separate from duplicate detection. See [Playlist timeline and frame eligibility](docs/playlist-timeline-and-frame-eligibility.md) for the normative rule, rationale, implementation pointers and regression requirements.

## Commands

### Process audio

```sh
bd-thd-branch process /media/mydisc 00800 --output-dir audio-output --audio-layout separate --frame-matching pcm
```

The playlist must be supplied explicitly as a numeric identifier, MPLS filename, or path. A numeric identifier is resolved under `BDMV/PLAYLIST`.

The required `--frame-matching` parameter accepts `pcm` or `output-timing`. The latter uses the decoder-authoritative TrueHD duplicate-time flag only at eligible adjacent PlayItem joins. By default, a major-sync incoming duplicate is retained and the outgoing AU is dropped; a minor-sync incoming duplicate is dropped and the outgoing AU is retained. If the incoming sync state is unknown, both AUs are retained.

The optional `--reverse-duplicate-drop` flag switches the decision to use the outgoing AU's sync state instead: a minor-sync outgoing AU is dropped (incoming retained), while a major-sync outgoing AU is retained (incoming dropped). Unknown outgoing sync state retains both. This switch affects TrueHD duplicate removal only; AC-3 selection is unchanged. The `--audio-layout` parameter accepts:

- `separate`: write `playlist.thd` and, when present, `playlist.ac3`.
- `interleaved`: write `playlist.interleaved.thd`, containing selected TrueHD AUs and AC-3 core frames ordered by reconstructed presentation timestamps.
- `both`: write both layouts.

With `--frame-matching pcm`, both TrueHD and AC-3 tracks are produced according to the requested layout. With `--frame-matching output-timing`, only `playlist.thd` is produced; `--audio-layout` is ignored and a warning is printed before processing starts. No AC-3 or interleaved file is generated. Processing uses temporary working files internally, which are removed automatically. It does not retain per-PlayItem intermediate clips or timing/debug sidecars.

### Diagnose playlist timing and continuity

`diagnose` does not accept `--frame-matching`: it evaluates PCM matching for TrueHD and AC-3 at PlayItem joins, and counts the TrueHD decoder duplicate-time flag across every AU in the MPLS-trimmed stream. Output-timing selection uses that flag only at eligible adjacent PlayItem joins, retaining an incoming major-sync duplicate and dropping the outgoing AU, or dropping an incoming minor-sync duplicate and retaining the outgoing AU. Unknown sync state retains both. Both strategies use the same `BoundaryFrameQueue` selector implementation as `process`, in one playlist source traversal. AC-3 output-timing matching is not applicable. The authoritative results are written to `frame-matching.json`; the legacy `audio-selection.json` summarizes the PCM reference pass.

```sh
bd-thd-branch diagnose /media/mydisc 00800 --output-dir timing-output
```

The all-strategy boundary report is produced by default; additional high-volume reports are opt-in:

- `frame-matching.json` is produced by default. It contains per-join PCM decisions for TrueHD and AC-3, plus whole-trimmed-stream TrueHD decoder-duplicate counts and provenance for AUs actually excluded. The output-timing section reports AUs examined, decoder flags set to true, exclusions, and retained counts; it does not contain a second interval-comparison result.
- `--truehd-internal-timing` writes compact TrueHD internal-clock reports containing the first two and final two trimmed AUs from each PlayItem, plus the join calculations. This is the four-AU window used by the PCM and branch-timing boundary reports.
  - Boundary rows retain the raw outgoing/incoming AU input timing, restart-header output timing, effective output timing, decoded durations, PTS/source provenance, and the existing branch-offset arithmetic. Minor-sync output positions are inferred from the preceding major-sync output position plus decoded sample counts. Per-AU records label effective values as explicit, inferred, or unavailable. The report does not calculate output-interval overlaps or make duplicate-time decisions; the native decoder flag is authoritative for that strategy.
- `--full-truehd-internal-timing` writes every TrueHD AU's internal-clock metadata. This is a very large and slow diagnostic mode.
- `--full-audio-timing` writes `audio-timing.csv`, with one row for every trimmed TrueHD AU and AC-3 frame. TrueHD rows include the decoder duplicate flag and raw timing evidence. It can contain millions of rows.
- `--decoder-video-validation` runs an independent FFmpeg decode for each selected primary-video PID and counts decoded output frames only inside that PlayItem's MPLS IN/OUT interval. This is intentionally opt-in because it performs a second video read/decode and can be slow. FFmpeg is not required for the normal native diagnostics.

The TrueHD internal timing CSV now writes one row per AU. Restart-header details are retained as JSON arrays in dedicated columns, so a major-sync AU with multiple restart headers is no longer rendered as several apparently duplicate rows. These options affect diagnostic output only; they do not affect AU selection or rewrite TrueHD timing fields.

This command analyses the selected playlist without assembling audio output tracks. It generates the existing compact reports plus `frame-matching.json`, which contains PCM TrueHD/AC-3 boundary evidence and per-AU TrueHD decoder duplicate-time outcomes across the complete trimmed stream. It does not create audio streams or Matroska v2 timecode sidecars.

Audio diagnostics run through one playlist-wide reader, demux, stateful AC-3 scanner, TrueHD extractor/parser/decoder, PTS mapper and playlist-global IN/OUT interval trimming pass. A frame is retained when its complete-frame presentation interval overlaps any valid PlayItem interval after mapping into concatenated playlist time; it is dropped only when the entire interval lies outside the playlist. This preserves incoming pre-IN audio that fills the preceding PlayItem's timeline and frames that straddle the playlist's first IN or final OUT. Duplicate-content matching remains a separate selector decision. `diagnose` attaches discard sinks and synchronous observers; it does not create per-PlayItem `.source.es`, `.truehd.es`, or `.ac3.es` spools or an audio demux cache. The diagnostic observer retains only the latest trimmed frame per codec for PCM join comparisons. In parallel, bounded selector queues evaluate PCM TrueHD, PCM AC-3 and decoder-flag TrueHD using the same `BoundaryFrameQueue` logic as processing. The decoder-flag selector examines every trimmed TrueHD AU, not just PlayItem joins; no second Blu-ray source traversal is performed for another matcher. The legacy `audio-selection.json` reports the PCM reference pass, while `frame-matching.json` contains all strategy results. Existing bounded first/last-two-frame PCM context remains available to the other boundary reports. Per-codec diagnostic frame metadata is capped at 500,000 records; the command fails explicitly rather than allowing playlist duration to grow memory use without bound.

Exact PES anchors remain attached to live frame provenance for PTS reconstruction and boundary diagnostics, but are not duplicated into a separate `audio-source-provenance.jsonl` report. Actual dropped-frame decisions remain available from the shared selector and are reflected in the boundary reports. Leading unanchored/PUSI payload accounting is aggregated per PlayItem in the dedicated prefix report. Full per-frame timing remains an explicit opt-in via `--full-audio-timing`, and full TrueHD internal-clock output remains opt-in via `--full-truehd-internal-timing`. `truehd-extractor-errors.json` retains bounded extractor error events and incomplete EOF-tail events, mapping the last complete AU back to its PlayItem/source end when possible. These offsets describe the input frontier and last complete AU, not an asserted exact failing byte. The optional `--full-audio-timing` CSV is assembled from timing rows streamed to a disk-backed metadata scratch file as frames arrive; selection flags are filled from the shared selector decisions. Compact `--truehd-internal-timing` computes clock progression as AUs arrive and retains only the first/last two IN/OUT-trimmed AU records per PlayItem in memory; it creates no internal-timing scratch file. The explicitly requested `--full-truehd-internal-timing` mode uses a disk-backed metadata spool to keep memory bounded while emitting every AU. Both optional scratch files are automatically removed after processing.

Video timing remains a separate codec-specific diagnostic. `diagnose` observes selected primary-video PID packets during the same playlist-wide segmented transport read used for audio. A bounded in-memory packet channel feeds the incremental TS/PES and AVC/HEVC/MPEG-2 picture scanner; it does not create per-PlayItem video transport spools or require a second M2TS read for native timing. The scanner distinguishes coded-picture access units from confirmed complete video frames. AVC frame structure is established from `frame_mbs_only_flag`; HEVC uses the SPS VUI `field_seq_flag` (and records `frame_field_info_present_flag`) to distinguish frame pictures from field pictures. The native timing diagnostic maps each picture interval from clip-local PTS into concatenated playlist PTS and tests overlap with the complete playlist window. Incoming pre-IN and outgoing post-OUT pictures are therefore retained as eligible candidates when their intervals overlap the playlist timeline. Unknown-duration pictures are retained conservatively when their start precedes playlist OUT. The top-level `video_frame_count` is populated only when every PlayItem has complete picture-level PTS coverage and confirmed frame structure; it is a sum of per-PlayItem candidates, not a content-deduplicated unique output count. Decode-reference dependencies are not currently analysed, so pictures outside the presentation window are not thereby proven safe to remove from a decodable stream. The optional `--decoder-video-validation` remains a clip-local FFmpeg count using `[IN, OUT)`; it is reported separately and is not compared with the playlist-global candidate count. `process` remains audio-only. TrueHD and its AC-3 core are still separated together by the stateful scanner: only complete AC-3 frames passing both CRC regions are removed, while invalid or incomplete candidates remain in the filtered payload for normal TrueHD AU accounting and fail-closed checks. The same shared selector decisions are used by `process` and reported here. The selected strategy determines whether PCM join comparisons, native TrueHD decoder duplicate-time flags, or no duplicate matching are used for selection. `none` retains every MPLS-eligible frame/AU.

### Inventory TrueHD restart-header lossless checks

Scan an existing TrueHD elementary stream without running playlist assembly or changing the audio:

```sh
bd-thd-branch diagnose-truehd playlist.thd --output-dir restart-check-diagnostics
```

The command parses and decodes the stream incrementally, then writes:

- `truehd-restart-checks.csv`: one row for every parsed restart header, including AU index/byte offset/length, presentation and block, restart sync word, output timing, stored check byte, calculated check byte and accumulator when decoding permits, branch-restart classification, and codec-derived stream time.
- `truehd-restart-checks-summary.json`: total AUs and restart headers, parser/decoder errors, the distribution of stored check-byte values, mismatch counts, branch-restart count and codec-derived duration.

Filtering is optional and accepts any one-byte hexadecimal value. For example, to write a second CSV containing only headers whose stored check byte is `e2`:

```sh
bd-thd-branch diagnose-truehd playlist.thd --output-dir restart-check-diagnostics --filter-stored-check e2
```

This creates `truehd-restart-checks-filter-e2.csv`. The value is supplied at runtime; no particular check byte is built into the diagnostic. Use `--filter-stored-check 00` or any other byte as needed. Without the option, only the complete inventory and summary are written.

The scan streams CSV rows to disk in chunks rather than retaining the complete inventory in memory. Codec time is accumulated from decoded AU sample counts and sample rates. A standalone `.thd` file does not contain the original playlist transport-PTS mapping, so playlist PTS is not reported; use the AU index, byte offset and codec time to correlate the result with packet-level diagnostics. If a header is parsed but its presentation cannot be decoded, its stored byte is still included and the calculated fields are blank. The command is read-only and does not repair or rewrite the input.

### Capture audio at a PlayItem boundary

For a focused investigation, export complete TrueHD access units and AC-3 frames around one or more adjacent PlayItem joins without uploading the full M2TS files:

```sh
bd-thd-branch diagnose /media/mydisc 00945 --output-dir timing-output --boundary-capture 1,2,3,4
```

Each argument is a one-based **outgoing** PlayItem number; the incoming PlayItem is its immediate successor. The command writes one `boundary-capture-NNN-to-NNN.zip` archive per requested join, containing:

- `outgoing.frames`: the most recent TrueHD major-sync AU through the final in-window AU, the final 20 in-window AC-3 frames, and every complete TrueHD/AC-3 frame observed after the outgoing MPLS OUT point.
- `incoming.frames`: every complete TrueHD AU and AC-3 frame at or before the incoming MPLS IN point, followed by the first 20 frames after IN for each codec.
- `frames.json`: codec, frame index, capture region, payload offset/length, local/global elementary-stream coordinates, source PTS and mapped playlist PTS, clip-local PTS, IN/OUT values and signed distances from each boundary, duration, TrueHD timing/decoder fields, AC-3 completeness/CRC fields, PES timestamp anchors, timestamp-prefix provenance, and physical M2TS source spans.
- `capture.json`: playlist/clip/PID identity, byte counts, capture limits, region definitions and payload layout.

The incoming pre-IN run and outgoing post-OUT run are not frame-count capped. When the requested join set includes the first join, its archive also includes all frames before/at the first PlayItem IN; when it includes the final join, that archive includes the last 20 frames at/before final OUT for each codec (including any frame whose interval straddles OUT), followed by every frame starting after final OUT. The capture has a 64 MiB per-side safety limit and a 512 MiB aggregate limit; it fails explicitly rather than writing a partial archive if a limit is exceeded. Outgoing AC-3 context is bounded to the final 20 in-window frames, while outgoing TrueHD context starts at the most recent major-sync AU. The capture copies complete compressed frames from the shared observer pipeline; it does not slice arbitrary M2TS byte ranges and does not make independent frame-selection decisions.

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
## Frame-matching strategies

`process` requires `--frame-matching` and uses that one strategy to create output. It accepts `pcm`, `output-timing`, or `none`. `diagnose` has no strategy flag: it evaluates PCM/TrueHD and PCM/AC-3 at PlayItem joins, and the native decoder duplicate flag for every trimmed TrueHD AU, in one source traversal. Each evaluator uses the same `BoundaryFrameQueue` logic as processing. `frame-matching.json` records independent evidence and keep/drop outcomes.

### PCM strategy

`--frame-matching pcm` compares decoded PCM for adjacent supported CC=5 boundaries.

- TrueHD removes a PCM-matching outgoing minor-sync AU. If the outgoing AU is major-sync and the incoming AU is minor-sync, it removes the incoming AU. If sync classification is major-sync on both sides or unavailable, it retains both.
- AC-3 independently decodes the outgoing final frame and incoming first frame with a fresh decoder, then applies the relative RMS and correlation thresholds. A confirmed duplicate removes the outgoing frame.
- Both TrueHD and AC-3 outputs are generated according to `--audio-layout`.

### No duplicate matching

`--frame-matching none` disables duplicate-frame analysis and removal. Every complete frame/access unit that passes the shared playlist-global MPLS IN/OUT eligibility policy is written unchanged, in source/playlist order. It does not compare PCM at PlayItem joins and does not apply TrueHD decoder duplicate-time flags. Both TrueHD and AC-3 outputs remain available, and `--audio-layout` continues to select separate, interleaved, or both outputs.

This mode is useful as an extraction baseline when comparing the effect of duplicate-removal strategies. MPLS trimming, transport/PES extraction, frame/AU parsing, source provenance, AC-3 frame CRC checks, and the normal final TrueHD output validation/repair are not disabled. Only duplicate-frame matching and its keep/drop decisions are bypassed.

### Output-timing strategy

`--frame-matching output-timing` uses the native TrueHD decoder's `au.decoder_duplicate` result as the authoritative duplicate-time classification for every AU in the MPLS-trimmed stream.

A decoder flag of `true` identifies a duplicate-time candidate; candidates after the first trimmed AU are excluded. The first trimmed AU is retained because there is no preceding trimmed AU against which its duplicate-time status can be applied. A flag of `false` means the AU is not a candidate, and an unavailable flag is retained without any independent interval inference. Major/minor-sync classification remains diagnostic metadata and does not veto removal of a decoder-identified duplicate, including a major-sync AU. Raw input timing, restart-header output timing, effective-clock provenance, decoded duration and source provenance remain available in the diagnostic reports, but no second output-interval comparison is performed.

The selector scans consecutive AUs throughout the trimmed stream, including within PlayItems and across their joins. It does not restrict this strategy to the final/first AU pair at each join.

This strategy is TrueHD-only. `process` always writes `playlist.thd`, regardless of `--audio-layout`, and does not generate AC-3 or interleaved output. It prints a warning before processing. `diagnose` reports per-AU decoder flag counts and actual exclusions alongside the separate PCM TrueHD and PCM AC-3 join results; AC-3 is not evaluated by the decoder-flag matcher.

The strategy uses the decoder's duplicate-time flag to select AUs; duplicate selection does not retime their embedded timing fields. By default, the selected TrueHD output is parsed and decoded in the same streaming write pass. The tool recalculates every restart-header lossless check from the decoded PCM state of the assembled output sequence, rewrites the lossless-check and restart-header CRC fields, and regenerates enclosing substream parity/CRC fields before writing each AU. It does not reread the completed THD file for a separate audit/repair pass. `--skip-output-file-validation` disables this in-stream parser/decoder/repair stage and writes the selected compressed AUs with their original embedded lossless-check and integrity values unchanged.

## AC-3 duplicate-removal strategy

AC-3 matching is performed only when `--frame-matching pcm` is selected. Under that strategy, AC-3 frames start selected. At each supported CC=5 seamless boundary, the processor independently decodes the outgoing final frame and incoming first frame with the native AC-3 decoder, then applies the same PCM comparison thresholds as TrueHD: relative RMS error below 0.1% and Pearson correlation above 0.999. When mapped PTS and duration identify the same presentation unit, a PCM match causes the outgoing view to be dropped so that the unit is emitted once; for distinct presentation timestamps, a confirmed duplicate also causes the outgoing frame to be dropped and the incoming frame retained. AC-3 has no TrueHD major-sync restriction. Unsupported/non-seamless connection conditions fail closed.

Each AC-3 boundary frame is decoded with a fresh decoder instance. This deliberately removes dependency on the preceding frame's IMDCT overlap history, so the comparison tests the PCM represented by the frame itself. It is not the same as the continuous decoder output around the splice; final assembled AC-3 output is still decoded sequentially for integrity validation.

The ac3-pcm-boundary.json report includes the final two outgoing and first two incoming frames at every join, source offsets, PTS/durations, frame completeness, both CRC results, channel/sample counts, decoded PCM, comparison metrics, and the keep/drop decision. The companion ac3-branch-timing.json and ac3-branch-timing.csv reports contain four AC-3 frame timing records per connection, with PTS provenance, MPLS IN/OUT offsets, selection state, and the PCM duplicate-removal decision. These timing values are diagnostic only and do not control selection. A missing decode or invalid CRC fails closed: no duplicate is removed from that comparison. Both process and diagnose report the total AC-3 frames removed.

The patent accumulated-excess planner remains a separate research approach. TrueHD A_m/B_n and accumulated-excess values are timing diagnostics only and do not control either the PCM or output-timing strategy.

### Interpreting TrueHD boundary timing fields

The truehd-branch-timing.json and CSV diagnostics deliberately report two different outgoing-boundary quantities:

- **a_m_90khz_subticks (A_m)** is the raw boundary offset: OUT_TIME - PTS[m]. It measures from the outgoing final AU's PTS to the MPLS OUT boundary.
- **outgoing_excess_90khz_subticks** is the complementary outgoing duration contribution: duration[m] - A_m. This is the quantity added to the patent-style accumulated-excess calculation when the outgoing AU is retained. It is **not** the raw A_m offset.

For example, with a 75-tick AU and A_m = 60 ticks, the outgoing excess is 75 - 60 = 15 ticks. The two values are complements within the AU duration; they must not be used interchangeably.

The report's timing_definitions metadata repeats these definitions for JSON consumers. All fields suffixed _90khz_subticks are measured in 1/1568th of a 90 kHz tick. These are timing diagnostics; neither the PCM strategy nor the output-timing strategy uses A_m, B_n, or the patent-style accumulated excess to decide which AU to remove.

## TrueHD integrity validation

By default, `process` parses and decodes the assembled TrueHD stream, checks its lossless-check information, repairs affected restart-header lossless-check values and dependent substream integrity fields when necessary, then validates the repaired output again. Ordinary restart headers whose stored lossless-check byte already matches the calculated value are left untouched; only differing check bytes are patched. It writes `truehd-modifications.json`, an audit of every output AU whose compressed bytes actually changed, including exact byte ranges, original/patched bytes, and one record per restart-header check byte actually changed. Each changed-header record includes presentation/block, restart sync word, output timing, playlist PTS in 90 kHz subticks, previous and new check values, and the accumulator; the containing AU record includes source PlayItem/clip/offset/PTS provenance. `restart_headers_patched` counts actual lossless-check byte changes, not headers merely examined. The report also retains pre-repair lossless-check mismatches and bounded-record omission counts.

Use `--skip-output-file-validation` only to skip the final TrueHD parser/decoder audit, lossless-check repair, and post-repair validation. Transport checks, frame parsing, AC-3 CRC checks, timeline construction and branch selection still run.


## Batch TrueHD boundary captures

`diagnose` can export raw TrueHD context for multiple adjacent PlayItem joins in one playlist pass. Supply a comma-separated list of one-based outgoing PlayItem numbers:

```sh
bd-thd-branch diagnose /path/to/disc 00800 \
  --output-dir timing-output \
  --truehd-boundary-capture 3,7,12,131
```

Each requested join produces its own archive named `truehd-boundary-capture-NNN-to-NNN.zip` (for example, `truehd-boundary-capture-003-to-004.zip`). The archive contents and per-AU provenance are the same as for a single-boundary capture. A single number remains valid for backwards compatibility. Duplicate boundary numbers are collapsed; every boundary is validated as a supported CC=5/CC=6 connection before the source pass begins.

Captures are retained in memory until the shared source pass completes. The existing 64 MiB outgoing and 8 MiB incoming limits apply to each boundary, with an additional 512 MiB aggregate payload limit across the batch. If the aggregate limit is exceeded, the diagnostic run fails without writing a partial set of boundary archives. Capture does not alter AU selection or the source stream.

## Build and test

Requires Rust 1.88 or later.

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo build --release
```

GitHub Actions runs formatting, tests and release builds on Linux and Windows for pull requests and the default branch.

## Limitations

- The PCM strategy compares decoded PCM at supported PlayItem joins; the output-timing strategy trusts the native TrueHD decoder's duplicate-time flag across the trimmed stream; `none` performs no duplicate analysis or removal. Neither matching strategy is a guarantee of player interoperability.
- A decoder duplicate-time flag is a candidate classification supplied by the decoder; the selector retains the first trimmed AU because it has no preceding AU, but does not veto later flagged AUs based on major-sync status.
- Interleaved elementary-stream ordering has not yet been validated against a trusted real-disc reference stream.
- The tool does not create an MKV. Use MKVToolNix separately to mux the resulting elementary audio with video.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not automated.

## License

MIT.



