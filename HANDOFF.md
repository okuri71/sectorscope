# Handoff — SectorScope

Written 2026-11-29. The repo is at `sectorscope` (the
`project-root` path in the brief is root-owned; do not try to create it).

## Where the project stands

| Milestone | State |
| --- | --- |
| M0 progress model + git/tag | Done — tags `v0.1`, `m5`, `m6`, `m6b`, `m7a`, `m7` |
| M1 triage + history | Done |
| M2 image-first acquisition | Done |
| M3 FAT12/16/32 salvage + space gate + export/verify | Done |
| M4 partition forensics + bad-sector→file impact | Done |
| M5 verify UI + contact sheet + evidence bundle | Done |
| M6 exFAT, ext4, ext4 orphan preview, NTFS preview/export | Done |
| M7 in-place re-link + undo | Done — FAT12/16/32, exFAT, CLI and GUI card |
| M8 flash health / HFS+ / Windows / macOS | **Partial — USB/SD flash health and HFS+ preview done; platform backends and flash refinement remain** |

Latest commit:

- `M8: HFS+ catalog preview and export` (tag `m8a`): the read-only HFS+ reader
  in `core/hfs.rs`, dispatcher wiring, synthetic tests and docs.

Earlier: `370d8f5` M7 re-link (tag `m7`; `m7a` is the earlier FAT-only slice),
`017ee67` M6 NTFS (tag `m6b`), `b5260d9` ext4 orphan preview, `6a9961c`
exFAT + ext4, `42759ef` M7 FAT. **97 core tests pass.**

## Read these first

- `docs/requirements.md` — requirement → code map and honest gaps.
- `docs/architecture.md` — module layout and data flows.
- `docs/fat-salvage.md` — export-first pipeline for FAT/exFAT/ext4/NTFS.
- `docs/relink.md` — re-link gates, journal, exFAT details, GUI, limits.
- `docs/health.md` — SMART, flash identity, SD CID age and wear.
- `docs/testing.md` — every feature exercised without root.
- `crates/core/src/relink.rs` — FAT/exFAT planner, journal, apply, undo.
- `crates/core/src/flash.rs` — sysfs/SD CID/USB identity and flash health.
- `crates/core/src/fat.rs` — `SalvagePlan`/`FatEntry`/`FatInfo`, export/verify.
- `crates/core/src/safety.rs` — repair gates.
- `crates/core/src/ext4.rs`, `crates/core/src/ntfs.rs`, `crates/core/src/hfs.rs` — other readers.

## Verify the current state

```sh
cd sectorscope
cargo test -p sectorscope-core          # 97 passed
cargo check --workspace                 # GUI included
cargo build -p sectorscope-cli
./target/debug/sectorscope-cli selftest
```

Re-link rehearsal (no root, no mounting):

```sh
R=/tmp/relinktest; rm -rf "$R"; mkdir -p "$R"
head -c 600 /dev/urandom > "$R/hello.bin"
head -c 100 /dev/urandom > "$R/gone.bin"
mformat -C -i "$R/fat.img" -t 128 -h 4 -n 32 -v RELINK -c 1 ::
mcopy -i "$R/fat.img" "$R/hello.bin" ::HELLO.TXT
mcopy -i "$R/fat.img" "$R/gone.bin" ::GONE.BIN
mdel -i "$R/fat.img" ::GONE.BIN
cp "$R/fat.img" "$R/fat.orig"
sectorscope-cli salvage "$R/fat.img" --dest "$R/out" --export
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json"
cmp "$R/fat.img" "$R/fat.orig"                       # dry run changed nothing
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json" \
    --apply --i-have-a-backup --confirm "REPAIR $R/fat.img"
mdir -i "$R/fat.img" ::                             # _ONE.BIN is back
mcopy -i "$R/fat.img" ::_ONE.BIN "$R/recovered.bin"
cmp "$R/gone.bin" "$R/recovered.bin"
sectorscope-cli undo "$R/fat.img" --journal "$R/out/sectorscope-relink-journal.json"
cmp "$R/fat.img" "$R/fat.orig"                       # byte-identical undo
```

Real ext4 and NTFS recipes are in `docs/testing.md` sections 5 and 6. The exFAT
re-link test is synthetic (`relink::tests::exfat_relink_writes_entry_set_and_undoes`)
because writing a real exFAT volume needs mounting.

## What M7 now does

- **FAT12/16/32:** root entry + FAT chain; 8.3 names; free-or-intact chains.
- **exFAT:** scans the root chain for the `0x81` bitmap and `0x82` up-case
  table; writes bitmap bits, a checksummed `0x85`/`0xC0`/`0xC1` set with
  UTF-16 name + name hash, and FAT links only when runs are fragmented.
- **Journal:** every touched sector, CRC32, `.part` + `fsync` + rename before
  the first write; read-back verification; byte-exact undo.
- **GUI:** Filesystem salvage → **Re-link in place (dangerous)**; preview,
  blockers, backup checkbox, exact `REPAIR <device>`, red apply button, Undo.
- **Refusals:** exFAT fragmented bitmap, allocated clusters on `partial`
  entries, no free root set, unverified export, any failed safety gate.

## What the HFS+ preview does

- Reads the volume header at offset 1024 (`H+`/`HX`), allocation block size,
  total/free blocks, file and folder counts, timestamps and the journal flag.
- Walks the catalog B-tree leaf chain, rebuilding folder paths from the
  `(parentID, name)` keys and decoding UTF-16 names.
- Resolves fork extents through the extent overflow B-tree when the eight
  inline descriptors do not cover the declared length; the synthetic test
  exercises this deliberately.
- Previews deleted files from catalog nodes outside the live leaf chain and
  uses the allocation bitmap to mark them `ready`, `partial` or `overwritten`
  (`partial` stops before the first reallocated block).
- Exports data forks through the shared pipeline; resource forks are reported,
  not exported. HFS+ is never written to, and the journal is not replayed.

## Remaining M8 work

1. **Platform backends.** Windows/macOS device enumeration and raw-read paths
   are still Linux-only. Keep Linux-first documentation; do not claim builds
   that cannot be tested here. See `docs/platforms.md`.
2. **Flash health refinement.** SD CSD speed/class fields, eMMC `life_time`
   estimates when sysfs exposes them, and better USB-bridge identification.
   The current module deliberately reports missing telemetry as a limitation.

## Hard rules and environment constraints

- **Never write to the source by default.** Reads are read-only; exports write
  only to `--dest`. `relink --apply` and `undo` are the single gated exception.
- **Never mount images.** All testing uses images plus `mkfs.*`, `debugfs`,
  `mtools`, `ntfs*` userspace tools. Never run `sudo` — no passwordless sudo.
- **Do not test on the real display** (locked). `Xvfb :99` is available.
- **`cargo fmt`/`clippy` are not installed.** Do not claim them; say so.
- CLI exit codes: `0` ok, `1` nothing to do/incomplete/attention, `2` runtime,
  `3` space refusal, `4` finder no-match, `130` cancelled.
- `verify_export` counts skipped files in `checked` but not `ok`.
- Sparse holes are `ClusterRun { start: 0, count }`; export writes zeros and
  `impact` skips them.
- New manifest fields must be `#[serde(default)]` to keep older reports
  readable.
- Re-link limits are deliberate: root directory only, no FAT LFN, no nested
  paths, partial files truncated, no cluster stealing, no NTFS/ext4 writes.
- exFAT system files are normally contiguous even when their FAT chain is not
  populated; `read_exfat_stream` falls back to consecutive clusters.
- SD CID is big-endian 16 bytes: OEM at `[1..3]`, product `[3..8]`, serial
  `[8..12]`, manufacture date `[12..14]` (month `0x0F` high nibble, year offset
  2000).

## Definition of done for the next session

- `cargo test -p sectorscope-core` green (currently 97).
- `cargo check --workspace` green.
- HFS+ preview, export and verify demonstrated on the synthetic image.
- Docs and this file updated; commit and tag only when the slice is complete.
- Remaining M8 acceptance: Windows/macOS backends (cannot be built or tested
  in this environment) and the flash CSD/eMMC refinements.
