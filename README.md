# bd-thd-branch

A playlist-aware Blu-ray TrueHD branch analysis and reconstruction tool.

> **Status: experimental foundation — not yet a TrueHD remuxer.**
>
> This repository is being bootstrapped. The current implementation provides a safe CLI and a machine-readable branch-plan model. It does **not** yet parse MPLS/CLPI/M2TS, select TrueHD access units, rewrite TrueHD restart headers, or certify Dolby lossless-check conformance. The `build` command deliberately refuses to emit an audio stream until those operations are implemented and tested against reference discs.

## Goals

- Interpret Blu-ray playlist PlayItems and their clip in/out points.
- Extract TrueHD access units while preserving source clip, packet, PTS and AU provenance.
- Model seamless-branch boundaries and accumulated audio excess explicitly.
- Produce an auditable selection plan; never silently drop or duplicate decoded samples.
- Preserve compressed TrueHD without re-encoding.
- Validate bitstream integrity, decoded PCM continuity, A/V timing and ordinary MKV playback.

## Current commands

```text
bd-thd-branch analyse <playlist.mpls>
bd-thd-branch plan <playlist.mpls> --output branch-plan.json
bd-thd-branch validate-plan <branch-plan.json>
bd-thd-branch build <playlist.mpls> --plan branch-plan.json --output corrected.thd
```

At this stage, the CLI validates the plan format and its internal timeline invariants. Disc parsing and stream construction are explicitly reported as not implemented; `build` exits non-zero rather than writing a misleading or potentially damaged stream.

## Build

Requires Rust stable.

```sh
cargo test
cargo build --release
```

## Acceptance status

| Requirement | Status |
|---|---|
| MPLS/CLPI interpretation | Not implemented |
| M2TS/PES TrueHD extraction | Not implemented |
| AU indexing with clip/PTS provenance | Data model only |
| Playlist-aware branch AU selection | Not implemented |
| Accumulated excess accounting | Data model only |
| TrueHD parity/CRC/restart-header verification | Not implemented |
| Lossless-check verification with branch exceptions | Not implemented |
| Corrected TrueHD stream writing | Intentionally disabled |
| PCM reference comparison | Not implemented |
| MKV mux and player interoperability tests | Not implemented |

A passing plan validation is **not** evidence that the resulting audio is Dolby-conformant or that it matches a playlist presentation.

## Safety and verification principles

- Never "fix" a lossless-check byte merely to make a decoder log clean. The check is related to decoded sample state and can span branch boundaries.
- If a check field is ever changed, its enclosing restart-header integrity field must also be recalculated.
- Validate the selected presentation by decoding and comparing PCM against a trusted reference, not by checksum success alone.
- Keep an exception ledger for branch-related check mismatches rather than silently suppressing them.
- Preserve source provenance for every retained AU and record every omitted AU with a reason.

## Contributing test material

Synthetic fixtures are useful for parsers, but end-to-end acceptance requires legally obtained sample material covering at least one seamless branch, with the playlist, clip information, relevant transport-stream segments, and a known-good reference decode. Do not commit copyrighted disc contents; use small, permission-cleared fixtures or private local test data.

## License

See [LICENSE](LICENSE) once a project license has been selected.
