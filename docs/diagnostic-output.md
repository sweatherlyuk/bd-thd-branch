# Diagnostic output

Diagnostics must scale with the number of PlayItems and meaningful boundary/error events, not with the number of transport packets or audio access units in the playlist. Diagnostic observers must not make independent selection decisions: processing and diagnostics share the same playlist-global frame eligibility and authoritative selector decisions.

## Default diagnostic output

- **Do not create `audio-source-provenance.jsonl`.** It duplicated high-volume PES/frame information already available in focused reports and is not needed for ordinary runs.
- Keep exact PES anchors attached to live frame provenance internally for PTS reconstruction and boundary diagnostics. Do not serialize every timestamp-bearing PES start as a separate default report row.
- Record actual dropped-frame decisions in the legacy `audio-selection.json` summary for the PCM reference pass. The always-produced `frame-matching.json` contains per-boundary PCM TrueHD/AC-3 evidence plus per-AU TrueHD decoder duplicate-time evidence, all evaluated from the same source traversal through the shared selector queue.
- Retain bounded boundary context only: the first and last two trimmed AUs per PlayItem, together with the metadata and PCM needed to explain decisions involving those frames.
- Stream per-AU timing rows to disk-backed scratch metadata files. Produce the all-frame `audio-timing.csv` only when `--full-audio-timing` is requested; otherwise remove the scratch file after ordinary summaries have been written. The optional TrueHD internal-clock report also processes AUs incrementally, retaining only four boundary records per PlayItem unless its explicit full mode is requested.
- Map extractor errors incrementally from a small recent source-mapping window per PlayItem. Do not retain a source-mapping tuple for every AU in anticipation of a possible later error.
- Aggregate leading unanchored/PUSI payload byte and packet counts per PlayItem in the prefix diagnostics.
- Keep parser/extractor failures and incomplete-tail evidence in the dedicated bounded error report.
- Use the branch-timing and PCM-boundary reports for the small before/after windows around seamless joins. Raw TrueHD input/output clock values remain diagnostic evidence; they do not form a second duplicate-time comparison. `process --frame-matching output-timing` remains TrueHD-only and does not generate AC-3 matching reports.

## Per-PlayItem audio counts in audio-timing.json

Each codec/PlayItem record in `audio-timing.json` exposes three counts so playlist eligibility is not confused with duplicate removal:

- `playlist_eligible_access_unit_count`: complete AUs/frames remaining after playlist-global MPLS interval trimming, before duplicate selection.
- `post_duplicate_access_unit_count`: AUs/frames remaining after the selected duplicate-matching strategy.
- `duplicate_removed_access_unit_count`: AUs/frames actually excluded by that strategy.

The counts reconcile as:

`playlist_eligible_access_unit_count = post_duplicate_access_unit_count + duplicate_removed_access_unit_count`

The first count corresponds to the pre-duplicate playlist-eligible timeline; the latter two describe the selector result. These are per-PlayItem counts and should be summed by codec for playlist totals.

## Per-strategy potential output estimates

The default `diagnose` console summary reports a separate hypothetical output count and duration for each implemented matcher: PCM TrueHD, decoder-flag TrueHD, and PCM AC-3. Each estimate starts from the corresponding stream after playlist-global MPLS interval trimming. A compressed frame is eligible when its half-open presentation interval `[PTS, PTS + duration)` overlaps any valid PlayItem interval after mapping into concatenated playlist time. Consequently, incoming pre-IN frames can be retained when they fill the preceding PlayItem's timeline, and a frame that straddles the first IN or final OUT remains eligible. A frame is trimmed only when its complete interval is outside the playlist's valid presentation intervals. It subtracts only AUs/frames actually marked `dropped` by that strategy's shared selector; a decoder-flagged first AU retained because it has no preceding eligible AU is not subtracted.

Exclusions are accumulated as the selectors make their decisions. PCM TrueHD and PCM AC-3 count the actual frames excluded at PlayItem joins; decoder-flag TrueHD counts the actual AUs excluded across the complete playlist-eligible stream. The potential output duration is the sum of the individual codec/header-derived durations of all MPLS-eligible frames/AUs minus the summed durations of those excluded by the strategy. No median/representative audio frame duration is multiplied by a count. Duration is reported as unavailable if the input duration or any excluded frame duration is unknown; no fixed-rate approximation or second boundary-decision pass is used. These are estimates for comparison only: `diagnose` does not remove frames or create output streams.

## Explicit high-volume modes

Detailed all-frame timing is available only when explicitly requested with `--full-audio-timing`. Full TrueHD internal-clock metadata is available only when explicitly requested with `--full-truehd-internal-timing`. These modes may produce large outputs and must not be enabled implicitly by ordinary diagnostics.

## Video frame counts and independent decoder validation

- `video-timing.json` distinguishes whole-clip coded-picture access-unit counts, timestamp-anchored picture counts, and the selected complete-frame count for each PlayItem.
- A PlayItem's `selected_video_frame_count` is populated only when every detected picture access unit has a valid PES PTS anchor in the analysed clip, the PTS sequence is strictly increasing within the bounded reorder window, and SPS syntax confirms that each coded picture is a complete frame.
- AVC frame structure is established from SPS `frame_mbs_only_flag`. When that flag is zero, the sequence may contain frame or field pictures; this implementation does not guess from the SPS alone and leaves complete-frame counts unavailable.
- HEVC frame/field structure is established from SPS VUI `field_seq_flag`; `frame_field_info_present_flag` is also recorded as supporting syntax provenance. A field sequence is explicitly classified as field pictures, not silently counted as full frames. An absent VUI leaves structure unconfirmed.
- The playlist-level `video_frame_count` is the sum of confirmed selected frames and is absent if any PlayItem is incomplete or unconfirmed. The CLI reports the number of timestamp-anchored coded pictures separately when a complete frame count cannot be established.
- `codec_frame_duration_90khz_subticks` records the fixed picture duration parsed from codec sequence syntax (AVC/HEVC SPS VUI or MPEG-2 sequence headers/extensions). Playlist-level `video_extracted_duration_90khz_subticks` and `video_selected_duration_90khz_subticks` are calculated by multiplying each PlayItem's whole-clip or playlist-eligible picture count by that codec-derived duration, then summing the PlayItems. The approximate P² median adjacent-picture PTS interval is diagnostic only and must never be used as a substitute duration. If a PlayItem does not provide an unambiguous fixed codec picture duration, the aggregate codec-duration total is unavailable rather than estimated from PTS.
- `--decoder-video-validation` optionally invokes FFmpeg for each PlayItem's primary-video PID and counts decoded output frames whose clip-relative presentation timestamps fall in the exact half-open MPLS interval `[IN, OUT)`. The per-PlayItem decoder count and status are stored in `video-timing.json`; the playlist report and CLI show the aggregate count and whether it matches the native parser. This performs an additional source read and decode, so it is opt-in. FFmpeg is not required for normal diagnostics.

## Console duration accounting

Every duration printed by `process` and `diagnose` must be based on codec-derived picture/frame/AU durations, not observed PTS spacing or a median PTS interval. For fixed-cadence video, use the codec-signalled picture duration multiplied by the complete picture count, independently for each PlayItem before summing. For audio, sum the parsed/header- or decoder-derived duration of each actual AC-3 frame or TrueHD access unit; this naturally equals count multiplied by the duration when all frames have the same duration, while remaining correct if AU durations differ. MPLS IN/OUT timestamps determine playlist eligibility and the presentation timeline, but do not replace the accumulated media duration. Matcher output durations are the eligible-stream duration minus the exact durations of the frames that matcher drops. `process` final audio durations are accumulated from the frames actually written; its final video duration uses codec picture duration times the selected picture count. PTS intervals remain useful for locating media on the timeline and reporting gaps, overlaps, and discontinuities only. In stdout, every available audio duration is also compared with the video duration from the same stage: extracted TrueHD/AC-3 is compared with extracted video, MPLS-trimmed audio with playlist-eligible video, and each duplicate-removal estimate or final output with the playlist-eligible/final selected video duration. Each audio and video duration is first rounded independently to the nearest millisecond using the same rule as its displayed duration; the comparison then subtracts those displayed millisecond values. Thus the reported overrun/underrun always agrees with subtracting the two durations shown in stdout, and durations that display identically are reported as `matches video duration` even if their hidden sub-millisecond remainders differ. If either duration is unavailable, the comparison is explicitly reported as unavailable.

## Explicit and inferred TrueHD output clocks

A major-sync restart header supplies an explicit output-timing value. Minor-sync AUs do not carry that field; their effective output clock is inferred from the preceding major-sync value plus decoded sample progression. Compact and full internal-clock diagnostics label each AU as `explicit_restart_header`, `inferred_from_preceding_major_sync`, or `unavailable`. These values are retained as raw timing/provenance evidence only; this diagnostic does not compare output intervals to make a duplicate-time classification.

- `audio-selection.json` remains a legacy whole-stream summary of the PCM reference pass. It is not the all-strategy result; use `frame-matching.json` for independent per-strategy boundary outcomes.

## Guardrails

- `process` requires an explicit `--frame-matching pcm|output-timing|none` choice. The `none` choice bypasses duplicate matching/removal after the same playlist-global MPLS trim stage; it still performs extraction, source provenance and codec-integrity checks. `diagnose` has no strategy flag: one streaming pass evaluates PCM TrueHD and PCM AC-3 at PlayItem joins and decoder-flag TrueHD for every trimmed AU, using the same `BoundaryFrameQueue` implementation as processing. AC-3 output-timing is not applicable.
- The diagnostic boundary observer retains only the latest trimmed frame per codec and releases it after the next PlayItem's first trimmed frame has been compared. The report retains compact decision metadata per join, not a playlist-wide frame or PCM store.
- PCM similarity is not automatically a removal: the PCM selector applies its codec-specific safety rules. For decoder-flag TrueHD, `au.decoder_duplicate == true` is the sole duplicate-time candidate signal; `false` and unavailable values are retained. The first trimmed AU is retained because no preceding trimmed AU exists. Major-sync status does not veto removal of a later decoder-identified duplicate.
- Retained frame metadata and PCM boundary context must remain bounded by PlayItem count, not playlist duration.
- Selector decision counts must include both kept and dropped decisions. Dropped-AU details for decoder-flag TrueHD retain the PlayItem, clip, global and elementary offsets, physical M2TS source spans, AU duration, decoder flag, major-sync classification, and raw input/effective-output timing evidence. PCM boundary records retain the raw timing and physical/PTS provenance for their outgoing/incoming frames.
- The timing scratch file must be streamed and cleaned up after use, including when the optional full CSV is not requested.
- The default run must not create `audio-source-provenance.jsonl`. Only `process` requires an explicit `--frame-matching pcm|output-timing|none` value; `diagnose` always evaluates all implemented duplicate-detection strategies independently.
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

## TrueHD parser residual signatures

Pass `--truehd-parser-signatures` to `diagnose` to enable the optional parser-assisted comparison. The report adds `truehd_parser_signatures_enabled` to `frame-matching.json`, plus a `parser_signature` object on each TrueHD boundary when the option is enabled:

- `status`: `match`, `mismatch`, `incoming_not_decoder_duplicate`, `incoming_not_selected_for_drop`, `output_timing_pair_mismatch`, `output_timing_pair_unavailable`, or `unavailable`.
- `outgoing_source_offset` / `incoming_source_offset`: elementary-stream offsets identifying the exact compared AUs.
- `incoming_decoder_duplicate`: the native decoder flag for the incoming AU.
- `incoming_selected_for_drop` / `incoming_selection_reason`: the actual output-timing selector result for that exact AU, matched by PlayItem and source offset.
- `outgoing_effective_output_timing_16` / `incoming_effective_output_timing_16` / `timing_pair_matches`: confirm that the two AUs refer to the same output-time interval.
- `outgoing` / `incoming`: schema, algorithm, SHA-256 digest, parsed substream/block counts, and residual sample-frame count.

The comparison is between the last MPLS-trimmed outgoing AU and first MPLS-trimmed incoming AU, matching the same boundary candidates used by the PCM matcher.

The `truehd-parser-residual-v1` fingerprint covers decoded residual values, bypassed LSBs, effective parser restart configuration and DRC configuration. AU input/output timing, CRCs and transport framing are excluded. It is a normalised parser residual fingerprint, not raw compressed-byte equality. It also cannot represent every persistent decoder DSP/filter/matrix state variable or object-audio metadata exposed by the current parser API, so it must be interpreted alongside PCM comparison, not as proof of identical final output.

Signature generation traverses every parsed TrueHD AU and is therefore CPU-intensive. It is disabled by default and does not affect selection decisions.



## Decomposed TrueHD parser fingerprints

When `--truehd-parser-signatures` is enabled, each TrueHD AU signature retains the original block-sensitive `digest` and adds component hashes:

- `canonical_residual_sha256`: residual sample rows concatenated across blocks within each substream; block boundaries do not affect this hash.
- `bypassed_lsb_sha256`: bypassed LSB rows concatenated across blocks within each substream.
- `restart_configuration_sha256`: effective restart parameters and DRC state.
- `block_layout_sha256` plus `block_layout`: per-presentation block sample-row and bypassed-LSB-row counts.
- `decoded_pcm_sha256`: decoded PCM sample rows and sample-rate/channel-layout metadata.

The boundary comparison adds boolean `canonical_residual_matches`, `bypassed_lsb_matches`, `restart_configuration_matches`, `block_layout_matches` and `decoded_pcm_matches` fields. A matching canonical residual digest does not by itself prove equal decoded output; compare the PCM digest as well. Conversely, the PCM digest directly fingerprints the decoded samples captured for each AU. The current decoder API does not expose persistent DSP/filter/matrix state, so that internal state cannot be separately fingerprinted. No component comparison changes the keep/drop decision.
