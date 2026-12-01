# Corrected audio output contract

The application does not need to create an MKV. The user will mux elementary audio tracks with MKVToolNix `mkvmerge`.

For a selected MPLS playlist, `process` requires an explicit `--audio-layout` value:

1. **`separate`:** playlist-level TrueHD (`.thd`) and AC-3 (`.ac3`) elementary streams.
2. **`interleaved`:** one playlist-level elementary stream containing selected TrueHD access units and AC-3 core frames merged by reconstructed presentation timestamp.
3. **`both`:** write both the separate tracks and the interleaved elementary stream.

Interleaved output is currently a candidate stream: ordering is derived from reconstructed frame timestamps, and it has not yet been validated against a real-disc reference stream. Raw elementary streams do not embed PES timestamps; the report records the initial sync offset, but this first implementation does not recreate timestamped PES packets. The command must never silently discard the AC-3 core. Interleaved and both modes fail if the playlist does not contain an AC-3 core consistently across all PlayItems. The JSON report identifies the selected layout, output files, frame counts, timing basis and warnings.

Per-PlayItem intermediate files (`.es`, per-clip `.thd`/`.ac3`, and PES/PlayItem/split JSON sidecars) are retained only when `process --debug` is supplied. Otherwise they are created in a temporary working directory and removed after assembly. The final assembled-playlist TrueHD inspection/decoder pass runs by default, whether or not `--debug` is supplied. Supply `--skip-output-file-validation` to skip it for a faster run. This is independent of intermediate-file retention. The second pass can be expensive on long playlists. The report exposes `truehd_inspection_performed` and `output_file_validation_skipped`; parse/decode error counts are `null` when validation was skipped and numeric when it ran.

## Current validation coverage and CLI flags

Use `bd-thd-branch process --help` for the command's generated help, including descriptions for `--debug`, `--skip-output-file-validation`, `--pes-prefix`, and `--json`.

- Final playlist TrueHD parser/decoder inspection is enabled by default. `--skip-output-file-validation` skips that final pass only; it does not disable earlier demux, transport, framing, CRC, timing, or branch-selection checks.
- AC-3 header/frame-size and CRC validation is performed while splitting and again on selected output frames. When FFmpeg is available on PATH, the assembled AC-3 output is also decoded to a null sink; JSON reports `passed`, `failed`, or `unavailable` with details.
- Selected separate TrueHD and AC-3 timelines are audited for gaps and overlaps and their counts/largest values are reported. These checks are diagnostics and gap/overlap findings produce warnings rather than claiming a reference match.
- Interleaved output reports its frame count and timestamp ordering as constructed by the timestamp-sorted assembler. This is not independent validation against a reference interleaved stream, nor a full decode of the mixed elementary stream.

- Interleaved output is assembled from frame descriptors in reconstructed timestamp order. AC-3 CRC checks apply to selected AC-3 frames, but a full interleaved decoder/timeline audit is not implemented.
- Timing and branch planning checks reject unresolved timing and known discontinuities as described above. They are conservative reconstruction checks, not reference-disc timing verification or PCM equivalence proof.

Playlist assembly writes selected byte ranges directly to temporary files in bounded chunks. The complete playlist TrueHD stream is fed through one persistent extractor/parser/decoder as those bytes are written, preserving state across PlayItem boundaries without retaining a playlist-sized output buffer or per-AU report vector. Interleaved output retains only sorted frame descriptors and streams payload ranges from source files. AC-3 output is CRC-checked one selected frame at a time. The build report records the time spent feeding the TrueHD validator in `truehd_validation_elapsed_ms`.

## Elementary-stream model

A Blu-ray TrueHD PID may carry a combined elementary stream containing AC-3 core frames interspersed with TrueHD access units. These are two distinct frame families in one PID, not one undifferentiated TrueHD byte stream.

The splitter must operate on validated frame boundaries:

- TrueHD AUs use the 2-byte length field in the AU header (length in 16-bit words), with the remaining AU header/timing and substream directory validated before accepting the boundary. Major-sync and AU-header checks must be recorded.
- AC-3 frames must be recognised by parsing a valid AC-3 sync/header and deriving the complete frame size from the AC-3 header's `fscod`/`frmsizecod` table. A sync word alone is insufficient because byte patterns can occur inside other payloads.
- The candidate frame must fit in the available data and the following boundary must be plausible. Ambiguous framing must fail closed rather than scan-and-strip sync words.
- The split must preserve original source offsets and PES/PTS provenance for every extracted unit.

## Playlist timing and branch reconstruction

MPLS in/out times are in 45 kHz units. CLPI CPI/EP_map entries provide transport-stream random-access locations, not exact audio AU boundaries. They may narrow the search but must not be treated as exact AU splice points.

For every selected PlayItem, the implementation must map elementary frame boundaries back to transport packet positions and PES timestamps, then determine the AU/frame interval actually presented by the playlist. At each seamless connection it must apply the branch selection algorithm using accumulated TrueHD audio excess and retain the selected AU identities in playlist order. AC-3 core frames must be selected against the same presentation timeline; they must not simply be concatenated from each clip.

TrueHD AU timing must use the stream's timing fields and decoded sample duration where available, with sample-rate family handled correctly (48 kHz family versus 44.1 kHz family). Do not assume all streams use the 48 kHz family or assign timestamps by byte offset.

## Output timing for mkvmerge

Raw elementary streams do not contain a complete external packet timestamp track for Matroska muxing. The final export must therefore also produce a timestamp sidecar in a format accepted by the chosen MKVToolNix workflow, or provide an equivalent explicit per-frame timestamp file. The report must identify the timebase, first timestamp, duration/interval policy, and any discontinuities. TrueHD and AC-3 timestamps must be derived independently from their source timing and aligned to the same playlist presentation timeline.

No guessed constant-rate timestamps may be emitted when source timing is ambiguous. Document the exact `mkvmerge` invocation in the README after the sidecar format has been verified against a real file.

## Validation gates before enabling export

- Unit tests for AC-3 frame-size parsing, TrueHD AU-length parsing, mixed-stream splitting, truncated frames, false sync words, and split frames crossing PES packets.
- Synthetic multi-PlayItem tests covering overlaps, gaps, repeated clips, branch transitions, timestamp wrap, and both sample-rate families.
- Real, user-authorized BDMV fixture tests using the explicitly supplied MPLS.
- Decode the exported TrueHD and AC-3 independently and compare both against a trusted reference decode of the intended playlist presentation. Compare sample counts, alignment, and PCM content, not just parser checks.
- Verify the resulting streams and timestamp sidecars with MKVToolNix and at least two independent playback/decoding paths.

The `process` command runs the extraction, split, timing, branch-planning and assembly stages. Its required `--audio-layout` argument selects `separate`, `interleaved`, or `both`. It does not repair TrueHD restart headers or certify reference correctness. Keep all outputs labelled as candidates until real-disc fixtures, trusted PCM comparison and independent player tests pass. Never describe diagnostic per-clip payloads as corrected playlist tracks.
