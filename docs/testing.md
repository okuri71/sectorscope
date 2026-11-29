# Testing

SectorScope is tested at three levels. None of them require a real disk or
root, which keeps the suite safe to run anywhere.

## 1. Unit tests (core)

```sh
cargo test -p sectorscope-core
```

Current coverage (113 core tests, 5 display-free GUI tests and 3 CLI tests, all passing):

| Area | Tests |
| --- | --- |
| Formatting | decimal/IEC sizes, duration, shell escaping |
| Device | target kind labels, MMC → flash media type, `Win32_DiskDrive` and `Get-Partition` JSON mapping with parent inheritance, `diskutil list`/`info -plist` whole-disk and partition parsing, mount fallback (Linux-run; platform commands untested) |
| SMART | attribute raw-string parsing, failed SMART → critical, pending sectors → critical, `/dev/rdiskN` normalized to `/dev/diskN` for smartctl |
| Filesystem | read-only vs repair plans, exact-confirmation enforcement, missing target safety, Windows `chkdsk` plans, macOS `fsck_hfs`/`fsck_exfat` plans with raw-path normalization |
| Safety | confirmation string must match exactly |
| Scan | aligned buffer, full image scan, resumed scan skips completed tiles |
| Carve | type-list parsing, end-to-end PNG survey + extraction + manifest |
| Progress | EWMA rate, ETA, completion, stall detection, stage weighting |
| Triage | media vs filesystem vs transport scoring, split evidence, missing evidence |
| History | JSONL round-trip, growth warnings, corrupt-line tolerance |
| Space | margin/rounding, shortfall, FAT32 4 GiB blocker, nearest existing parent |
| Image | byte-for-byte copy, preflight, destination guard, fast-skip zeros, resume offset, rate limit |
| FAT salvage | FAT12/FAT32 boot parsing, VFAT LFN checksum/assembly, live/deleted/nested planning, fragmented chains, overwritten detection, lost chains, export + verify + resume |
| exFAT salvage | boot geometry, entry sets and UTF-16 names, `NoFatChain` contiguous files, FAT-chained fragments, deleted entries, bitmap-based lost chains, export + verify |
| ext4 salvage | ext2/ext3/ext4 naming from feature flags, extent trees, sparse holes, legacy block maps, directory walk, unlinked-inode preview with block-bitmap states, export + verify |
| NTFS salvage | boot geometry and record-size calculation, fixup validation, runlist decoding with sparse holes and signed deltas, directory index walk, deleted-record preview with `$Bitmap` states, export + verify |
| HFS+ salvage | volume-header geometry and timestamps, non-HFS rejection, catalog key/UTF-16 paths, catalog fork continued through the extent overflow B-tree, deleted stale-node preview with allocation-bitmap states, export + verify |
| Re-link | FAT: dry run writes nothing, apply re-links a deleted entry, read-back verification, exact backup/confirmation gates, undo restores the image byte-for-byte, an unverified export is refused. exFAT: entry-set checksum, allocation bitmap reuse, full UTF-16 name, apply + byte-exact undo |
| Flash | SD CID identity/manufacture-date parsing, CSD capacity/block size, SSR speed class/UHS grade/AU size, eMMC lifetime bands and PRE_EOL grading, eMMC sysfs directory read end to end, USB bridge VID/PID discovery, image targets report no flash telemetry |
| Utilities | Windows elevation output parsing (`True`/`False`, case and newline tolerant) |
| GUI (unit) | synthetic SD and eMMC flash reports produce the expected Health-tab rows; synthetic mounted/unmounted Windows `chkdsk` and macOS `fsck_hfs` plans drive the check/repair button gates and name the failing gate (no display needed) |
| CLI (unit) | `check` dry-run prints planned `chkdsk`/`fsck_hfs` commands, privilege note and repair hint without executing anything |
| CLI (integration) | generates a 4 MiB FAT12 image with `mkfs.fat`, runs `check --run --json` and asserts the outcome is a successful read-only `fsck.fat` command; a second test proves repair is refused without the backup acknowledgement and with a wrong confirmation. Skipped when dosfstools is absent |
| Hex | window reads, short read, past-end handling, ASCII mapping, literal search with case folding, chunk-boundary match, printable-run extraction, hit limit and cancellation |
| Partition | synthetic MBR primaries + extended chain, GPT entries and names, backup-header fallback when the primary CRC is bad, overlap/gap warnings |
| Impact | bad/slow spans joined to files, destroyed vs damaged, unassigned bytes outside any file, intact filtering |
| Verification | re-check exported files, detect a tampered byte, missing and skipped entries |
| Evidence | copies with CRC32, collision-free names, missing-source warnings, in-place artifacts |

These run against temporary images under `tempfile`. No device is touched.

## 2. CLI self-test (end-to-end)

```sh
cargo run -q -p sectorscope-cli -- selftest
```

It creates a temporary image containing a valid PNG, then:

1. scans it and asserts zero errors;
2. surveys it and asserts exactly one complete PNG candidate;
3. extracts it and asserts the file and manifest exist;
4. removes the temporary directory.

Expected output:

```
Selftest image: /tmp/.../selftest.img (8.83 KB)
Scan OK: 8.83 KB read, 0 errors
Survey OK: 1 complete candidate(s), estimated payload 641 B
Extract OK: /tmp/.../000001_png_000000004096.png (641 B), manifest ...
Selftest passed.
```

## 3. Image check

Imaging is safe to exercise on a file, and the map is the important output:

```sh
head -c 8388608 /dev/urandom > /tmp/src.img
sectorscope-cli image /tmp/src.img -o /tmp/out.img --dry-run
sectorscope-cli image /tmp/src.img -o /tmp/out.img --rate 40MiB
cmp /tmp/src.img /tmp/out.img
sectorscope-cli image /tmp/src.img -o /tmp/out.img      # already complete
```

Verify that:

- the dry run prints required and available space and writes nothing,
- an 8 MiB copy matches `cmp` byte for byte,
- the map reports `completed: true` and `resume_offset` equals the size,
- editing `resume_offset` to half and re-running copies only the second half,
- pointing the destination at a full filesystem exits `3` and creates no file.

## 4. FAT/exFAT salvage check

FAT media can be built and salvaged entirely with files:

```sh
D=/tmp/fattest; rm -rf "$D"; mkdir -p "$D"
head -c 600 /dev/urandom > "$D/hello.bin"
head -c 100 /dev/urandom > "$D/del.bin"
mformat -C -i "$D/fat.img" -t 128 -h 4 -n 32 -v SALVAGE -c 1 ::
mcopy -i "$D/fat.img" "$D/hello.bin" ::HELLO.TXT
mmd -i "$D/fat.img" ::SUBDIR
mcopy -i "$D/fat.img" "$D/hello.bin" ::SUBDIR/INNER.TXT
mcopy -i "$D/fat.img" "$D/del.bin" ::DELETED.BIN
mdel -i "$D/fat.img" ::DELETED.BIN
sectorscope-cli salvage "$D/fat.img" --dest "$D/out"
sectorscope-cli salvage "$D/fat.img" --dest "$D/out" --export
cmp "$D/hello.bin" "$D/out/live/HELLO.TXT"
cmp "$D/del.bin" "$D/out/deleted/_ELETED.BIN"
sectorscope-cli salvage "$D/fat.img" --dest "$D/out" --export   # no-op, verified
```

Verify that:

- the plan shows the volume label, geometry and the space breakdown,
- deleted entries are listed as `deleted` with `_` in place of the lost byte,
- exported live and deleted files match the originals byte for byte,
- the manifest records `verified: true` for each file,
- a second export writes zero bytes and skips the verified files,
- pointing `--dest` at a full filesystem exits `3` and creates no tree.

HFS+ has no portable userspace writer here, so its coverage is the synthetic
image in `hfs::tests` rather than a recipe. The tests build a volume with a
live file, a nested file, a deleted stale-node record and a catalog fork that
continues through the extent overflow file, then assert the plan, the export
bytes and the read-back verification.

`mformat`, `mcopy`, `mmd` and `mdel` are part of `mtools`.

## 5. ext4 salvage check

`mkfs.ext4` and `debugfs` can build and populate an image without root or a
mount:

```sh
D=/tmp/ext4test; rm -rf "$D"; mkdir -p "$D"
dd if=/dev/zero of="$D/ext4.img" bs=1M count=16 status=none
/sbin/mkfs.ext4 -q -F "$D/ext4.img"
printf 'hello from ext4\n' > "$D/hello.txt"
head -c 5000 /dev/urandom > "$D/blob.bin"
/sbin/debugfs -w -R "mkdir sub" "$D/ext4.img"
/sbin/debugfs -w -R "write $D/hello.txt HELLO.TXT" "$D/ext4.img"
/sbin/debugfs -w -R "write $D/blob.bin sub/BLOB.BIN" "$D/ext4.img"
sectorscope-cli salvage "$D/ext4.img" --dest "$D/out"
sectorscope-cli salvage "$D/ext4.img" --dest "$D/out" --export
cmp "$D/hello.txt" "$D/out/live/HELLO.TXT"
cmp "$D/blob.bin" "$D/out/live/sub/BLOB.BIN"
sectorscope-cli verify "$D/out/sectorscope-fat-manifest.json"

# unlinked-inode preview (after deleting a file with debugfs)
/sbin/debugfs -w -R "rm sub/BLOB.BIN" "$D/ext4.img"
sectorscope-cli salvage "$D/ext4.img" --dest "$D/out2" --orphan-inodes
```

Verify that:

- the plan names the filesystem `ext4`, the block count and the volume label,
- `lost+found` appears as an empty directory and both files are `ready`,
- the exported files match the originals byte for byte,
- verification is healthy and a re-run writes nothing,
- `--orphan-inodes` lists the deleted inode as `inode_<n>.bin` with a block
  bitmap verdict, and the default plan does not scan for it.

## 6. NTFS preview check

NTFS images can be built and populated with the ntfs-3g userspace tools, no
mount or root required:

```sh
N=/tmp/ntfstest; rm -rf "$N"; mkdir -p "$N"
dd if=/dev/zero of="$N/ntfs.img" bs=1M count=32 status=none
/sbin/mkfs.ntfs -q -F "$N/ntfs.img"
head -c 5000 /dev/urandom > "$N/blob.bin"
/sbin/ntfscp "$N/ntfs.img" "$N/blob.bin" BLOB.BIN
sectorscope-cli salvage "$N/ntfs.img" --dest "$N/out"
sectorscope-cli salvage "$N/ntfs.img" --dest "$N/out" --export
cmp "$N/blob.bin" "$N/out/live/BLOB.BIN"
sectorscope-cli verify "$N/out/sectorscope-fat-manifest.json"
```

Verify that:

- the plan names the filesystem `NTFS` and the cluster size from the boot
  sector,
- NTFS metadata records (`$MFT`, `$Extend`, …) do not appear as user files,
- a non-resident file exports byte for byte and verifies healthy,
- a resident (very small) file is reported as skipped rather than exported,
- `--orphan-inodes` (alias `--orphan-records`) previews deleted MFT records
  with `$Bitmap`-based ready/partial/overwritten states.

## 7. Hex finder check

```sh
printf '\0\0Hello World\0HELLO WORLD\0' > /tmp/find.bin
sectorscope-cli hex /tmp/find.bin --find "Hello World"      # 1 hit, exit 0
sectorscope-cli hex /tmp/find.bin --find "hello world" -i   # 2 hits
sectorscope-cli hex /tmp/find.bin --strings --min-run 5     # two runs
sectorscope-cli hex /tmp/find.bin --find "absent"; echo $?  # no hits, exit 4
```

Verify that offsets are byte-accurate, case folding is optional, printable-run
mode ignores short runs, and the GUI **Hex / ASCII** tab lists hits and jumps
to one when clicked.

## 8. Health sweep check

The health feature is read-only and needs no writes:

```sh
sectorscope-cli health          # user mode: shows UNKNOWN + permission reason
sudo sectorscope-cli health     # root: real SMART grades
sectorscope-cli health --json   # machine-readable array
```

Verify that:

- each physical disk appears once (partitions are rolled up),
- removable media is included,
- an unreadable drive reports the exact reason instead of a blank grade,
- exit code is `1` when any drive is `WARNING`/`CRITICAL`.

## 9. Forensics check

Partition tables and impact mapping both work on synthetic images:

```sh
# MBR with two primaries and an extended chain
sectorscope-cli partitions /tmp/m4test/ptest.img --json | jq '.scheme, (.entries|length)'

# a GPT image: primary and backup headers, CRCs and names
sectorscope-cli partitions gpt.img

# map a known-bad image range onto a file from the plan
sectorscope-cli impact fat.img --image-map copy.img.map.json --salvage-plan plan.json
echo $?   # 1 when a file is affected
```

Verify that:

- an MBR with a bootable FAT32 primary and a logical NTFS partition lists all
  entries with the correct absolute offsets,
- corrupting the primary GPT header CRC makes the report say
  `backup header was used` and keep both entries,
- an overlapping partition produces a warning and a gap list,
- a bad range inside a file's cluster run names that file with a byte-accurate
  `file_offset`, and `unassigned_bad_bytes` covers ranges outside every file,
- a fully covered file is `destroyed`, a partially covered one `damaged`, and a
  readable-but-slow one `slow`,
- the GUI **Forensics** tab runs both reports without blocking the window and
  the table scrolls within the pane.

## 10. Verification, evidence and contact-sheet check

```sh
# after an export
sectorscope-cli verify "$DEST/sectorscope-fat-manifest.json"; echo $?   # 0 when healthy

# bundle the reports
sectorscope-cli evidence disk.img --dest /tmp/bundle \
    --scan scan.json --partitions partitions.json --salvage-manifest \
    "$DEST/sectorscope-fat-manifest.json"

# corrupt one exported file and verify again
printf 'x' >> "$DEST/live/HELLO.TXT"
sectorscope-cli verify "$DEST/sectorscope-fat-manifest.json"; echo $?   # 1, status mismatch
```

Verify that:

- a healthy export exits `0` and a changed file is reported as `mismatch`,
- the bundle contains `README.md` and `sectorscope-evidence.json` plus one copy
  of each artifact, with CRC32 values in the index,
- a missing `--scan` path only produces a warning and exit `1`, while the rest
  of the bundle is still written,
- the GUI **Re-verify export** table lists non-ok files, and the **Evidence
  bundle** card copies the current in-memory reports,
- **Recovery → Load thumbnails** shows recovered JPEG/PNG/GIF copies and skips
  undecodable files.

## 11. In-place re-link rehearsal

FAT media can be rehearsed entirely with files:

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

# dry run: must not change a byte
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json"
cmp "$R/fat.img" "$R/fat.orig"

# apply behind every gate
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json" \
    --apply --i-have-a-backup --confirm "REPAIR $R/fat.img"
mdir -i "$R/fat.img" ::            # the deleted file is back as an 8.3 name
mcopy -i "$R/fat.img" ::_ONE.BIN "$R/recovered.bin"
cmp "$R/gone.bin" "$R/recovered.bin"

# undo restores the original image exactly
sectorscope-cli undo "$R/fat.img" --journal "$R/out/sectorscope-relink-journal.json"
cmp "$R/fat.img" "$R/fat.orig"
```

Also verify that `--apply` without `--i-have-a-backup`, or with a wrong
`--confirm`, is refused and leaves the image unchanged.

exFAT re-link is covered by the synthetic image test
`relink::tests::exfat_relink_writes_entry_set_and_undoes`: it asserts the
`0x85` entry set, its checksum, the reused allocation bit, and `cmp`-equivalent
bytes after undo. Real exFAT media cannot be written without mounting, so no
unprivileged real-media rehearsal exists.

## 11b. Flash identity check

```sh
sectorscope-cli flash disk.img          # no live telemetry, exit 0
sectorscope-cli flash /dev/sdb          # SD/USB identity; SMART may be unavailable
sectorscope-cli flash --json
```

On a machine with an SD card, confirm the OEM/product/serial and manufacture
date match the label, and that a missing `smartctl` path is reported as a
bridge limitation rather than `CRITICAL`. When the host exposes them, also
confirm the CSD capacity and the SSR speed class match the label. On a machine
with eMMC, compare `life_time`/`pre_eol_info` with
`cat /sys/bus/mmc/devices/mmc0:*/life_time` and `.../pre_eol_info`; the report
shows the band midpoint and grades 80%+ wear as `WARNING`. The GUI **Health**
tab shows the same fields per flash device, plus the USB bridge ID.

The parsers are covered without hardware by
`flash::tests::parses_sd_csd_capacity_and_write_protect`,
`parses_sd_status_speed_class_and_allocation_unit`,
`parses_emmc_lifetime_bands_and_pre_eol`,
`emmc_urgent_eol_raises_unknown_grade` and
`identifies_usb_bridge_vid_and_pid`. The Windows/macOS enumeration parsers are
covered by `device::tests::parses_windows_diskdrive_json`,
`parses_windows_partition_json_and_skips_letterless_entries`,
`partitions_inherit_parent_disk_identity`,
`parses_diskutil_list_and_info` and
`platform_mount_fallback_treats_attached_volumes_as_busy`. The platform
check/repair planners are covered by
`fs::tests::windows_plans_use_chkdsk_and_gate_repair` and
`fs::tests::macos_plans_use_raw_disk_paths_and_fsck`, and the GUI gate logic by
`unmounted_windows_plan_allows_check_and_gated_repair`,
`mounted_plan_blocks_check_and_repair` and
`macos_plan_is_shown_and_respects_the_running_state`, and the dry-run previews
by `dry_run_previews_platform_plans_without_running_anything`. No Windows/macOS
host was available, so the platform commands themselves remain unverified.

`.github/workflows/platform-check.yml` has three jobs: Ubuntu runs the full
suite (installing dosfstools so the FAT12 integration tests do not skip), and
Windows and macOS each run `cargo check --workspace --all-targets`. It has not
run in this offline environment; it exists so the platform-only branches at
least have to compile and the Linux integration path runs before a release.

A real 8 GB SD card in a Realtek `0bda:0129` USB reader was also checked on
2026-11-29. The CLI and GUI both reported the card identity and manufacture
date, 7.75 GB, Class 10, U1, an 8 MiB allocation unit and the USB bridge, with no
SMART through the bridge. That run found an off-by-one CID serial/date decode
and a decimal-only sysfs serial override; both are fixed and covered by the
CID test above.

## 12. Manual GUI check (X11)

```sh
WINIT_UNIX_BACKEND=x11 ./target/debug/sectorscope
```

Verify:

- Device list populates and a target is auto-selected.
- Overview shows identity, geometry, health and filesystem panels.
- Surface scan tab: start a scan on an image file, confirm the progress bar
  moves, the percentage updates, and the current tile pulses.
- Recovery tab: survey an image with a known PNG/JPEG, confirm the per-type
  table and space estimate.
- Hex/ASCII tab: open an image, confirm bytes and the ASCII gutter, then use
  Start/Prev/Next/End and change bytes-per-line; the offset field and dump must
  stay in sync.
- Check/repair tab: confirm the read-only plan is shown and the repair button
  stays disabled until the confirmation string matches.
- Triage tab: run it on an image, confirm the verdict card, confidence, scores,
  evidence rows and the trend/history panel render. With no scan/check the
  verdict should be `INCONCLUSIVE`, not `GOOD`.
- Global progress strip: start a scan and a triage run, confirm the strip shows
  stage, percent, rate, ETA and elapsed, and that stray results do not leave a
  phantom bar.
- Log tab records each action.

A screenshot can be captured with:

```sh
import -window "$(xdotool search --name SectorScope | head -1)" shot.png
```

## Testing on a real device (careful)

If you want to exercise SMART or raw I/O for real:

- Use a **spare** drive, not your system disk.
- Prefer an image file for anything that writes.
- For SMART/permission checks, `sectorscope-cli info /dev/sdX` as root is
  enough; it is read-only.
- Never test repair on a drive you care about.

## CI suggestion

A minimal pipeline:

```yaml
steps:
  - run: cargo fmt --check
  - run: cargo clippy -- -D warnings
  - run: cargo test -p sectorscope-core
  - run: cargo run -q -p sectorscope-cli -- selftest
  - run: cargo build --release
```

The GUI build needs X11/GL headers; cache the Rust toolchain and `target/`.
