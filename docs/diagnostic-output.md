# Diagnostic output volume and retention

## Requirement

Diagnostic output must scale with the number of interesting events, not with the total number of transport packets or decoded frames. Ordinary frames and ordinary PES payload callbacks must not produce speculative records “just in case”. Diagnostic files are evidence for investigating decisions and anomalies, not a second copy of the processing trace.

This is an output/observability requirement only. It must not remove metadata, parser state, PCM, source mappings, or other information required internally for correct frame extraction, timing reconstruction, trimming, or selection.

## Default diagnostic output

The default `audio-source-provenance.jsonl` is selective and incremental:

- Record timestamp-bearing PES starts as timing anchors, including their elementary-stream and physical source positions.
- Record frames that the authoritative shared selector actually drops, including codec, PlayItem/clip, source offset, and the selector's reason.
- Do not record every PES payload callback, unanchored payload packet, candidate frame, trimmed frame, or kept-frame decision.
- Aggregate leading unanchored/PUSI payload byte and packet counts per PlayItem in the existing prefix diagnostics rather than emitting one row per packet.
- Keep parser/extractor failures and incomplete-tail evidence in their dedicated bounded error report.
- Use the existing TrueHD/AC-3 branch timing and PCM reports for the small before/after frame windows around seamless joins. Do not duplicate those full frame records in the provenance stream.

## Explicit high-volume modes

Detailed all-frame timing is available only when explicitly requested with `--full-audio-timing`. Full TrueHD internal-clock metadata is available only with `--full-truehd-internal-timing`. These modes must remain visibly documented as potentially large. They must not be enabled implicitly by normal processing or ordinary diagnostics.

## Guardrails

- Keep the shared processing/selection algorithm authoritative; diagnostic filtering must never change keep/drop decisions.
- Keep required in-memory frame/timing metadata and bounded PCM boundary windows unchanged unless a separate correctness-preserving design is reviewed.
- Add regression tests that prove ordinary kept frames and packet payload callbacks do not create per-event provenance rows, while timestamp anchors and dropped-frame events remain present.
- Treat unexpectedly large default diagnostic files as a regression, not as an acceptable cost of gathering evidence.
