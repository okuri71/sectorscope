# Handoff — SectorScope

Written 2026-11-29. Run every command from the project root.

## Where the project stands

| Milestone | State |
| --- | --- |
| M0 progress model + git/tag | Done — tags `v0.1`, `m5`, `m6`, `m6b`, `m7a`, `m7`, `m8a`, `m8b`, `m8c`, `m8d`, `m8e`, `m8f`, `m8g`, `m8h` |
| M1 triage + history | Done |
| M2 image-first acquisition | Done |
| M3 FAT12/16/32 salvage + space gate + export/verify | Done |
| M4 partition forensics + bad-sector→file impact | Done |
| M5 verify UI + contact sheet + evidence bundle | Done |
| M6 exFAT, ext4, ext4 orphan preview, NTFS preview/export | Done |
| M7 in-place re-link + undo | Done — FAT12/16/32, exFAT, CLI and GUI card |
| M8 flash health / HFS+ / Windows / macOS | Done on Linux — USB/SD/eMMC health, HFS+ preview, Windows/macOS enumeration scaffolds (untested on those OSes) |

Latest commit:

- `4273c0f` M8: repair-gate test, Linux CI and blocker context (tag `m8h`): a second
  FAT12 integration test proves repair is refused without the backup
  acknowledgement and with a wrong confirmation, CI runs the full suite on
  Ubuntu, and each blocker shows the detected filesystem/mountpoint.
  **113 core + 5 GUI + 3 CLI tests pass.**

Earlier: `3ae9197` M8: blocker fixes, macOS CI and a real FAT check
(tag `m8g`): every Check-tab blocker carries its clearing action, the compile
job covers both `windows-latest` and `macos-latest`, and a CLI integration test
builds a 4 MiB FAT12 image and runs a read-only `fsck.fat` on it.

Earlier: `3c79bdc` M8: named check blockers, CLI dry-run test and Windows CI
(tag `m8f`): the Check tab names every failing gate instead of only disabling
the button, `check` dry-run formatting is pure and tested for
`chkdsk`/`fsck_hfs`, and a `windows-latest` job compiles the workspace including
test targets.

Earlier: `a30f5a2` M8: Windows elevation probe, GUI check-plan tests and
platform-check docs (tag `m8e`): a cached PowerShell administrator probe behind
`is_root`, headless tests for mounted/unmounted `chkdsk`/`fsck_hfs` button
gates, and `docs/platform-checks.md` covering every platform plan and gate.

Earlier: `548b26d` M8: platform SMART/check planning and headless GUI flash tests
  (tag `m8d`): `smartctl` path normalization for macOS raw disks, `chkdsk` and
  `fsck_hfs`/`fsck_msdos`/`fsck_exfat` check/repair plans behind the existing
  gates, an end-to-end eMMC sysfs test and two pure-render Health-row tests.

Earlier: `42fcfdd` M8 platform partitions/mounts, flash docs and real-card
fixes (tag `m8c`): Windows `Get-Partition`/`Get-Volume` and macOS
partition/mount enumeration, MMC media labelled `flash`, a dedicated
`docs/flash-telemetry.md`, and an off-by-one SD CID serial/date decode found
on a real card.

Earlier: `a8cc344` M8 flash telemetry + platform scaffolds (tag `m8b`),
`0757f21` M8 HFS+ preview (tag `m8a`), `370d8f5` M7 re-link (tag `m7`;
`m7a` is the earlier FAT-only slice), `017ee67` M6 NTFS (tag `m6b`),
`b5260d9` ext4 orphan preview, `6a9961c` exFAT + ext4, `42759ef` M7 FAT.

## Read these first

- `docs/requirements.md` — requirement → code map and honest gaps.
- `docs/architecture.md` — module layout and data flows.
- `docs/fat-salvage.md` — export-first pipeline for FAT/exFAT/ext4/NTFS.
- `docs/relink.md` — re-link gates, journal, exFAT details, GUI, limits.
- `docs/health.md` — SMART, flash identity, SD CID age and wear.
- `docs/platform-checks.md` — per-platform check/repair commands and gates.
- `docs/flash-telemetry.md` — SD CSD/SSR and eMMC lifetime register layouts.
- `docs/testing.md` — every feature exercised without root.
- `crates/core/src/relink.rs` — FAT/exFAT planner, journal, apply, undo.
- `crates/core/src/flash.rs` — sysfs/SD CID/USB identity and flash health.
- `crates/core/src/fat.rs` — `SalvagePlan`/`FatEntry`/`FatInfo`, export/verify.
- `crates/core/src/safety.rs` — repair gates.
- `crates/core/src/ext4.rs`, `crates/core/src/ntfs.rs`, `crates/core/src/hfs.rs` — other readers.

## Verify the current state

```sh
cd sectorscope
cargo test -p sectorscope-core          # 113 passed
cargo test -p sectorscope-gui           # 5 tests (flash rows + check gates), no display
cargo test -p sectorscope-cli           # 3 tests (plan preview + FAT12 fsck + repair refusal)
cargo check --workspace --all-targets   # compiles tests too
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

## What the flash refinement does

- **SD:** decodes CSD structure 1.0/2.0/3.0 (capacity, read/write block size,
  write-protect flags) and the SD Status register (Class 2/4/6/10, U1/U3,
  V6–V90, AU size, discard support) when `/sys/.../csd` and `ssr` exist.
- **eMMC:** reads `name`, `date`, `manfid`, `serial`, `fwrev`, `life_time` and
  `pre_eol_info`. Lifetime codes are 10% bands (0x01 = 0–10%, 0x0A = 90–100%,
  0x0B = exceeded); it reports the band midpoint. 80%+ is `WARNING`, 90%+ or
  PRE_EOL urgent is `CRITICAL`. A low-wear eMMC with no SMART is `GOOD` with a
  note rather than `UNKNOWN`.
- **USB:** walks the canonical sysfs path up to the USB device directory and
  reports `idVendor`/`idProduct`, manufacturer, product, serial and link speed.
- **Missing telemetry** is a note, never a failure.

## Platform scaffolds

`device.rs` now has real entry points for Windows and macOS:

- Windows: `list_targets()` runs PowerShell `Get-CimInstance Win32_DiskDrive`
  plus a joined `Get-Partition`/`Get-Volume` query;
  `parse_windows_drives`/`parse_windows_partitions` map the JSON to disks and
  lettered partitions with `C:\` mount points, and `inspect_target` resolves
  `\\.\PhysicalDriveN` through enumeration. Letterless partitions are skipped
  until an openable volume path exists.
- macOS: `list_targets()` runs `diskutil list` then `diskutil info -plist` per
  whole disk and partition; `parse_diskutil_list`,
  `parse_diskutil_partitions` and `parse_diskutil_info` are the seams, and
  `/dev/rdiskN` is the read path. Volume name, filesystem and mount point come
  from the same plist.
- Both enrich partitions from their parent disk and treat an attached volume as
  busy through `fallback_mount_entries` (no `/proc` on those hosts).
- SMART runs through `smartctl` on both; macOS `/dev/rdiskN` is normalized to
  `/dev/diskN` for `smartctl` while reads keep the raw device.
- Check/repair planning: Windows `chkdsk X:` (read-only) and `chkdsk X: /f`
  (gated); macOS `fsck_hfs`, `fsck_msdos` and `fsck_exfat` with `-n`/`-y`.
  APFS returns no plan and stays guidance-only.
- Windows elevation: `util::is_root()` runs one cached PowerShell principal
  query. macOS uses the real uid as before.
- `.github/workflows/platform-check.yml` runs the full suite on Ubuntu (with
  dosfstools) and compiles with `--all-targets` on `windows-latest` and
  `macos-latest`. The workflow has not run here.
- CLI integration tests validate the read-only path end to end (`mkfs.fat`
  builds a FAT12 image, `check --run --json` runs `fsck.fat -n`) and prove
  repair is refused without both gates. They skip when dosfstools is missing.

All parsers and planners have unit tests that run on Linux. **No Windows or
macOS build or run has been performed here**; commands, raw reads, elevation
checks and the GUI are still unverified there. Keep `docs/platforms.md` honest.

## Real hardware check (2026-11-29)

An 8 GB SD card in a Realtek `0bda:0129` USB reader was read end to end:

- The CID decoded to a manufacturer, OEM/product code, serial and
  manufacture date (specific values deliberately not recorded here).
- CSD gave 7.75 GB, 512-byte blocks; SSR gave Class 10, U1 and an 8 MiB AU.
- No SMART (expected through this bridge); the card graded `AGING` because it
  is 12.2 years old with no wear telemetry.
- The GUI **Health** card showed the same fields without overflow.

This run exposed an off-by-one SD CID serial/date decode (PSN is `[9..13]`,
MDT year is `((b[13] & 0x0f) << 4) | (b[14] >> 4)`, month is `b[14] & 0x0f`)
and a decimal-only sysfs serial override; both are fixed and covered by tests.

## Remaining M8 validation

1. **eMMC hardware.** Still no eMMC device, so `life_time`/`pre_eol_info` are
   fixture-tested only (the sysfs directory read is now tested end to end).
   Validate on an eMMC 5.0+ host before calling those fields confirmed.
2. **Windows/macOS.** The Windows CI job now guards compilation, but the
   scaffolds still need runtime exercise on those hosts, including
   `chkdsk`/`fsck` execution, the PowerShell elevation probe and GUI support
   per platform. The probe's output parser is tested; its Windows execution is
   not.

## Important register layouts (for the next session)

- CSD is 128 bits, MSB first, exposed as 32 hex chars: structure 127:126,
  READ_BL_LEN 83:80, C_SIZE 69:48 (v2) or 75:48 (v3, 28 bits), C_SIZE_MULT
  49:47 (v1), permanent/temporary write protect 13/12, WRITE_BL_LEN 25:22.
- SSR is 512 bits, exposed as 128 hex chars, MSB first: SPEED_CLASS byte 8,
  AU_SIZE high nibble of byte 10, UHS_SPEED_GRADE high nibble of byte 14,
  VIDEO_SPEED_CLASS byte 15, DISCARD_SUPPORT bit 313 (byte 24, mask 0x02).
- eMMC sysfs: `life_time` is `"0xAA 0xBB"` (type A, type B), `pre_eol_info`
  is 1 normal / 2 warning / 3 urgent, `date` is `MM/YYYY`.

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
- SD CID is big-endian 16 bytes: OEM `[1..3]`, product `[3..8]`, PRV `[8]`,
  serial `[9..13]`, MDT year = `((b[13] & 0x0f) << 4) | (b[14] >> 4)` plus
  2000, month = `b[14] & 0x0f`. The kernel's `serial` attribute is hex, not
  decimal.

## Definition of done for the next session

- `cargo test -p sectorscope-core` green (currently 113).
- `cargo test -p sectorscope-gui` green (5 tests).
- `cargo test -p sectorscope-cli` green (3 tests).
- `cargo check --workspace --all-targets` green.
- `cargo check --workspace` green.
- HFS+ preview, export and verify demonstrated on the synthetic image.
- Flash CSD/SSR/eMMC/USB parsing covered by tests; platform parsers covered.
- Docs and this file updated; commit and tag only when the slice is complete.
- Remaining acceptance needs hardware/hosts this environment does not have:
  a real SD card or eMMC device and a Windows/macOS build machine.
