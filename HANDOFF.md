# Handoff — SectorScope

Written 2026-11-29 for the next agent (opencode). The repo is at
`sectorscope` (the `project-root` path in the brief is
root-owned; do not try to create it).

## Where the project stands

| Milestone | State |
| --- | --- |
| M0 progress model + git/tag | Done — tags `v0.1`, `m5`, `m6`, `m6b` |
| M1 triage + history | Done |
| M2 image-first acquisition | Done |
| M3 FAT12/16/32 salvage + space gate + export/verify | Done |
| M4 partition forensics + bad-sector→file impact | Done |
| M5 verify UI + contact sheet + evidence bundle | Done |
| M6 exFAT salvage | Done |
| M6 ext4 live-tree salvage | Done |
| M6 ext4 unlinked-inode preview | Done |
| M6 NTFS preview and export | Done |
| M7 in-place re-link + undo | **Next** |
| M8 flash health / HFS+ / Windows / macOS | Not started |

**M6 is complete.** The latest commit is `M6: NTFS preview and export`, tagged
`m6b`; before it are `b5260d9` (ext4 orphan preview), `6a9961c` (exFAT +
ext4), both under tag `m6`. Working tree is clean.
**87 core tests pass.**

## Read these first

- `docs/requirements.md` — requirement → code map and honest gaps.
- `docs/architecture.md` — module layout and data flows.
- `docs/fat-salvage.md` — export-first pipeline, FAT/exFAT/ext4/NTFS details.
- `docs/testing.md` — how every feature is exercised without root.
- `crates/core/src/fat.rs` — `SalvagePlan`, `FatEntry`, `FatInfo`,
  `SalvageOptions`, export + verify (filesystem-agnostic).
- `crates/core/src/ext4.rs` and `crates/core/src/ntfs.rs` — newest readers;
  use them as templates.
- `crates/core/src/salvage.rs` — boot-region dispatch used by CLI and GUI.
- `crates/core/src/safety.rs` — existing gates for repair.

## Verify the current state

```sh
cd sectorscope
cargo test -p sectorscope-core          # 87 passed
cargo check --workspace                 # GUI included
cargo build -p sectorscope-cli
./target/debug/sectorscope-cli selftest
```

End-to-end ext4 check (no root, no mounting):

```sh
D=/tmp/ext4test; rm -rf "$D"; mkdir -p "$D"
dd if=/dev/zero of="$D/ext4.img" bs=1M count=16 status=none
/sbin/mkfs.ext4 -q -F "$D/ext4.img"
printf 'hello\n' > "$D/hello.txt"
head -c 5000 /dev/urandom > "$D/blob.bin"
/sbin/debugfs -w -R "mkdir sub" "$D/ext4.img"
/sbin/debugfs -w -R "write $D/hello.txt HELLO.TXT" "$D/ext4.img"
/sbin/debugfs -w -R "write $D/blob.bin sub/BLOB.BIN" "$D/ext4.img"
./target/debug/sectorscope-cli salvage "$D/ext4.img" --dest "$D/out" --export
cmp "$D/hello.txt" "$D/out/live/HELLO.TXT"
cmp "$D/blob.bin" "$D/out/live/sub/BLOB.BIN"
```

End-to-end NTFS check (also root-free):

```sh
N=/tmp/ntfstest; rm -rf "$N"; mkdir -p "$N"
dd if=/dev/zero of="$N/ntfs.img" bs=1M count=32 status=none
/sbin/mkfs.ntfs -q -F "$N/ntfs.img"
head -c 5000 /dev/urandom > "$N/blob.bin"
/sbin/ntfscp "$N/ntfs.img" "$N/blob.bin" BLOB.BIN
./target/debug/sectorscope-cli salvage "$N/ntfs.img" --dest "$N/out" --export
cmp "$N/blob.bin" "$N/out/live/BLOB.BIN"
./target/debug/sectorscope-cli verify "$N/out/sectorscope-fat-manifest.json"
```

Note: `ntfsls`/`ntfscat`/`ntfsinfo` are in `/usr/bin`; `mkfs.ntfs` and
`ntfscp` are in `/sbin`. Very small files are resident in the MFT record and
are intentionally skipped (they show up in the plan notes, not the export).

## Next task: M7 — in-place re-link for FAT/exFAT, with undo

The default pipeline must stay **restore to a fresh filesystem on another
disk**. M7 adds an opt-in path that repairs the original FAT/exFAT volume from
the verified manifest, and an undo journal that makes every write reversible.
No NTFS or ext4 writes.

Suggested shape:

1. **`crates/core/src/relink.rs`** (new):
   - input: a `SalvagePlan`/manifest that has been verified (refuse otherwise);
   - for each exportable deleted entry with a name and an intact cluster run,
     compute the directory slot that will hold it and the FAT entries that must
     become end-of-chain;
   - support FAT12/16/32 (restore the 11-byte short name, rename or rebuild the
     LFN set, set attributes/size/start cluster) and exFAT (set the in-use bit
     back on the `0x85`/`0xC0`/`0xC1` entry set);
   - return a `RelinkPlan` with every sector-level write (`offset`, `bytes`,
     `reason`, before-image) so `--dry-run` prints exactly what would change.
2. **Gates** in `safety.rs`/CLI, all required:
   - target is a block device, not an image, and is **not mounted**;
   - effective uid 0;
   - `--i-have-a-backup`;
   - exact confirmation argument `REPAIR <device>`;
   - verification of the export has passed (manifest `verified: true` for every
     file used).
3. **Undo journal**:
   - before the first write, capture the original bytes of every 512-byte sector
     the plan touches (boot/FAT/root directory/allocation bitmap as applicable);
   - write it as JSON with CRC32 values through `.part` + `fsync` + atomic
     rename, next to the manifest or at `--journal FILE`;
   - `sectorscope-cli undo --journal FILE --device <dev>` restores the
     before-images, verifies CRCs, and refuses if the device changed size/serial.
4. **CLI**:
   - `sectorscope-cli relink <device> --manifest FILE --dry-run|--apply`
     (dry-run is the default; `--apply` requires the gates above);
   - `sectorscope-cli undo --journal FILE --device <dev>`.
5. **GUI** (after the CLI works): a **Re-link (dangerous)** card behind the same
   gates, showing the dry-run list, never auto-applied.
6. **Tests** (synthetic FAT images already exist in `fat.rs` tests — reuse the
   builders):
   - dry-run produces a plan but writes zero bytes;
   - apply re-links a deleted `HELLO.TXT`, and the exported copy still matches;
   - undo restores the image byte-for-byte (`cmp` in the test);
   - each gate refuses independently (mounted, non-root, missing backup flag,
     wrong confirmation, unverified manifest);
   - a crash between journal write and apply leaves a valid journal.
7. **Docs**: new `docs/relink.md`, plus updates to `docs/safety.md`,
   `docs/fat-salvage.md`, `docs/requirements.md`, `docs/testing.md` and
   `docs/cli.md`. Update this file when M7 lands.
8. **Commit** as `M7: in-place FAT/exFAT re-link with undo`, tag `m7`.

## Hard rules and environment constraints

- **Never write to the source by default.** Every read path opens read-only;
  exports write only to `--dest`. M7 writes are the single, gated exception.
- **Never mount images.** Mounting needs root here; all testing uses images plus
  `mkfs.*`, `debugfs`, `mtools`, `ntfs*` userspace tools. Never run `sudo` —
  there is no passwordless sudo.
- **Do not run interactive GUI tests on the real display** (it is locked).
  `Xvfb :99` is available:
  ```sh
  Xvfb :99 -screen 0 1600x1000x24 &
  DISPLAY=:99 ./target/debug/sectorscope
  ```
- **`cargo fmt` and `cargo clippy` are not installed.** Do not add them to the
  verification story; say so instead.
- CLI exit codes: `0` ok, `1` incomplete/affected, `2` runtime, `3` space
  refusal, `4` finder no-match, `130` cancelled.
- `verify_export` counts skipped files in `checked` but not in `ok`; tests
  assert both.
- Sparse holes are `ClusterRun { start: 0, count }`: export writes zeros and
  `impact` skips them. NTFS sparse VCN gaps use the same encoding.
- `FatEntry.no_fat_chain`, `DirRecord.data_length` and other newer manifest
  fields are serde-defaulted; keep that for any new field.
- NTFS limits are deliberate: resident streams are skipped, encrypted streams
  skipped, compressed streams exported as raw compressed bytes (`partial`), and
  `$ATTRIBUTE_LIST` extra extents are reported but not followed.

## After M7

- **M8**: flash-media health (USB/SD wear and erase counts), HFS+ catalog
  preview, and the Windows/macOS backends. Keep the read-only default.

## Definition of done for the next session

- `cargo test -p sectorscope-core` green (new total ≥ 92).
- `cargo check --workspace` green.
- CLI relink dry-run/apply/undo demonstrated on a synthetic FAT image, with
  `cmp` proving the undo restored the image exactly.
- Docs and `HANDOFF.md` updated; commit made and tagged `m7`.
