# bd-thd-branch

Blu-ray playlist inspection and TrueHD seamless-branch diagnostics.

**Status: experimental.** This version parses the primary MPLS PlayItem sequence and inspects extracted TrueHD elementary streams using the `truehd` library. It is not yet a complete Blu-ray-to-MKV remuxer.

## Implemented

- Cross-platform Windows/Linux folder scan. The user explicitly supplies the MPLS playlist; the scan reports its PlayItems, unique referenced clip IDs, matching M2TS/CLPI file presence, and file sizes. It never auto-selects a playlist.

- MPLS header and primary PlayItem parsing (clip ID, codec ID, STC ID, in/out timestamps, connection condition, multi-angle flag).
- MPLS 45 kHz timestamps are retained and duration is also exposed in 90 kHz ticks.
- PID-based PES demultiplexing from 188-byte MPEG-TS and 192-byte M2TS packets, with continuity/transport error counters and PTS collection. The PID is supplied explicitly; the tool does not yet discover it from CLPI/STN metadata.
- TrueHD elementary-stream extraction, parsing and presentation decoding through `truehd` 0.7.2.
- Access-unit byte offsets, frame sizes, major-sync flags, parse/decode errors and decoded sample totals.
- Branch-point reporting from the TrueHD parser, including the decoder-buffer conditions and failed-condition names.
- JSON reports for automation and regression testing.

## Not yet implemented

- CLPI parsing and STC/EP-map resolution (the scan currently checks CLPI file presence only).
- Automatic CLPI/STN PID discovery and Blu-ray-specific PES private-data interpretation. The demux command emits PES elementary payload; use `--pes-prefix N` only when the disc's stream framing has been independently identified.
- Mapping playlist in/out times to exact TrueHD AU boundaries across clip files.
- A branch-selection algorithm that accounts for accumulated audio excess and proves exact decoded sample continuity.
- Safe AU stream rewriting and restart-header/lossless-check rewriting.
- PCM comparison against a reference playlist presentation.
- MKV muxing and MPC-HC/VLC/Plex interoperability tests.

The `build` command intentionally fails closed. It never writes a guessed or unverified TrueHD stream. This is necessary because TrueHD lossless checks can span branch boundaries; blindly patching a check byte is not a valid repair strategy.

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

# Inspect playlist structure
bd-thd-branch analyse BDMV/PLAYLIST/00001.mpls

# Save playlist report
bd-thd-branch analyse BDMV/PLAYLIST/00001.mpls --json playlist.json

# Inspect an already-extracted TrueHD elementary stream
bd-thd-branch inspect audio.thd --presentation 0

# Machine-readable diagnostics
bd-thd-branch inspect audio.thd --presentation 0 --json truehd-report.json
```

For now, extract the TrueHD elementary stream from the relevant M2TS clips using a Blu-ray-aware demuxer and inspect each clip stream separately. Do not concatenate clips and assume the result represents the playlist: that loses the playlist branch context this project is intended to model.

## Safety and acceptance

A successful parse/decode is not proof that a seamless-branch playlist selects the intended AUs. End-to-end acceptance still requires a legally obtained branched-disc fixture containing MPLS, CLPI and relevant M2TS segments, plus a trusted reference PCM decode.

Never patch a lossless-check field simply to silence a decoder warning. Record branch-related exceptions and validate the actual selected audio by independent PCM comparison.

## License

This application is MIT-licensed. The `truehd` dependency is separately licensed; see its upstream repository for its license and notices.
