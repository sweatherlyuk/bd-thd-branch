# bd-thd-branch

Experimental Blu-ray seamless-branch audio reconstruction for accessible, authorized extracted BDMV folders.

The tool can produce **separate TrueHD and AC-3 tracks**, **one interleaved TrueHD/AC-3 elementary stream**, or **both layouts**. Use MKVToolNix `mkvmerge` to mux the selected audio output with the video. It does not create an MKV itself.

## Implemented

- The user explicitly supplies the MPLS playlist; no playlist is auto-selected.
- Primary MPLS PlayItem/STN parsing, bounded CLPI ProgramInfo and SequenceInfo parsing, and primary CPI/EP_map access-point parsing.
- TrueHD PID discovery by corroborating PlayItem STN and CLPI stream metadata. Ambiguous PIDs fail closed.
- PID-based PES demux from 188-byte TS and 192-byte M2TS, with transport/continuity counters, per-PES elementary byte ranges and unwrapped 33-bit PTS values.
- Per-PlayItem extraction to combined elementary payload `.es` files, with adjacent `.pes.json` timing and `.item.json` playlist metadata sidecars.
- Mixed TrueHD/AC-3 separation. AC-3 frames are accepted only when the A/52 header/frame-size and both CRC regions validate. The remaining payload must be a contiguous extractor-framed TrueHD AU sequence, apart from a recognized initial 16-byte SMPTE timestamp prefix.
- Per-frame timing. A PTS anchor is accepted only when a frame begins exactly at a PES elementary-payload boundary (or immediately after the recognized initial TrueHD timestamp prefix). Frame times are propagated forward/backward using exact sample-derived durations. A 1/1568th-of-a-90-kHz-tick timebase represents supported 32/44.1/48/88.2/96/176.4/192-kHz sample-rate families without rounding drift. Conflicting anchors or discontinuities greater than one 90-kHz tick are rejected.
- MPLS IN/OUT trimming, per-codec accumulated-excess branch selection, and playlist-wide planning. TrueHD and AC-3 maintain independent excess counters.
- Connection handling: condition 5 applies the audio splice selection; condition 6 preserves the already logically continuous audio frames; condition 1 (non-seamless) is refused rather than flattened into a continuous elementary stream.
- Playlist candidate assembly copies selected original AU/frame payloads. If lossless-check mismatches are found, only the affected TrueHD restart-header and enclosing integrity fields are rewritten; compressed audio payloads remain unchanged. AC-3 output is revalidated frame-by-frame. The final assembled-stream TrueHD audit, automatic repair, and post-repair validation run by default; `--skip-output-file-validation` skips all three.
- One-command `process` pipeline with mandatory `--audio-layout separate|interleaved|both`; lower-level `collect`, `plan`, and `assemble` stages remain available for diagnostics.

## Quick start

Rust 1.88 or later:

```sh
cargo test
cargo build --release
```

The binary supports Windows and Linux.

### Scan playlist and indexed access points

Use `scan` to audit an explicitly selected playlist and its referenced files before extraction. The report compares each PlayItem's audio STN PIDs with CLPI ProgramInfo, lists corroborated TrueHD PID candidates, and—when the CLPI CPI section is valid and the STC mapping is unambiguous—reports the nearest indexed EP_map access point at or before the PlayItem IN and OUT timestamps. These are indexed seek points, not exact frame cut positions. Unsupported or malformed CPI data and ambiguous mappings are reported instead of guessed.

```sh
# Linux
bd-thd-branch scan /media/mydisc 00001 --json scan-report.json

# Windows
bd-thd-branch scan "D:/Rips/MyDisc" 00001 --json scan-report.json
```

### Process playlist audio

The user must supply the intended playlist explicitly. Use its numeric identifier (e.g. `00001`) or the filename (`00001.mpls`); a numeric identifier is resolved under `BDMV/PLAYLIST`:

```sh
# Linux
bd-thd-branch process /media/mydisc 00001 --output-dir process-output --audio-layout separate --json process-output/process-report.json

# Windows
bd-thd-branch process "D:/Rips/MyDisc" 00001 --output-dir process-output --audio-layout separate --json process-output/process-report.json
```

If the Blu-ray PES payload has a private prefix, pass `--pes-prefix N` only when that prefix length has been independently identified. The tool does not guess it.

The required `--audio-layout` selects the final files:

- `separate`: `playlist.thd` and, when present in every PlayItem, `playlist.ac3`.
- `interleaved`: `playlist.interleaved.thd`, containing the selected TrueHD access units and AC-3 core frames ordered by reconstructed presentation timestamps. This mode requires an AC-3 core throughout the playlist.
- `both`: all three files above (when an AC-3 core is present).

Every `process` run also writes `audio-audit.json` and `audio-audit-changes.csv`, plus MKVToolNix v2 timestamp sidecars for each audio output layout it creates (`playlist.truehd.timecodes.txt`, `playlist.ac3.timecodes.txt`, and/or `playlist.interleaved.timecodes.txt`). These are change-only reports: they list source TrueHD AUs and AC-3 frames omitted by PlayItem IN/OUT boundary trimming or by the seamless-branch selection plan, with PlayItem, clip, source frame index, source byte offset, PTS and reason. Frames retained unchanged are not listed, keeping the CSV small. In `interleaved` mode the changes identify the combined output; in `both` mode changes are reported against both the separate files and the interleaved file. The JSON summary includes source/output frame counts and each output's initial sync offset. Raw elementary streams do not embed per-frame PTS; the separate MKV v2 timecode sidecars carry reconstructed per-frame timing for muxing without modifying compressed audio bytes.\n\nBy default, the output directory contains only the selected playlist-level audio file(s). Use `--json PATH` to explicitly write the build report; with `--debug` and no `--json`, it is written as `build-report.json`. Per-PlayItem `.es`, `.thd`, and optional `.ac3` files, plus `.pes.json`, `.item.json`, and `.split.json` diagnostic reports, are retained only when `--debug` is supplied:
Every `process` run also writes `truehd-branch-timing.json` and `truehd-branch-timing.csv`. These contain one record per TrueHD PlayItem connection and four boundary AUs per record (last two outgoing, first two incoming): source byte offsets and lengths, reconstructed AU PTS and duration in exact 1/1568th-of-90-kHz-tick subticks, whether each AU is retained, connection condition, MPLS OUT/IN values, A_m/B_n, outgoing/incoming excess, and accumulated excess before/after the decision. The JSON includes an explicit timing-provenance note: AU PTS is anchored only when an AU begins exactly at a PES payload boundary (or the recognized initial timestamp prefix), then propagated using decoded AU durations; a PES PTS that merely contains an AU is not treated as its exact PTS. These diagnostics are written even without `--debug` and their paths are printed by the command.

```sh
bd-thd-branch process /media/mydisc 00800 --output-dir process-output --audio-layout interleaved --debug

# Skip the final assembled-stream validation pass for a faster run
bd-thd-branch process /media/mydisc 00800 --output-dir process-output --audio-layout separate --skip-output-file-validation
```

Without `--debug`, intermediate elementary payloads are held in a temporary working directory and removed after processing. The final TrueHD inspection/decoder pass over the assembled playlist runs by default, regardless of `--debug`. Playlist assembly is streamed from selected source byte ranges into temporary output files. TrueHD validation runs incrementally over bounded chunks with one persistent extractor/parser/decoder across the complete playlist; it does not first build a playlist-sized byte buffer or retain a per-access-unit report list. Interleaved output sorts compact frame descriptors and then streams each selected frame from its source file. AC-3 frames are CRC-checked individually as they are written. The JSON report includes `truehd_validation_elapsed_ms` for the parser/decoder feed time. Supply `--skip-output-file-validation` to skip it for a faster run. This does not affect whether intermediate diagnostic files are retained. The second pass can be expensive on long playlists. The report sets `truehd_inspection_performed` to `false` and leaves `truehd_parse_errors` / `truehd_decode_errors` as `null` when skipped; otherwise those fields contain the parser/decoder error counts.

### CLI help

Run the following to view the current command/option help (including the `--debug` and `--skip-output-file-validation` flags):

```sh
bd-thd-branch process --help
```

`--debug` retains intermediate per-PlayItem files and sidecars; it does not enable final TrueHD validation (validation is enabled by default). `--skip-output-file-validation` skips only the final assembled TrueHD parser/decoder pass. Demux/transport checks, frame parsing, AC-3 CRC checks, timeline construction, and branch planning still run.

Current validation coverage:

- **TrueHD:** final assembled output parser/decoder inspection and mismatch-triggered integrity repair run by default. `--skip-output-file-validation` disables the audit, repair, and post-repair validation.
- **AC-3:** headers, frame sizes, and CRC regions are validated on selected frames. If FFmpeg is available on PATH, the output AC-3 track is also decoded using FFmpeg; report status is `passed`, `failed`, or `unavailable`.
- **Timeline checks:** selected separate TrueHD and AC-3 frame timelines are audited for gaps and overlaps; counts and largest observed gaps/overlaps are included in the JSON report and printed summary. A warning indicates gap/overlap found, not an automatic fatal error.
- **Interleaved:** the report counts selected codec frames and reports timestamp ordering derived by the assembler. This is not independent reference-stream verification or a full interleaved decoder validation.
- The in-project lossless-check audit now walks parsed block/restart-header order for the selected presentation, carries the 32-bit accumulator across access units, resets it at restart headers, and derives each block contribution from the decoder's output-shifted PCM using the restart header's channel assignment. The final playlist validation reports the number of restart checks and mismatches across every decoded presentation; `inspect` reports individual expected/calculated values for its selected presentation.
- When the assembled playlist audit finds a lossless-check mismatch, the builder now runs an in-project repair pass before publishing the candidate. It cross-checks every CRC-valid bit-scanned restart header against the parsed presentation/block sequence, derives each substream's exact range from the directory end pointers and extra-data offset, updates the restart-header CRC, and recalculates the enclosing substream parity/CRC where present. It then reparses and decodes the rewritten stream and refuses to publish if parser/decoder errors or lossless-check mismatches remain. Ambiguous header association or unprovable substream boundaries fail closed.
- This is a targeted integrity repair, not a substitute for reference-disc comparison: the compressed audio payload is not re-encoded, and independent PCM equivalence, Blu-ray player interoperability, and real-disc regression coverage remain unverified.

 AC-3 frame headers, frame sizes, and CRC regions are checked, including selected output frames; AC-3 is not currently independently decoded for PCM/sample-count validation. The interleaved stream is frame-assembled in timestamp order and AC-3 frames are CRC-validated, but no full mixed-stream decoder or independent continuity audit is performed. Timing checks are based on reconstructed frame timelines and conservative PES PTS anchors; they are not reference-disc/PCM verification.

The build fails closed on ambiguous TrueHD PIDs, incomplete or unknown frame timing, discontinuous per-clip timelines, unsupported non-seamless joins, or inconsistent AC-3 core presence across PlayItems.

### Mux with MKVToolNix

For \`separate\` and \`both\`, use \`truehd_mkvmerge_sync_ms\`, \`ac3_mkvmerge_sync_ms\` (if present), and the generated \`playlist.truehd.timecodes.txt\` / \`playlist.ac3.timecodes.txt\`. For \`interleaved\`, use \`interleaved_mkvmerge_sync_ms\` with \`playlist.interleaved.timecodes.txt\`. The report includes a suggested command with these sidecars.

\`\`\`sh
mkvmerge --timestamp-scale -1 -o output.mkv video.mkv \
  --timestamps 0:playlist.truehd.timecodes.txt --sync 0:<THD_SYNC_MS> playlist.thd \
  --timestamps 0:playlist.ac3.timecodes.txt --sync 0:<AC3_SYNC_MS> playlist.ac3
\`\`\`

Omit the AC-3 input and its timecode option if no AC-3 output was generated. For raw AC-3/TrueHD inputs the track ID is normally 0; confirm with \`mkvmerge --identify\` if needed. MKV v2 timecodes contain one millisecond timestamp per output audio packet, are normalized so the first packet is at 0 ms, and are derived by mapping each frame's reconstructed PTS relative to its PlayItem IN point onto cumulative MPLS PlayItem durations. The separate \`--sync\` value retains the first packet's offset relative to the first PlayItem IN point. The timestamp sidecar therefore overrides mkvmerge's inferred packet timing; it does not replace the \`--sync\` offset. Millisecond rounding can introduce up to 0.5 ms rounding error per timestamp. This mapping and mkvmerge packetization—especially the interleaved elementary stream—still need validation against real-disc samples.

### Lower-level workflow

For debugging, the stages can be run separately:

1. `extract` is an explicit diagnostic command: it writes per-PlayItem `.es` and timing/metadata sidecars, and attempts the split automatically.
2. `collect --codec truehd` (and separately `--codec ac3`) combines `.split.json` timeline objects in PlayItem-index order.
3. `plan` applies the branch-selection rules for that codec.
4. `assemble` writes the selected original frame byte ranges to a playlist-level candidate track.

`split-clip` is available for per-clip retries; it reads adjacent `.pes.json` and `.item.json` sidecars. `inspect-mixed` reports TrueHD AU ranges and AC-3 frame candidates. `inspect` diagnoses an already extracted TrueHD stream.

## Important limitations

- This is still experimental. The PTS anchoring rule is conservative and must be checked against real Blu-ray PES packetization. If a frame cannot be anchored/propagated safely, the tool refuses to create a timeline instead of guessing.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not fully automated.
- **TrueHD restart-header/lossless-check repair is not implemented.** The assembler copies original AUs unchanged. With default output validation enabled, it reports parser/decoder warnings but does not patch a lossless-check byte or restart-header CRC.
- No trusted reference PCM comparison, real-disc fixture validation, or MPC-HC/VLC/Plex interoperability testing has been performed. The generated tracks are candidates for testing, not certified corrected audio.
- The `truehd` dependency is the experimental parser/decoder from [truehdd/truehdd](https://github.com/truehdd/truehdd/tree/main/truehd).

Never treat a passing parse or CRC check as proof of correct presentation. Validate both decoded tracks against a trusted reference PCM decode and test the resulting MKV in independent players.

The library now also includes a restart-header locator that scans bit offsets for the 14-bit restart sync words, checks the variable-length header structure, validates the channel-assignment permutation and verifies the restart-header CRC before returning offsets. A separate PCM accumulator accepts sample-major, output-shifted decoded PCM plus the restart header's matrix-to-output channel assignment and computes the format's folded lossless-check input. The restart-header patcher updates the lossless-check byte and its CRC transactionally.

### TrueHD integrity-repair primitives

The library exposes an in-house bit-level integrity layer (`verify_restart_integrity` and `patch_restart_integrity`). It checks the lossless-check byte, restart-header CRC, substream parity byte, and substream CRC using explicit absolute bit ranges. Verification is read-only and reports expected versus actual values. Patching stages changes in a temporary buffer and commits them only after all layout checks and calculations succeed, so invalid layouts cannot partially modify the source bytes.

These functions are deliberately low-level: callers must already know the exact syntax-derived field offsets and supply the decoded-PCM lossless accumulator since the previous restart header. The project does **not** yet have a complete access-unit/substream syntax walker that associates every located restart header with its substream envelope, and the PCM accumulator is not yet driven by the playlist decoder pass. The repair functions are not invoked by playlist assembly. They therefore do not yet fix the FFmpeg “Lossless check failed” warnings on generated streams.

## Safety

The tool operates on accessible extracted folders. It does not decrypt discs or circumvent DRM.

## License

This application is MIT-licensed. The `truehd` dependency is separately licensed; see its upstream repository for license and notices.
