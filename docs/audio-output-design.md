# Corrected audio output contract

The application does not need to create an MKV. The user will mux elementary audio tracks with MKVToolNix `mkvmerge`.

For a selected MPLS playlist, the final processing command must produce one of:

1. **Combined output:** one corrected TrueHD elementary stream retaining the associated interleaved AC-3 compatibility core, but only if both substreams can be reconstructed with independently verified packet boundaries and timing.
2. **Split output:** one corrected TrueHD elementary stream and one separately corrected AC-3 elementary stream. This is the required fallback whenever combined interleaving cannot be retained safely.

The command must never silently discard the AC-3 core. The JSON report must state which mode was produced, identify each output file, report its packet/AU counts and timing basis, and record warnings. A missing or ambiguous AC-3 core must be explicit.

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

The `process` command now runs the extraction, split, timing, branch-planning and assembly stages and writes separate playlist-level `.thd` and `.ac3` candidate tracks. It does not repair TrueHD restart headers or certify reference correctness. Keep the outputs labelled as candidates until real-disc fixtures, trusted PCM comparison and independent player tests pass. Never describe diagnostic per-clip payloads as corrected playlist tracks.
