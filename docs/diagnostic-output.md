# Diagnostic output

Diagnostics must scale with the number of PlayItems and meaningful boundary/error events, not with the number of transport packets or audio access units in the playlist. This is an observability requirement only: it must not change frame extraction, PTS reconstruction, trimming, or the authoritative selector's decisions.

## Default diagnostic output

- **Do not create `audio-source-provenance.jsonl`.** It duplicated high-volume PES/frame information already available in focused reports and is not needed for ordinary runs.
- Keep exact PES anchors attached to live frame provenance internally for PTS reconstruction and boundary diagnostics. Do not serialize every timestamp-bearing PES start as a separate default report row.
- Record only actual dropped-frame decisions in `audio-selection.json`, including codec, PlayItem, source offset, and the shared selector's reason. Aggregate total selector decision counts; do not retain a per-frame list of kept decisions or selected-frame indices.
- Retain bounded boundary context only: the first and last two trimmed AUs per PlayItem, together with the metadata and PCM needed to explain decisions involving those frames.
- Stream per-AU timing rows to disk-backed scratch metadata files. Produce the all-frame `audio-timing.csv` only when `--full-audio-timing` is requested; otherwise remove the scratch file after ordinary summaries have been written. The optional TrueHD internal-clock report also processes AUs incrementally, retaining only four boundary records per PlayItem unless its explicit full mode is requested.
- Map extractor errors incrementally from a small recent source-mapping window per PlayItem. Do not retain a source-mapping tuple for every AU in anticipation of a possible later error.
- Aggregate leading unanchored/PUSI payload byte and packet counts per PlayItem in the prefix diagnostics.
- Keep parser/extractor failures and incomplete-tail evidence in the dedicated bounded error report.
- Use the branch-timing and PCM-boundary reports for the small before/after windows around seamless joins.

## Explicit high-volume modes

Detailed all-frame timing is available only when explicitly requested with `--full-audio-timing`. Full TrueHD internal-clock metadata is available only when explicitly requested with `--full-truehd-internal-timing`. These modes may produce large outputs and must not be enabled implicitly by ordinary diagnostics.

## Guardrails

- The shared streaming selector remains authoritative. Diagnostics must consume its decisions and must never run an independent keep/drop algorithm.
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
- The console summary labels extracted frame counts separately from counts that survive MPLS IN/OUT trimming.

## Streaming continuity accounting

Selected-frame continuity statistics are calculated as frames are emitted. The diagnostic retains only the preceding frame's PTS and duration; it does not collect or sort a playlist-wide interval array. If a selected frame's PTS moves backwards relative to the previous emitted frame, that transition is counted separately as a PTS-order regression and excluded from adjacent gap/overlap arithmetic. This makes ordering anomalies explicit rather than silently sorting them away.
