# Diagnostic output

Diagnostics must scale with the number of PlayItems and meaningful boundary/error events, not with the number of transport packets or audio access units in the playlist. This is an observability requirement only: it must not change frame extraction, PTS reconstruction, trimming, or the authoritative selector's decisions.

## Default diagnostic output

- **Do not create `audio-source-provenance.jsonl`.** It duplicated high-volume PES/frame information already available in focused reports and is not needed for ordinary runs.
- Keep exact PES anchors attached to live frame provenance internally for PTS reconstruction and boundary diagnostics. Do not serialize every timestamp-bearing PES start as a separate default report row.
- Record only actual dropped-frame decisions in `audio-selection.json`, including codec, PlayItem, source offset, the shared selector's reason, and the TrueHD decoder duplicate flag when applicable. Aggregate total selector decision counts; do not retain a per-frame list of kept decisions or selected-frame indices.
- Retain bounded boundary context only: the first and last two trimmed AUs per PlayItem, together with the metadata and PCM needed to explain decisions involving those frames.
- Stream per-AU timing rows to disk-backed scratch metadata files. Produce the all-frame `audio-timing.csv` only when `--full-audio-timing` is requested; otherwise remove the scratch file after ordinary summaries have been written. The optional TrueHD internal-clock report also processes AUs incrementally, retaining only four boundary records per PlayItem unless its explicit full mode is requested.
- Map extractor errors incrementally from a small recent source-mapping window per PlayItem. Do not retain a source-mapping tuple for every AU in anticipation of a possible later error.
- Aggregate leading unanchored/PUSI payload byte and packet counts per PlayItem in the prefix diagnostics.
- Keep parser/extractor failures and incomplete-tail evidence in the dedicated bounded error report.
- Use the branch-timing and PCM-boundary reports for the small before/after windows around seamless joins.

## Explicit high-volume modes

Detailed all-frame timing is available only when explicitly requested with `--full-audio-timing`. Full TrueHD internal-clock metadata is available only when explicitly requested with `--full-truehd-internal-timing`. These modes may produce large outputs and must not be enabled implicitly by ordinary diagnostics.

## Video frame counts and independent decoder validation

- `video-timing.json` distinguishes whole-clip coded-picture access-unit counts, timestamp-anchored picture counts, and the selected complete-frame count for each PlayItem.
- A PlayItem's `selected_video_frame_count` is populated only when every detected picture access unit has a valid PES PTS anchor in the analysed clip, the PTS sequence is strictly increasing within the bounded reorder window, and SPS syntax confirms that each coded picture is a complete frame.
- AVC frame structure is established from SPS `frame_mbs_only_flag`. When that flag is zero, the sequence may contain frame or field pictures; this implementation does not guess from the SPS alone and leaves complete-frame counts unavailable.
- HEVC frame/field structure is established from SPS VUI `field_seq_flag`; `frame_field_info_present_flag` is also recorded as supporting syntax provenance. A field sequence is explicitly classified as field pictures, not silently counted as full frames. An absent VUI leaves structure unconfirmed.
- The playlist-level `video_frame_count` is the sum of confirmed selected frames and is absent if any PlayItem is incomplete or unconfirmed. The CLI reports the number of timestamp-anchored coded pictures separately when a complete frame count cannot be established.
- `--decoder-video-validation` optionally invokes FFmpeg for each PlayItem's primary-video PID and counts decoded output frames whose clip-relative presentation timestamps fall in the exact half-open MPLS interval `[IN, OUT)`. The per-PlayItem decoder count and status are stored in `video-timing.json`; the playlist report and CLI show the aggregate count and whether it matches the native parser. This performs an additional source read and decode, so it is opt-in. FFmpeg is not required for normal diagnostics.

## Explicit and inferred TrueHD output clocks

A major-sync restart header supplies an explicit output-timing value. Minor-sync AUs do not carry that field; their effective output clock is inferred from the preceding major-sync value plus decoded sample progression. Compact and full internal-clock diagnostics must label each AU as `explicit_restart_header`, `inferred_from_preceding_major_sync`, or `unavailable`. The inferred value is valid for boundary interval comparison when the sample-rate and clock-epoch assumptions are compatible. A missing explicit field on a minor-sync AU is not itself an unavailable comparison.

## Guardrails

- `process` requires one explicit `--frame-matching` strategy and uses that strategy's shared boundary selector for output. `diagnose` does not accept `--frame-matching`: it evaluates PCM/TrueHD, PCM/AC-3, and output-timing/TrueHD independently from the same trimmed boundary-frame evidence gathered during one source traversal. Each pair is evaluated through the same `BoundaryFrameQueue` logic used by processing; no second Blu-ray read or playlist-wide frame collection is permitted.
- Output-timing is TrueHD-only. AC-3 is reported as not applicable for that strategy. PCM and output-timing candidates remain distinct from actual removals: each evaluation must apply its own safety rule, and diagnostics must report kept/dropped outcomes separately from overlap or similarity evidence.
- The `frame-matching.json` report is always produced by `diagnose`. It contains compact per-boundary decisions and strategy summaries. Retain only one latest trimmed frame per codec while traversing a PlayItem; after the next PlayItem's first trimmed frame arrives, evaluate the pair and release the prior payload. Retained PCM boundary evidence must scale with join count, not playlist duration.
- `audio-selection.json` remains a legacy whole-stream summary of the PCM reference pass used to ensure PCM decoding is available for every diagnostic. It is not the all-strategy result; use `frame-matching.json` for the independent per-strategy boundary outcomes.
- Retained frame metadata and PCM boundary context must remain bounded by PlayItem count, not playlist duration.
- Selector decision counts must include both kept and dropped decisions, while only dropped-frame details are retained.
- The timing scratch file must be streamed and cleaned up after use, including when the optional full CSV is not requested.
- The default run must not create `audio-source-provenance.jsonl`.
- A regression test should cover large synthetic frame counts without a playlist-wide frame metadata collection or selected-index list.

## Source-span and boundary accounting

- `frame-provenance.json` reports bounded aggregate counts for TrueHD and AC-3 frames whose compressed-byte provenance crosses logical PlayItem boundaries or physical M2TS source boundaries.
- Every completed audio frame must have contiguous physical source spans whose combined byte length equals the compressed frame length. The report includes both totals; the diagnostic run fails if the totals differ or a playlist frame lacks physical source spans.
- These counts come from the frame's actual source spans, not from PTS/duration overlap with an MPLS IN/OUT boundary. The latter remains a separate timing concept.
- `pusi-prefix.json` distinguishes leading unanchored payload (no active PES in the current PlayItem) from payload belonging to a PES that began in an earlier PlayItem. A zero leading-prefix count does not mean that no PES or codec frame crosses a PlayItem boundary.
- Video access-unit records do not yet carry complete physical source spans, so `frame-provenance.json` explicitly marks video cross-boundary frame counts as not measured rather than inferring them from per-PlayItem timing.
- The console summary labels the native-parser confirmed video-frame count after MPLS IN/OUT trimming separately from timestamp-anchored coded-picture access units. When decoder validation is requested, it also reports the FFmpeg decoded-frame count and match/mismatch status.

## Streaming continuity accounting

Selected-frame continuity statistics are calculated as frames are emitted. The diagnostic retains only the preceding frame's PTS and duration; it does not collect or sort a playlist-wide interval array. If a selected frame's PTS moves backwards relative to the previous emitted frame, that transition is counted separately as a PTS-order regression and excluded from adjacent gap/overlap arithmetic. This makes ordering anomalies explicit rather than silently sorting them away.
