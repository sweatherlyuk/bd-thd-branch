# Blu-ray Seamless Branching Audio Tool — Project Goals

This document is the current project specification. It supersedes the previous project-goals wording where the two differ, particularly the treatment of intermediate elementary-stream storage.

The complete updated specification is maintained in the attached project-goals artifact; this repository copy records the binding architectural decision below.

## Frame-matching strategy selection

`process` requires an explicit `--frame-matching` parameter:

- `pcm` selects PCM duplicate detection for TrueHD and AC-3 at supported PlayItem joins and produces both codecs according to `--audio-layout`.
- `output-timing` selects native TrueHD decoder duplicate-time flags across the trimmed TrueHD stream. It is TrueHD-only: `process` produces only `playlist.thd`, ignores `--audio-layout`, and warns before processing. No AC-3 or interleaved output is generated.
- `none` disables duplicate-frame analysis and removal. It writes every complete frame/AU that remains eligible after the shared playlist-global MPLS IN/OUT trimming stage, preserving source/playlist order and supporting the normal `--audio-layout` choices. It must not perform PCM boundary comparisons or apply decoder duplicate-time flags to selection.

All three modes retain the shared extraction, playlist-global frame eligibility, provenance and codec-integrity path. In particular, `none` does not disable MPLS IN/OUT trimming, AC-3 frame CRC checks, or normal final TrueHD output validation/repair. It is an extraction baseline, not an untrimmed copy of the source elementary stream.

`diagnose` does not accept `--frame-matching`. It reads the playlist audio sources once and evaluates the implemented duplicate-detection strategies from the same MPLS-trimmed stream: PCM for TrueHD and AC-3 at PlayItem joins, and the native TrueHD decoder duplicate flag for every trimmed TrueHD AU. AC-3 is not applicable to the decoder-flag strategy. The diagnostic evaluators use the same `BoundaryFrameQueue` logic as processing; they do not trigger separate Blu-ray traversals or allow one strategy's result to affect another. `frame-matching.json` is the authoritative per-strategy report. The legacy `audio-selection.json` is only the PCM reference-pass summary.

The patent accumulation-timer approach remains a separate research implementation and is not silently combined with any of these processing selectors.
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

The patent accumulation-timer, PCM duplicate-detection and decoder-flag duplicate-time approaches remain separate. Audio preservation, fail-safe selection, PCM-specific TrueHD major/minor-sync safeguards, AC-3 CRC checks, diagnostics, A/V synchronisation and output integrity validation remain requirements. Decoder-identified duplicate-time AUs are not retained solely because they carry a major-sync header. No changes are made to those goals by the storage decision above.
