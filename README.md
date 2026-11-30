# bd-thd-branch

Blu-ray playlist inspection and TrueHD seamless-branch diagnostics.

**Status: experimental.** This version parses the primary MPLS PlayItem sequence and inspects extracted TrueHD elementary streams using the `truehd` library. The application will export corrected playlist audio elementary streams for muxing with MKVToolNix `mkvmerge`; it does not need to create the MKV itself. The final output contract is either a corrected combined TrueHD+AC-3 stream, or separate corrected TrueHD and AC-3 streams. See [the audio output design](docs/audio-output-design.md).

## Implemented

- Cross-platform Windows/Linux folder scan. The user explicitly supplies the MPLS playlist; the scan reports its PlayItems, stream table, unique referenced clip IDs, matching M2TS/CLPI files, and TrueHD PID candidates. It never auto-selects a playlist.

- MPLS header and primary PlayItem parsing (clip ID, codec ID, STC ID, in/out timestamps, connection condition, multi-angle flag) plus primary/secondary stream entries from each PlayItem STN table.
- Bounded CLPI ProgramInfo stream coding metadata, SequenceInfo ATC/STC clock records, and CPI/EP_map coarse/fine access-point tables, including per-PID stream associations.
- MPLS 45 kHz timestamps are retained and duration is also exposed in 90 kHz ticks.
- TrueHD PID discovery by intersecting PlayItem primary/secondary audio STN entries marked coding type `0x83` with CLPI ProgramInfo streams marked `0x83`. The report preserves candidate lists and any parse errors rather than silently choosing between ambiguous PIDs.
- CPI EP_map resolution by PID, with coarse/fine timestamp and source-packet-number reconstruction. The scan resolves the PlayItem STC ID against SequenceInfo and reports the nearest indexed access points at or before the selected PlayItem in/out timestamps, constrained to the selected ATC/STC start SPNs and STC presentation-time interval. Ambiguous STC or EP_map associations are reported, not guessed. These are indexed random-access points, not exact AU splice points.
- PID-based PES demultiplexing from 188-byte MPEG-TS and 192-byte M2TS packets, with continuity/transport error counters, PTS collection, per-PES elementary-byte ranges, and 33-bit PTS wrap unwrapping. The demux command still accepts an explicit PID; the scan reports discovered PIDs for the next integration step.
- TrueHD elementary-stream extraction, parsing and presentation decoding through `truehd` 0.7.2.
- Per-clip mixed-stream splitter: removes only complete AC-3 frames that pass both A/52 CRC regions, then requires the remaining payload to parse as a contiguous TrueHD AU sequence with no unknown gaps; it writes separate per-clip `.thd` and `.ac3` outputs through `split-clip`. This is not playlist trimming or branch correction.
- Pure per-codec seamless-branch frame-selection function implementing the PTS/accumulated-excess decisions (separate running excess for TrueHD and AC-3). It is unit-tested but not yet wired into playlist output because exact AU/frame PTS mapping remains unproven.
- Initial mixed TrueHD/AC-3 inspection: TrueHD AU ranges are obtained from the upstream validated extractor; AC-3 syncframe candidates use the A/52 `fscod`/`frmsizecod` table, reject reserved/E-AC-3 headers, and report both CRC-region validation results for complete frames. PES-to-elementary byte ranges preserve containing-PES raw and unwrapped PTS association. Mixed inspection also reports TrueHD extractor/parser/decoder errors; interleaved AC-3 may force extractor resynchronisation and skipped AUs, so counts are diagnostic rather than a completeness guarantee.
- Access-unit byte offsets, frame sizes, major-sync flags, parse/decode errors and decoded sample totals.
- Branch-point reporting from the TrueHD parser, including the decoder-buffer conditions and failed-condition names.
- JSON reports for automation and regression testing.

## Not yet implemented

- Full CLPI parsing of all optional sections and extensions, including secondary-stream CPI maps, extent data, and every disc-specific variant. Current CPI support covers the primary CPI section and its per-PID coarse/fine EP_map tables only.
- Multi-angle alternate-clip STN resolution and Blu-ray-specific PES private-data interpretation. The new `extract` command hands off the uniquely corroborated STN/CLPI TrueHD PID to the demuxer for each PlayItem and writes one combined PID elementary payload file per PlayItem using the `.es` extension (not `.thd`, because an AC-3 core may be interleaved). The JSON report also includes TrueHD AU byte ranges, decoded sample durations/sample positions where decoding succeeds, header-valid AC-3 frame candidates outside those ranges, and the PTS of the PES containing each TrueHD AU's first byte. Each `.es` file has an adjacent `.pes.json` timing report used automatically by `split-clip`. It deliberately does not guess or strip private framing: use `--pes-prefix N` only when the stream prefix has been independently identified.
- Mapping playlist in/out times to exact TrueHD AU boundaries across clip files. CPI entries identify indexed transport-stream access points; they do not identify exact TrueHD access-unit boundaries or prove audio continuity.
- A branch-selection algorithm that accounts for accumulated audio excess and proves exact decoded sample continuity.
- Safe AU stream rewriting and restart-header/lossless-check rewriting.
- PCM comparison against a reference playlist presentation.
- Corrected playlist-level TrueHD and AC-3 output, including MPLS trimming, branch-aware AU/frame selection, continuous timing, PCM reference comparison, and player interoperability tests. The export command remains disabled until these are validated.

`inspect-mixed` can inspect a previously extracted combined elementary payload and report TrueHD AU ranges plus header/length/CRC-checked AC-3 candidates. `split-clip` can separate one clip into raw per-clip `.thd` and `.ac3` files only when every byte is accounted for; these are not corrected playlist tracks and must not be concatenated across PlayItems. Complete AC-3 candidates include both CRC results; the reported containing-PES PTS is not an AU-level timestamp. These are diagnostic candidates, not corrected output tracks.

`extract` now attempts mixed-stream splitting for each PlayItem automatically and writes a `.split.json` report containing trimmed `truehd_timeline` and `ac3_timeline` objects when timing is sufficient. A timeline is omitted with an explicit error if any required frame lacks an anchored/propagated PTS or duration. The standalone `split-clip` command remains available for per-clip retries and diagnostics; it reads the adjacent `.item.json` and `.pes.json` sidecars.\n\n`split-clip` infers the PlayItem index from the numbered `extract` filename (or accepts `--play-item-index`). `collect` sorts per-PlayItem timeline objects by that index and requires a complete contiguous sequence starting at PlayItem 1, preventing accidental clip-order guessing. `plan` applies the playlist branch algorithm. `assemble` copies the selected original frame byte ranges into a playlist-level candidate `.thd` or `.ac3`; it reports TrueHD decoder warnings and validates every AC-3 frame CRC. The TrueHD and AC-3 paths must be run separately because each codec has its own accumulated-excess counter. The planner applies the splice rule at connection condition 5, preserves frames unchanged at condition 6 (audio/video seamless concatenation), and refuses condition 1 non-seamless joins rather than flattening them. Any missing frame PTS/duration causes timeline creation to fail rather than guessing.

Example mux after both candidate tracks have been generated:

```sh
mkvmerge --timestamp-scale -1 -o output.mkv video.mkv --sync 0:<THD_SYNC_MS> playlist.thd --sync 0:<AC3_SYNC_MS> playlist.ac3
```

The `assemble` JSON report gives `recommended_mkvmerge_sync_ms` separately for each codec; use those values for the corresponding `--sync 0:...` arguments (omit the AC-3 input if no AC-3 core exists). `--timestamp-scale -1` asks MKVToolNix to use audio sample precision even when the video track is present; MKVToolNix otherwise defaults to 1 ms precision. The assembled files are candidate playlist tracks, not independently reference-validated audio. TrueHD restart-header/lossless-check repair is not implemented, and the `mkvmerge` output must be checked against a trusted PCM reference and real players before treating it as final.

The `build` command intentionally fails closed. It never writes a guessed or unverified TrueHD stream. Final export must preserve the AC-3 compatibility core: if validated combined interleaving is not possible, it must emit separate corrected `.thd` and `.ac3` tracks with separate timing sidecars. This is necessary because TrueHD lossless checks can span branch boundaries; blindly patching a check byte is not a valid repair strategy.

## Build

Rust 1.88 or later:

```sh
cargo test
cargo build --release
```

The `truehd` dependency is the research parser/decoder from [truehdd/truehdd](https://github.com/truehdd/truehdd/tree/main/truehd). That project describes itself as experimental; this application inherits that limitation.

## Usage

The folder scan requires an explicit playlist. The first argument is either the disc
root (containing `BDMV`) or the `BDMV` folder itself. The playlist may be an absolute
path, a path relative to that folder, or a bare `.mpls` filename in `PLAYLIST`.

```sh
# Windows
bd-thd-branch scan "D:/Rips/MyDisc" 00001.mpls --json scan.json

# Linux (same command and behavior)
bd-thd-branch scan /media/mydisc BDMV/PLAYLIST/00001.mpls --json scan.json

# Scan prints CLPI CPI/EP_map PID associations and in/out access points
# for each corroborated TrueHD PID when STC resolution is unambiguous
bd-thd-branch scan /media/mydisc 00001.mpls

# Inspect playlist structure
bd-thd-branch analyse BDMV/PLAYLIST/00001.mpls

# Save playlist report
bd-thd-branch analyse BDMV/PLAYLIST/00001.mpls --json playlist.json

# Inspect an already-extracted TrueHD elementary stream
bd-thd-branch inspect audio.thd --presentation 0

# Machine-readable diagnostics
bd-thd-branch inspect audio.thd --presentation 0 --json truehd-report.json

# Inspect a combined TrueHD + AC-3 PID elementary payload
bd-thd-branch inspect-mixed clip.es --json mixed-audio-report.json

# Extract and automatically split each selected PlayItem where framing permits
bd-thd-branch extract /media/mydisc 00001.mpls --output-dir extracted --json extract.json

# Collect automatically generated per-PlayItem timeline reports in MPLS order
bd-thd-branch collect --codec truehd extracted/001-clip-00001-pid-1100.split.json extracted/002-clip-00002-pid-1100.split.json --output truehd-timelines.json

# The standalone splitter is also available for a per-clip retry/diagnostic
bd-thd-branch split-clip extracted/001-clip-00001-pid-1100.es --output-dir clip-split --json clip-split.json
bd-thd-branch plan truehd-timelines.json --output truehd-plan.json
bd-thd-branch assemble truehd-timelines.json truehd-plan.json --codec truehd --output playlist.thd --json playlist-thd.json

bd-thd-branch collect --codec ac3 split-001.json split-002.json --output ac3-timelines.json
bd-thd-branch plan ac3-timelines.json --output ac3-plan.json
bd-thd-branch assemble ac3-timelines.json ac3-plan.json --codec ac3 --output playlist.ac3 --json playlist-ac3.json
```

The `extract` command writes a combined `.es` payload plus `.pes.json` and `.item.json` sidecars for each PlayItem. It also attempts the mixed-stream split and writes a `.split.json` timeline report. It extracts the full clip PES payload, not just the PlayItem interval; it does not interpret Blu-ray private PES framing unless an explicitly verified `--pes-prefix` is supplied. The `.es` files are source material only; do not concatenate them directly.

## Safety and acceptance

A successful parse/decode is not proof that a seamless-branch playlist selects the intended AUs. End-to-end acceptance still requires a legally obtained branched-disc fixture containing MPLS, CLPI and relevant M2TS segments, plus a trusted reference PCM decode.

Never patch a lossless-check field simply to silence a decoder warning. Record branch-related exceptions and validate the actual selected audio by independent PCM comparison.

## License

This application is MIT-licensed. The `truehd` dependency is separately licensed; see its upstream repository for its license and notices.
