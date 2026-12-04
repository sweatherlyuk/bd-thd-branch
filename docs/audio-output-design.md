# Audio reconstruction and output contract

## Objective

Given an explicitly selected MPLS playlist and accessible extracted BDMV files, reconstruct the playlist's intended audio as a clean elementary stream—the result expected from a non-seamless-branching authoring of the same presentation.

The primary work is **content selection and bitstream integrity**, not timestamp rewriting:

1. Identify the selected audio PID and split its validated TrueHD AUs and AC-3 core frames.
2. Trim each PlayItem to its MPLS IN/OUT presentation interval.
3. At seamless connections, select the correct boundary frames using the per-codec accumulated-excess model.
4. Assemble the selected original compressed frame payloads in playlist order (or source presentation order for the interleaved TrueHD/AC-3 representation).
5. Audit the resulting TrueHD stream and repair only dependent integrity fields when the new concatenation invalidates lossless checks.

Do not modify valid audio-frame timing fields merely to make a PTS report appear continuous. Source PES PTS values are retained as provenance and used to reconstruct presentation order and MKV timing metadata. The external timing sidecar is a container concern, separate from the audio elementary stream.

## Output layouts

The `process` command requires an explicit `--audio-layout`:

- `separate`: playlist-level TrueHD and AC-3 elementary streams.
- `interleaved`: one elementary stream containing selected TrueHD AUs and AC-3 core frames merged by reconstructed playlist presentation time.
- `both`: produce both layouts.

The interleaved layout remains experimental until compared with a real-disc reference and tested through the intended muxing/playback path. No MKV muxing is performed by the application.

## Frame selection and source timing

MPLS IN/OUT timestamps are 45 kHz values. CLPI CPI/EP_map entries identify transport random-access points, not exact audio-AU splice positions.

A frame's PTS is anchored only when its start coincides with a PES elementary-payload boundary (or the recognized initial TrueHD timestamp prefix). The containing PES PTS is retained separately and is not assumed to be the frame PTS. Between anchors, timestamps are propagated using exact decoded sample/frame durations in the common rational sub-tick timebase. Ambiguous or discontinuous per-clip timelines fail closed.

For each PlayItem, trim to the frame interval needed to cover IN/OUT and the boundary candidates. At each connection condition 5, apply the accumulated-excess selection model independently to TrueHD and AC-3. Condition 6 preserves the logically continuous audio frames. Condition 1 is refused rather than flattened into one continuous track.

The source frame PTS values are clip-local. Any playlist-wide comparison, interleaved ordering, or MKV timecode generation must first map them relative to their PlayItem IN point and add the cumulative duration of preceding PlayItems. Never compare raw PTS values from different clips as if they shared one clock epoch.

## Elementary-stream assembly and integrity

Selected frame byte ranges are copied from the source elementary payloads. TrueHD compressed audio payloads are not re-encoded.

Concatenating selected TrueHD AUs can invalidate lossless-check state and enclosing integrity fields. The default output validation therefore parses/decodes the assembled candidate, calculates the PCM-derived lossless accumulator, and checks restart-header lossless values. When mismatches are found, the repair pass updates only the affected restart-header lossless-check byte and the dependent restart-header/substream integrity fields whose offsets can be established safely. It then reparses/redecodes the repaired candidate and refuses to publish if parse/decode errors or lossless-check mismatches remain. It fails closed when header association or protected substream boundaries cannot be proven.

TrueHD block-tree parsing and PCM decoding use the experimental upstream `truehd` crate. The project contains its own lossless accumulator, restart-header bit locator, integrity calculations, and patching logic; it is not an independent full TrueHD entropy decoder.

AC-3 frame headers, frame sizes, and CRC regions are checked during splitting and again on selected output frames. When FFmpeg is available, the assembled separate AC-3 output is also decoded as an additional check.

## Container timing

Raw elementary streams do not carry the original PES PTS values. For MKV muxing, the application writes MKVToolNix v2 timestamp sidecars. Per-frame timestamps are derived from the conservative PES anchors and exact frame durations, mapped from each PlayItem IN point onto cumulative MPLS playlist duration. The first timestamp is normalized to zero; a separate initial sync offset is reported relative to the first PlayItem IN point.

These sidecars affect Matroska packet timestamps only. They do not alter the compressed TrueHD or AC-3 frame bytes or rewrite audio-frame timing syntax. The mapping and exact `mkvmerge` invocation remain subject to validation against real-disc samples and the intended playback path.

## Diagnostics

- `audio-audit.json` / `audio-audit-changes.csv`: only source frames omitted by IN/OUT trimming or branch selection.
- `truehd-branch-timing.json` / `.csv`: boundary AUs, source/PES PTS provenance, and accumulated-excess decisions.
- `truehd-pcm-boundary.json`: decoded PCM edge samples and local variation around each selected TrueHD seam. This is diagnostic evidence, not a perceptual pass/fail oracle.
- TrueHD lossless-check and parser/decoder results; AC-3 CRC and optional FFmpeg decode results.
- Separate TrueHD/AC-3 timeline continuity is checked on the playlist-mapped timeline. A single continuity score is not meaningful for the interleaved TrueHD+AC-3 representation because the two frame families are parallel representations rather than consecutive audio segments.

Diagnostics help investigate correctness but do not replace reference-disc comparison.

## Acceptance tests still required

- Synthetic tests for frame parsing, false/truncated boundaries, PES splits, PTS wrap, both sample-rate families, repeated clips, gaps, overlaps, and branch transitions.
- Real authorized BDMV fixtures with explicitly selected MPLS playlists.
- Compare selected output against a trusted reference decode: sample counts, alignment, and PCM content.
- Validate MKVToolNix timecode sidecars and the resulting MKV using independent decode/playback paths.
- Test on at least one real seamless-branching disc with both TrueHD and AC-3 core output.
