# Handoff — SectorScope

Written 2026-11-29 for the next agent (opencode). The repo is at
`sectorscope` (the `project-root` path in the brief is
root-owned; do not try to create it).

## Where the project stands

| Milestone | State |
| --- | --- |
| M0 progress model + git/tag | Done — tags `v0.1`, `m5`, `m6` |
| M1 triage + history | Done |
| M2 image-first acquisition | Done |
| M3 FAT12/16/32 salvage + space gate + export/verify | Done |
| M4 partition forensics + bad-sector→file impact | Done |
| M5 verify UI + contact sheet + evidence bundle | Done |
| M6 exFAT salvage | Done (`6a9961c`) |
| M6 ext4 live-tree salvage | Done (`6a9961c`) |
| M6 ext4 unlinked-inode preview | Done (`b5260d9`) |
| M6 NTFS preview/export | **Not started — next** |
| M7 in-place re-link + undo | Not started |
| M8 flash health / HFS+ / Windows / macOS | Not started |

Latest commits: `b5260d9` (orphan preview) on top of `6a9961c` (exFAT +
ext4), both tagged `m6`. Working tree is clean. **83 core tests pass.**

## Read these first

- `docs/requirements.md` — requirement → code map and honest gaps.
- `docs/architecture.md` — module layout and data flows.
- `docs/fat-salvage.md` — export-first pipeline, FAT/exFAT/ext4 details.
- `docs/testing.md` — how every feature is exercised without root.
- `crates/core/src/fat.rs` — `SalvagePlan`, `FatEntry`, `FatInfo`,
  `SalvageOptions`, export + verify (filesystem-agnostic).
- `crates/core/src/ext4.rs` — the newest reader; best template for NTFS.
- `crates/core/src/salvage.rs` — boot-region dispatch used by CLI and GUI.

## Verify the current state

```sh
cd sectorscope
cargo test -p sectorscope-core          # 83 passed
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
/sbin/debugfs -w -R "rm sub/BLOB.BIN" "$D/ext4.img"
./target/debug/sectorscope-cli salvage "$D/ext4.img" --dest "$D/out2" --orphan-inodes --export
cmp "$D/blob.bin" "$D/out2/deleted/inode_15.bin"   # inode number may differ
```

## Next task: NTFS preview and export (finish M6)

Goal: read NTFS read-only, list live and deleted entries in the shared
`SalvagePlan` shape, state space, and export through the existing writer.
Preview first; do not attempt in-place NTFS repair (that is not planned).

Suggested implementation order:

1. **`crates/core/src/ntfs.rs`** (new, model it on `ext4.rs`):
   - boot sector: OEM `NTFS    ` at offset 3, bytes/sector at 0x0B, sectors/
     cluster at 0x0D, total sectors at 0x28, MFT LCN at 0x30, MFT mirror LCN
     at 0x38, clusters/record at 0x40 (signed; negative = 2^-n bytes).
   - Apply the update-sequence (fixup) array to every FILE record before
     trusting fields: `US` signature at 0x04, count at 0x06, array at 0x08.
   - Parse attribute lists: `$STANDARD_INFORMATION` 0x10, `$FILE_NAME` 0x30,
     `$DATA` 0x80, `$INDEX_ROOT` 0x90, `$INDEX_ALLOCATION` 0xA0, `$BITMAP` 0xB0.
   - Non-resident `$DATA` runlists are offset/length pairs in nibbles (the
     same shape as `ClusterRun` once decoded, but LCN is absolute and VCN
     gaps are sparse — reuse `start == 0` holes).
   - Directory entries live in `$INDEX_ROOT` (small dirs) and
     `$INDEX_ALLOCATION` + `$BITMAP` (large dirs), index name `$I30`.
   - Deleted = record flag `0x0001` (in use) clear. The parent reference is in
     `$FILE_NAME`; resolve paths only when the parent record is still readable,
     otherwise use `inode_<record>.bin`-style placeholders.
   - Read `$Bitmap` (record 6, attribute 0xB0) to classify blocks as
     used/free and mark entries `ready` / `partial` / `overwritten`, exactly
     like the ext4 orphan scan.
2. **Shared types**: add `FatKind::Ntfs` (`label()` + serde), and make
   `FatInfo::cluster_offset` map `cluster * cluster_size` for NTFS (it already
   special-cases `FatKind::Ext4`; do the same for NTFS; keep `cluster_count`
   in clusters, `bytes_per_sector` = cluster size for simplicity, as ext4 does
   with blocks).
3. **Dispatch**: `salvage::plan` currently probes ext4 then falls back to FAT.
   Add an NTFS probe (OEM string) and an `Ntfs` variant to `SalvageError`.
   Keep ext4 probe first or make probes mutually exclusive — FAT's `NotFat`
   message is the final fallback.
4. **CLI/GUI**: no new commands needed. The CLI already prints the filesystem
   kind; the GUI auto-detects. Add NTFS to the "unsupported" message and docs.
   Deleted NTFS entries should be gated by `--no-deleted`; keep the existing
   option names to avoid new flags unless something is genuinely NTFS-only.
5. **Tests** (aim for 3–5 in `ntfs.rs`, keep them synthetic and root-free):
   - boot geometry + cluster size calculation (including negative
     clusters-per-record);
   - fixup application rejects a bad `US` count;
   - runlist decoding with a sparse VCN gap;
   - resident `$DATA` file and a non-resident file in a directory;
   - deleted record classification against a `$Bitmap`.
   For manual end-to-end checks the machine has `/sbin/mkfs.ntfs`, `ntfscp`,
   `ntfsls`, `ntfscat` (no `ntfsmkdir`; copy into an existing directory or
   create one with a synthetic `$INDEX_ROOT`). Example:
   ```sh
   dd if=/dev/zero of=/tmp/ntfs.img bs=1M count=32 status=none
   /sbin/mkfs.ntfs -q -F /tmp/ntfs.img
   /sbin/ntfscp /tmp/ntfs.img /tmp/hello.txt HELLO.TXT
   /sbin/ntfsls -l /tmp/ntfs.img
   ./target/debug/sectorscope-cli salvage /tmp/ntfs.img --dest /tmp/ntfs-out --export
   ```
6. **Docs**: extend `docs/fat-salvage.md` (NTFS section + support table),
   `docs/requirements.md` (row 40 area), `docs/testing.md` (test count and a
   manual NTFS check), `docs/cli.md`, `README.md`. Update `HANDOFF.md` when M6
   is complete.
7. **Commit** when tests and the manual check pass. Suggested message:
   `M6: NTFS preview and export`. Tag `m6b` (do not move the existing `m6` tag).

## Hard rules and environment constraints

- **Never write to the source.** All scans/plans/hex reads open read-only;
  exports write only to `--dest`. Repair is gated and out of scope here.
- **Never mount the images.** Mounting needs root here; all testing uses
  filesystem images plus `mkfs.*`, `debugfs`, `mtools`, `ntfs*` userspace.
  Never run `sudo` — there is no passwordless sudo.
- **Do not run interactive GUI tests on the real display** (it is locked).
  `Xvfb :99` is available:
  ```sh
  Xvfb :99 -screen 0 1600x1000x24 &
  DISPLAY=:99 ./target/debug/sectorscope
  ```
  Use `import -window "$(DISPLAY=:99 xdotool search --name SectorScope | head -1)" shot.png`
  if a screenshot is needed.
- **`cargo fmt` and `cargo clippy` are not installed.** Do not add them to the
  verification story; say so instead.
- Keep the CLI exit-code contract: `0` ok, `1` incomplete/affected, `2` runtime,
  `3` space refusal, `4` finder no-match, `130` cancelled.
- `verify_export` counts skipped files in `checked` but not in `ok`; tests
  assert both fields separately.
- Sparse holes are encoded as `ClusterRun { start: 0, count }`; export writes
  zeros for them and `impact` skips them. Keep that convention for NTFS VCN
  gaps.
- `FatEntry` fields `no_fat_chain`, `data_length` and `DirRecord`'s extras are
  serde-defaulted so old manifests stay readable; use `#[serde(default)]` for
  any new manifest field.

## After M6

- **M7**: in-place FAT/exFAT re-link from the verified manifest, with a dry-run
  plan, a write-ahead undo journal, mount-state guard and exact confirmation
  (`REPAIR <device>` plus `--i-have-a-backup`). Export stays the default.
- **M8**: flash-media health (USB/SD wear indicators), HFS+ catalog preview,
  and the Windows/macOS backends. Nothing here should compromise the read-only
  default.

## Definition of done for the next session

- `cargo test -p sectorscope-core` green (new total ≥ 86).
- `cargo check --workspace` green.
- A real NTFS image built with `mkfs.ntfs` plans, exports and verifies through
  the CLI, with `cmp` matching at least one file.
- Docs and `HANDOFF.md` updated; commit made and tagged `m6b`.
