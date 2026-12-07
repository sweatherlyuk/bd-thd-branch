# Blu-ray Seamless Branching Audio Tool — Project Goals

This document is the current project specification. It supersedes the previous project-goals wording where the two differ, particularly the treatment of intermediate elementary-stream storage.

The complete updated specification is maintained in the attached project-goals artifact; this repository copy records the binding architectural decision below.

## Frame-matching strategy selection

`process` requires an explicit `--frame-matching` parameter:

- `pcm` selects PCM duplicate detection for TrueHD and AC-3 and produces both codecs according to `--audio-layout`.
- `output-timing` selects TrueHD effective output-clock comparison. It is TrueHD-only: `process` produces only `playlist.thd`, ignores `--audio-layout`, and warns before processing. No AC-3 or interleaved output is generated.
- The patent accumulation-timer approach remains a separate research implementation and is not silently combined with either selector.

`diagnose` does not accept `--frame-matching`. It reads the playlist audio sources once and evaluates every implemented frame-matching selector from the same trimmed outgoing/incoming boundary frames: PCM for TrueHD, PCM for AC-3, and effective output-timing for TrueHD. AC-3 is not applicable to the output-timing selector. The diagnostic evaluators use the same `BoundaryFrameQueue` logic as `process`; they do not trigger separate Blu-ray traversals or allow one strategy's result to affect another. `frame-matching.json` is the authoritative per-strategy boundary report. The legacy `audio-selection.json` is only the PCM reference-pass summary. Patent accumulated-excess values remain in the separate branch-timing diagnostics and are not presented as a third selector.

For output-timing comparisons, the relevant quantity is the **effective output clock**, not merely a field physically present in each boundary AU. A major-sync AU establishes the 16-bit output-clock base from its restart-header `output_timing`. A minor-sync AU has no `output_timing` field of its own; its effective output start is inferred by adding decoded sample counts since that preceding major sync, using modular 16-bit arithmetic. The same inference must be used by processing, diagnostics and tests. If the effective value cannot be established, the comparison is unavailable rather than silently treating the missing minor-sync field as zero.

Diagnostics must distinguish:
- boundary comparisons performed;
- exact same-output-interval matches;
- partial output-interval overlaps;
- disjoint intervals;
- unavailable or ambiguous comparisons; and
- access units actually selected for removal.

An interval overlap is evidence, not automatic authorization to remove an AU. A removal is permitted only when the complete intervals match and the TrueHD major/minor-sync relationship leaves a safe restart side. Partial overlaps, missing timing/duration evidence and unsafe sync combinations retain both AUs. The report must never describe overlap candidates as frames actually dropped.

The selected strategy must flow through the single authoritative playlist extraction, PTS mapping, IN/OUT trimming and boundary-selection pipeline during `process`. `diagnose` gathers the shared boundary evidence once and evaluates each strategy independently using the same selector implementation. Output-timing matching is TrueHD-only; the diagnostic command may still report the separate PCM/AC-3 results alongside it.

## Binding architectural decision: bounded-memory, spool-free audio processing

The normal audio-processing path must not create per-PlayItem `.source.es` or `.truehd.es` files, nor a playlist-wide elementary-stream spool or frame store. The Blu-ray M2TS files remain the authoritative source of compressed bytes.

The intended pipeline is:

1. Read M2TS packets incrementally through one shared, boundary-aware segmented reader.
2. Demultiplex PES payload incrementally and pass it directly to stateful TrueHD and AC-3 processing.
3. Preserve incomplete PES/frame/AU candidates across input chunks, PES packets, physical M2TS files and PlayItem boundaries as required.
4. Keep only bounded processing buffers, decoder/parser state, and completed frame payloads awaiting a boundary decision or correct output position.
5. Compare complete boundary frames using the existing codec-specific integrity, PCM and TrueHD major/minor-sync safeguards.
6. Emit accepted compressed frame bytes to the final output as soon as ordering and boundary decisions permit, then release their payload buffers.

Disk-backed intermediate elementary-stream storage is not a default or fallback. It requires a separately demonstrated requirement, documented justification, measured resource impact and tests. Final output files and explicitly requested diagnostic fragment archives are permitted.

## Ordering and boundary rules

- Establish whether frames can be emitted in discovery order. If reordering is necessary, measure and document the maximum look-ahead/reordering window; do not retain an entire segment or playlist by assumption.
- Use a bounded in-memory pending-frame queue for frames awaiting an output-order or boundary decision.
- A single AU/frame spanning a physical or PlayItem boundary is one frame record and is emitted once.
- Two complete frames meeting at a boundary remain distinct candidates. Compare them using the applicable codec-specific rules; matching PTS, duration or PCM alone is not sufficient to discard one.
- An outgoing frame may be held only until sufficient incoming-side data is available to decide the join.
- Release compressed payload bytes immediately after successful output and once no pending comparison needs them.

## Provenance without payload retention

Keep compact metadata linking frames and bytes to logical offsets, physical M2TS file and source position, PlayItem/clip, PES identity and timestamps, and every segment/PlayItem spanned by a frame. Provenance must not require retaining a copy of the compressed elementary stream.

## Required validation

Tests must demonstrate bounded memory independent of playlist byte size; frames split across chunks/PES/files/PlayItems; one spanning frame counted once; two distinct complete boundary frames compared independently; repeated source clips; AC-3 CRC validation after continuation; TrueHD parser/decoder state continuity; output ordering; byte-for-byte preservation of retained compressed frames; and correct source provenance. Real-disc regression runs and Linux CI remain required.

## Existing project objectives remain in force

The patent accumulation-timer and PCM duplicate-detection approaches remain separate. Audio preservation, fail-safe selection, TrueHD major/minor-sync rules, AC-3 CRC checks, diagnostics, A/V synchronisation and output integrity validation remain requirements. No changes are made to those goals by the storage decision above.
