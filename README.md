# bd-thd-branch

Experimental reconstruction of playlist-level audio from accessible, authorized Blu-ray BDMV folders.

## Objective

Produce TrueHD and AC-3 audio tracks as they would likely have been authored on a non-seamless-branching disc:

- select the audio access units/frames presented by the explicitly selected MPLS playlist;
- remove repeated or overlapping boundary audio according to the implemented seamless-branch selection model;
- preserve the compressed audio payloads wherever possible; and
- repair only dependent TrueHD integrity fields when assembly makes their lossless checks invalid.

The objective is a correct, integrity-valid audio elementary stream. Rewriting audio-frame timing is **not** part of branch repair. Blu-ray PES PTS values are retained as source timing evidence and can be exported separately as MKVToolNix v2 timestamp sidecars. Those sidecars affect Matroska packet timestamps, not the TrueHD or AC-3 frame bytes.

The application does not create an MKV. Use MKVToolNix `mkvmerge` to mux the audio output with video.

## Implemented

- Explicit MPLS selection; the tool never guesses which playlist is intended.
- MPLS PlayItem/STN parsing, CLPI ProgramInfo/SequenceInfo parsing, and CPI/EP_map access-point parsing.
- TrueHD PID discovery by corroborating PlayItem STN and CLPI stream metadata; ambiguous candidates fail closed.
- PID-based PES demux from 188-byte TS and 192-byte M2TS, with transport/continuity checks, elementary byte ranges, and unwrapped 33-bit PTS values.
- Mixed TrueHD/AC-3 splitting on validated frame boundaries. AC-3 frames require valid A/52 headers, frame sizes, and both CRC regions. The remaining payload must be a contiguous extractor-framed TrueHD AU sequence, apart from the recognized initial 16-byte SMPTE timestamp prefix.
- Per-frame timing reconstructed from conservative PES PTS anchors and exact decoded sample/frame durations. PTS is anchored only when an AU/frame begins at a PES elementary-payload boundary (or after the recognized initial TrueHD prefix); containing-PES PTS alone is not treated as an exact frame timestamp.
- MPLS IN/OUT trimming and independent accumulated-excess branch selection for TrueHD and AC-3. The planner selects frame identities; it does not rewrite their PTS or compressed audio payload.
- Connection handling: condition 5 applies the audio splice selection; condition 6 preserves logically continuous audio; condition 1 (non-seamless) is refused rather than flattened into one continuous elementary stream.
- Playlist assembly copies selected original frame byte ranges. TrueHD lossless-check mismatches trigger a targeted repair of the affected restart-header lossless-check byte and dependent restart/substream integrity fields; compressed audio payloads are not re-encoded.
- Post-repair TrueHD parser/decoder and lossless-check validation. The output is not published if parsing/decoding fails, mismatches remain, or the required repair offsets cannot be established safely.
- Native AC-3 frame CRC validation and full syncframe decoding through a pure-Rust decoder; no FFmpeg installation is required.
- Separate TrueHD/AC-3 output, a timestamp-ordered interleaved TrueHD+AC-3 elementary stream, or both.
- MKVToolNix v2 timecode sidecars derived from the reconstructed playlist presentation timestamps. These are external container-timing data and do not modify audio frames.

The TrueHD block-tree parsing and PCM decoding still use the experimental [`truehd` crate](https://github.com/truehdd/truehdd/tree/main/truehd). The lossless accumulator, restart-header locator, integrity calculations, and patching logic are implemented in this project; this is not an independent in-house TrueHD entropy decoder.

## Build

Rust 1.88 or later:

```sh
cargo test
cargo build --release
```

GitHub Actions checks formatting, tests, and release builds on Linux and Windows, and uploads the binaries as workflow artifacts.

## Scan a playlist

`scan` audits an explicitly selected playlist and its referenced files. It compares each PlayItem's audio STN PIDs with CLPI ProgramInfo and reports every parsed CPI EP_map association (PID, `EP_stream_type`, and coarse/fine entry counts). For a matched TrueHD PID, it also checks that the map's `EP_stream_type` agrees with the STN category (3 for primary audio, 4 for secondary audio). When the CPI map and STC mapping are usable, it reports the indexed seek point at or before the PlayItem IN/OUT timestamps. The lookup is constrained by the selected STC's presentation-time range and source-packet interval (ending at the next STC or ATC boundary when present). These EP_map points are random-access index locations, not exact audio-frame splice positions or proof of seamless audio.

```sh
bd-thd-branch scan /media/mydisc 00001 --json scan-report.json
```

## Collect timing diagnostics without building audio tracks

For timing investigation, use the dedicated `timings` command:

```sh
bd-thd-branch timings /media/mydisc 00800 --output-dir timing-output
```

This reads the selected playlist's source M2TS clips, demultiplexes the selected TrueHD PID, parses/splits the mixed TrueHD/AC-3 payload in memory, and runs the same AU timing, branch, PCM-edge and AV-boundary analysis as `process`. It writes the video timing reports, audio AU timing JSON/CSV, TrueHD branch timing JSON/CSV, TrueHD PCM boundary JSON, TrueHD internal-clock timing JSON/CSV, and AV boundary JSON. It does **not** write per-clip `.es`, `.thd`, `.ac3`, `.pes.json`, `.item.json`, or `.split.json` files, and does not assemble or validate candidate playlist tracks.

The internal-clock report records each AU's 16-bit `input_timing`, each parsed restart header's 16-bit `output_timing`, unsigned modulo-65,536 deltas alongside their signed shortest-delta interpretation, decoded-sample progression from the preceding major sync, candidate output-clock discontinuities, truehdd's own parser-reported branch AU/advance/failed conditions, and the boundary offset/padding arithmetic used in the Media3 MAT-packer investigation. These are diagnostic measurements only; they do not alter the branch planner's AU drop/retain decisions. The 64-bytes-per-sample carried-padding estimate is an observed MAT-packer model, not a normative Blu-ray rule.

In a normal `process --debug` run, timing reports are now written before the staged per-clip debug files are copied into the output directory. This makes the reports available first without changing the source data or final assembly workflow. The per-clip split/decode work is still required to derive accurate AU durations and decoded PCM edges.

## Process playlist audio

The playlist must be supplied explicitly as a numeric identifier, MPLS filename, or path. A numeric identifier is resolved under `BDMV/PLAYLIST`.

```sh
bd-thd-branch process /media/mydisc 00800 --output-dir process-output --audio-layout separate --json process-output/process-report.json
```

If the Blu-ray PES payload has a private prefix, pass `--pes-prefix N` only when that prefix length has been independently identified. The tool never guesses it.

The required `--audio-layout` selects the output:

- `separate`: `playlist.thd` and, when present consistently across the playlist, `playlist.ac3`.
- `interleaved`: `playlist.interleaved.thd`, containing selected TrueHD AUs and AC-3 core frames ordered by reconstructed playlist presentation time. This remains a candidate layout pending real-disc/reference validation.
- `both`: produce both layouts.

### Timing and MKV muxing

Raw elementary streams do not carry the original per-frame PES timestamps. The tool therefore writes MKVToolNix v2 timestamp sidecars for each requested output layout:

- `playlist.truehd.timecodes.txt`
- `playlist.ac3.timecodes.txt`
- `playlist.interleaved.timecodes.txt`

The sidecars are derived from PES PTS anchors and exact frame durations, mapped from each PlayItem IN point onto cumulative MPLS playlist duration. They preserve the reconstructed presentation timing externally; they do not rewrite any audio-frame timing field. The first sidecar timestamp is normalized to zero, and the report's corresponding `*_mkvmerge_sync_ms` value carries the initial offset from the first PlayItem IN point.

The generated `mkvmerge` command in the JSON report shows the suggested use of the sidecars and sync offsets. The mapping and muxing workflow still require validation against real-disc samples and MKVToolNix playback; do not treat the sidecars as proof of reference-player timing.

### Reports and diagnostics

Every `process` run writes:

- `audio-audit.json` and `audio-audit-changes.csv`: source frames omitted by PlayItem IN/OUT trimming or branch selection. Retained frames are not listed.
- `audio-timing.json`: compact per-PlayItem summaries for TrueHD and AC-3, including first/last AU PTS and durations, playlist-mapped edge times, AU counts, timestamp provenance, and whether edge AUs cross MPLS IN/OUT. The detailed `audio-timing.csv` (one row per AU in the trimmed boundary timeline) is now emitted only with `--debug`.
- `truehd-branch-timing.json` and `truehd-branch-timing.csv`: branch-boundary AUs, their source/PES PTS provenance, selection decisions, and accumulated-excess arithmetic.
- `truehd-internal-timing.json`, `truehd-internal-timing.csv`, and `truehd-internal-boundaries.csv`: per-AU 16-bit TrueHD input clocks, restart-header output clocks, modular clock progression from major sync, candidate clock jumps, and the derived boundary offsets/carried-padding estimate. These diagnostics do not change AU selection.
- `video-timing.json` and `video-timing-boundaries.csv`: compact per-PlayItem video summaries and one record per adjacent PlayItem boundary. The native parser supports AVC, HEVC and MPEG-2 access-unit detection and confirms whether the detected units are progressive frame pictures or unsupported field pictures. An individual picture PTS is accepted only when its PES carries a PTS and exactly one coded-picture start is found in that PES. When every progressive picture has its own PTS anchor, each picture's natural duration is derived from the next picture PTS in presentation order; this does not require a fixed-cadence SPS/VUI declaration and does not interpolate missing timestamps. The final source-clip picture's natural duration is inferred from the mean of adjacent picture-PTS intervals only when the complete source-clip sequence demonstrates stable cadence (all intervals span no more than one 90 kHz tick). This preserves fractional-tick cadence such as alternating 3,753/3,754-tick intervals. Variable/inconsistent cadence leaves the natural duration unknown. The inferred natural end is reported separately from the effective selected end clipped at the PlayItem's exclusive MPLS OUT endpoint. Each PlayItem reports the outgoing picture's natural end separately from its effective end clipped at MPLS OUT, and maps the incoming first picture from its clip-local PTS relative to MPLS IN. Boundary CSV/JSON distinguish the natural adjacent-picture interval gap/overlap from a gap between the outgoing PlayItem OUT endpoint and the incoming first picture. Interlaced/field sequences, missing anchors, duplicate PTS and non-increasing presentation timestamps remain indeterminate. Optional diagnostic fields that cannot be measured are omitted rather than serialized as `null`. Detailed `video-timing-pes.csv` and `video-timing-access-units.csv` are emitted only with `--debug`.
- `av-boundaries.json`: one record per adjacent PlayItem pair, combining video picture continuity, selected TrueHD/AC-3 AU interval continuity, and audio AU edge offsets relative to the actual outgoing/incoming video picture edges when those are measurable. Non-zero audio/video edge offsets are measurements, not automatic failures: audio AU durations need not equal video picture durations.
  - `truehd-pcm-boundary.json`: complete decoded PCM sample matrices for the final two timeline AUs of every outgoing PlayItem and first two timeline AUs of every incoming PlayItem, including AUs dropped by branch selection, plus compact seam summaries. Each AU includes source/timing identity and its selection status. This is a waveform diagnostic, not a perceptual or player-level pass/fail test.
- The MKVToolNix v2 timestamp sidecars described above.

Use `--debug` to retain per-PlayItem `.es`, `.thd`, optional `.ac3`, and PES/PlayItem/split JSON intermediates. Without `--debug`, these intermediates are held in a temporary directory and removed after processing. With `--debug` and no explicit `--json` path, the build report is written to `build-report.json`.

The final assembled TrueHD parser/decoder and lossless-check validation runs by default, independently of `--debug`. It can be expensive on long playlists. `--skip-output-file-validation` explicitly skips the final audit, any mismatch-triggered repair, and post-repair validation; it does not skip transport checks, frame parsing, AC-3 CRC checks, timeline construction, or branch planning.

## Validation and limitations

- A passing parser, CRC, or lossless-check audit is necessary but does not prove that the selected frames are the correct ones for a real disc.
- The PCM boundary report is diagnostic only; it does not establish perceptual continuity.
- Video timing is native and diagnostic-only. TS packets, PES packets and coded-picture access units are reported as distinct counts; decoded-frame counts are not claimed because the tool does not decode video. Absolute picture PTS is sourced from the PES PTS only where one picture starts in that PES. For a fully timestamped progressive picture sequence, each picture's duration is the difference to the next picture PTS after sorting in presentation order. This handles variable 90 kHz tick rounding (for example alternating 3,753/3,754-tick intervals) without forcing one rounded duration onto every picture. The final picture in a source clip has an inferred natural duration only when the complete source-clip sequence demonstrates stable cadence: all adjacent PTS intervals must span no more than one 90 kHz tick. The mean of those intervals is used, preserving fractional-tick cadence such as alternating 3,753/3,754-tick intervals. Variable or inconsistent cadence leaves the final natural duration unknown. Its inferred natural end remains distinct from its effective selected end clipped at the exclusive MPLS OUT endpoint. At a PlayItem boundary, the natural end of the outgoing picture is kept distinct from the selected interval end clipped at MPLS OUT; incoming PTS is mapped relative to MPLS IN. The report therefore exposes both natural picture-interval gap/overlap and the actual gap from the playlist OUT endpoint to the incoming first picture. Multiple pictures in one PES, missing PTS, unconfirmed picture structure, interlaced/field pictures, duplicate PTS or non-increasing presentation timestamps leave the affected verdict indeterminate. B-frame decode reordering does not by itself imply a presentation discontinuity. This remains a conservative diagnostic, not a decoder-level validation; it does not alter remux or audio-frame selection.
- The separate TrueHD and AC-3 timeline checks use playlist-mapped timestamps. The mixed/interleaved TrueHD+AC-3 output is not assigned a single gap/overlap continuity score because its two frame families are parallel representations, not one sequential audio timeline.
- Interleaved elementary-stream ordering and MKV packetization have not yet been validated against a trusted reference stream.
- Reference-disc comparison, independent PCM equivalence, and Blu-ray player interoperability remain outstanding acceptance tests.
- Multi-angle alternate-clip resolution and every Blu-ray-specific private PES framing variant are not fully automated.
- TrueHD parsing/decoding depends on the experimental upstream crate; the in-project repair is targeted integrity repair, not a complete independent TrueHD decoder.

The tool fails closed on ambiguous TrueHD PIDs, unresolved frame timing, invalid per-clip frame timelines, unsupported non-seamless joins, and inconsistent AC-3 core presence across PlayItems.

Run `bd-thd-branch process --help` for current command-line options.

## Safety

The tool operates on accessible extracted folders. It does not decrypt discs or circumvent DRM.

## License

This application is MIT-licensed. The `truehd` dependency is separately licensed; see its upstream repository for license and notices.
