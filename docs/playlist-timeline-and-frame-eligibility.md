# Playlist timeline and frame eligibility

## Status and importance

This is a core correctness invariant for seamless-branching reconstruction, not merely a diagnostic detail.

The implementation must distinguish a frame's **source/clip-local timestamp** from its **playlist-global presentation timestamp**. A frame must not be discarded simply because its source timestamp is before the IN point of the PlayItem from which its bytes were read.

The current streaming implementation maps frame timestamps through `PlaylistPtsMapper` into the concatenated playlist timeline and applies the interval rule below. The rule is covered by synthetic regression tests. It must also be validated against real Blu-ray playlists, including the known multi-PlayItem regression source, before treating the end-to-end reconstruction as fully proven.

## Timeline model

An MPLS playlist is a sequence of PlayItems. Each PlayItem selects a source clip and a valid source presentation interval bounded by its MPLS IN and OUT points.

For trimming, the reader must map each complete audio frame/access unit into the **single concatenated playlist presentation timeline**. The mapped playlist PTS is the timestamp used for eligibility. The clip-local PTS remains useful provenance and for understanding the mapping, but it must not be compared directly with another PlayItem's playlist boundary to make the final keep/drop decision.

Conceptually, each PlayItem contributes its valid presentation interval to the playlist timeline. Let the union of these mapped valid intervals be:

`W = [w1_start, w1_end) ∪ [w2_start, w2_end) ∪ ...`

For a complete frame with mapped playlist start PTS `p` and known positive duration `d`, its presentation interval is the half-open interval:

`F = [p, p + d)`

The frame is **playlist-eligible if and only if**:

`F ∩ W ≠ ∅`

Equivalently, the frame may be trimmed for playlist IN/OUT reasons only when its complete presentation interval is disjoint from every valid playlist interval. A frame that overlaps a valid interval by even part of its duration is retained for downstream selection.

This is an interval-overlap rule, not a frame-start rule.

## Video diagnostic eligibility and limitations

The video diagnostic applies the same presentation-interval principle, but it is not a video remuxer and does not yet make decode-dependency decisions.

- Each coded picture's clip-local PTS is mapped to playlist-global PTS using the owning PlayItem's IN offset and its concatenated segment start.
- The playlist's valid presentation window is the concatenated interval `[0, playlist OUT)`.
- Picture duration is inferred from the next picture PTS in presentation order when picture-level timing is complete. A final picture duration is extrapolated only when the observed cadence is stable; otherwise it remains unknown.
- A picture with known positive duration is presentation-eligible when its complete half-open interval overlaps the playlist window. A picture wholly before the window or starting at/after playlist OUT is outside that presentation window.
- A picture with unknown duration is retained conservatively when its mapped start precedes playlist OUT; it is not classified as safely outside based on an assumed duration.
- Incoming pre-IN and outgoing post-OUT pictures can therefore be eligible because their mapped intervals overlap an adjacent PlayItem's part of the concatenated timeline.
- Per-PlayItem eligible counts are candidate counts. They are not content-deduplicated, so overlapping candidates from adjacent PlayItems must not be mistaken for a unique final video-frame count.
- The current native AVC/HEVC/MPEG-2 scanner does not parse reference-picture dependencies. The diagnostic reports `decode_dependency_analysis_status=not_analyzed`. A picture outside the presentation window is **not** thereby proven safe to remove from a decodable stream; dependency eligibility remains a separate unresolved decision.
- Optional FFmpeg validation remains clip-local to each source's MPLS IN/OUT interval. It is not a playlist-global eligibility comparison and must not be presented as a match/mismatch against the global candidate count.
- Displayed video durations continue to be calculated as frame count multiplied by the estimated frame duration, not by summing individual PTS deltas.

The implementation is in `src/video_timing.rs`, principally `PictureTimelineAccumulator::record_selected`. Synthetic tests cover incoming pre-IN overlap, outgoing post-OUT overlap, the first playlist boundary, final OUT, and conservative unknown-duration retention. This is a presentation eligibility diagnostic only; actual video output assembly and reference-dependency-aware trimming are not implemented.

## Why per-PlayItem start-time trimming is wrong

At a seamless join, the physical source transition and the incoming PlayItem's MPLS IN point need not be the same point on the concatenated playlist timeline.

The incoming clip can contain valid audio continuation/preroll whose clip-local PTS is earlier than that clip's IN point, but whose mapped playlist PTS falls in the tail of the preceding PlayItem's valid interval. Those frames fill the preceding item's audio timeline. Dropping them solely because their clip-local PTS is before the incoming item's IN creates an audio gap.

The converse also matters at the end of the playlist: a complete frame can start before final OUT and finish after it. Since part of its presentation interval lies inside the valid playlist timeline, the interval rule retains it. A frame starting at or after final OUT, with a known positive duration, is wholly outside and is trimmed.

The first and final playlist edges follow the same rule. A frame straddling the first valid IN is retained; a frame wholly before it is trimmed.

## Separation from duplicate detection

Playlist eligibility and duplicate-content selection are two different decisions:

1. **Timeline eligibility:** Does any part of this complete frame's mapped presentation interval belong to the playlist's valid timeline?
2. **Duplicate selection:** Given an eligible frame and the relevant boundary context, does the explicitly selected strategy establish that it is redundant and safe to remove?

The first decision must not silently perform the second. PCM similarity, TrueHD decoder duplicate flags, patent accumulation-timer calculations, and TrueHD `output_timing` comparisons remain distinct evidence/methods with their own rules. A frame retained by the timeline rule can still be removed by the selected duplicate strategy if that strategy establishes a safe removal. Conversely, a frame must not be removed as a duplicate merely because its timestamps overlap, match, or are adjacent.

Each frame must be emitted at most once. If an interval intersects more than one mapped window, that does not authorize duplicating the compressed frame in output.

## Streaming and provenance requirements

- Apply the rule in the shared streaming reader/writer used by both `process` and `diagnose`; diagnostics must report the same eligibility and selector decisions, not implement a parallel approximation.
- Use mapped playlist PTS and the complete frame duration when both are known.
- Preserve clip-local PTS, mapped playlist PTS, PlayItem/clip identity, source offsets and physical-boundary provenance so the mapping and decision can be audited.
- Do not confuse M2TS arrival timestamps, PES/transport PTS, TrueHD `output_timing`, or patent accumulation-timer values. Each has a distinct meaning.
- Do not split a compressed frame to clip it to an MPLS interval. Retain or trim the complete compressed frame according to interval overlap, then apply the independent duplicate-selection strategy.
- For a frame with unknown duration, the implementation cannot prove that it is wholly outside based on its start alone. The current policy is conservative retention where the mapped start is before final playlist OUT; unknown-duration frames must not be silently dropped on an unproven assumption. Such cases should remain visible in diagnostics and be covered by tests.
- Keep memory bounded. Interval testing must not require retaining an entire PlayItem or playlist.

## Boundary and regression tests

Automated tests should cover at least:

- A frame wholly before the first playlist IN: trim.
- A frame straddling the first playlist IN: retain.
- A frame wholly within a valid PlayItem interval: retain.
- An incoming clip-local pre-IN frame whose mapped playlist interval overlaps the preceding PlayItem's tail: retain.
- A frame wholly after final OUT: trim.
- A frame starting before final OUT and ending after it: retain.
- A frame exactly ending at a boundary, using half-open interval semantics: no overlap with the interval beginning at that boundary.
- A frame exactly starting at final OUT: trim.
- A frame crossing a physical M2TS or PlayItem boundary: reconstruct and account for it as one complete frame, not two.
- A frame eligible by interval overlap but independently identified as a genuine duplicate: verify that only the selected duplicate strategy controls its removal.
- A frame that overlaps more than one playlist window: emit it no more than once.
- Unknown or invalid duration: fail safely and expose the uncertainty.

Real-disc regression validation must compare, for every join and codec:

- Outgoing frame end and incoming preroll frame start in mapped playlist PTS.
- The full incoming pre-IN run and the first post-IN frame.
- The frames actually retained by the selector.
- Any remaining presentation gaps or duplicate PCM.
- Audio duration against the independently analysed video timeline.
- The final frames straddling playlist OUT.

The known regression case showed incoming TrueHD and AC-3 pre-IN runs beginning exactly where the outgoing final frame ended in playlist PTS. The old per-PlayItem trim discarded most of those frames and introduced approximately 0.54–0.62 second gaps at each internal join. The playlist-global interval rule was introduced to prevent that class of loss. This observation is a regression target, not a claim that every Blu-ray uses identical preroll behaviour.

## Implementation pointers

The current implementation is in `src/stream_playlist.rs`:

- `PlaylistPtsMapper` maps source/clip-local timestamps into concatenated playlist PTS.
- `push_mapped_frame` applies playlist-global interval eligibility before passing a frame to the shared boundary selector.
- `frame_overlaps_playlist_windows` implements the half-open interval-overlap test.

The final playlist-edge capture in `src/playlist_build.rs` records the last 20 in-window frames per codec at/before final OUT, followed by frames starting after OUT. This allows the final straddling access unit/frame to be inspected rather than capturing only frames whose start is already after OUT.

This document defines the intended invariant. If implementation behaviour changes, update this document and its regression tests together.
