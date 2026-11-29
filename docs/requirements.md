# Requirements → implementation map

The table maps each request in the original brief to the code and docs that
deliver it. Status values: **Done** (Linux), **Partial**, **Roadmap**,
**Not feasible** (with the reason and fallback).

| # | Requirement | Status | Where |
| --- | --- | --- | --- |
| 1 | GUI application | Done | `crates/gui` (`sectorscope`) |
| 2 | Show all available device information | Done | `core/device.rs`, `core/smart.rs`, `core/fs.rs`; Overview tab |
| 3 | Check software/filesystem issues | Done | `core/fs.rs`; Check/repair tab; `sectorscope-cli check` |
| 4 | Fix software/filesystem issues | Done (gated) | `core/fs.rs::run_check`, `core/safety.rs`; exact confirmation string |
| 5 | Hard drives and removable media | Done | `lsblk` + sysfs enumerate USB/SD/optical; `removable` flag surfaced |
| 6 | Age status | Done (usage age) | SMART power-on hours → days/years; calendar age is not exposed by SMART and is reported as unknown |
| 6a | Health state of every HDD/removable drive at a glance | Done | Background health sweep + **Health** tab, list badges, and `sectorscope-cli health`; see `health.md` |
| 7 | All possible data | Done (best effort) | Identity, geometry, SMART attributes, filesystem metadata, mount state |
| 8 | Progress bar with percentage | Done | GUI Progress card; CLI TTY bar + non-TTY percentage |
| 9 | Grid of coloured squares showing the portion being read/checked | Done | `crates/gui/src/grid.rs`; current tile pulses white/blue; the map scrolls to the end of the disk |
| 10 | All filesystems | Partial | Plans for ext2/3/4, FAT, exFAT, NTFS, XFS, Btrfs, F2FS, Minix, HFS+; safe guidance for LUKS/ZFS/RAID/read-only FS/APFS |
| 11 | Console storage where feasible | Partial | Generic USB mass-storage and optical media are visible as block devices; proprietary console filesystems are documented, not parsed |
| 12 | Information about needed extra storage for recovery | Done | `carve::estimate_required` = payload + 5% + 1 MiB; shown before extraction |
| 13 | Check possible recovery by filetype | Done | `carve::survey` per-type table; JPEG/PNG/PDF/ZIP/GIF |
| 14 | Written in Rust | Done | Workspace is 100% Rust; external fsck/SMART tools are invoked as subprocesses |
| 15 | Linux | Done | First-class target |
| 16 | Windows | Partial (scaffold) | `device.rs` maps `Win32_DiskDrive` JSON and joined `Get-Partition`/`Get-Volume` data to disks and lettered partitions with mount points; `smart.rs` uses `smartctl.exe`; `fs.rs` plans `chkdsk` read-only/repair behind the same gates. Parsers and plans are unit-tested; the Windows commands and raw reads are untested, and elevation uses a cached PowerShell probe whose output parser is tested but whose Windows execution is not. See `platforms.md` |
| 17 | Apple macOS | Partial (scaffold) | `device.rs` parses `diskutil list` and `diskutil info -plist` into whole disks and partitions with volume name, filesystem and mount point; `smart.rs` normalizes `/dev/rdiskN` to `/dev/diskN`; `fs.rs` plans `fsck_hfs`/`fsck_msdos`/`fsck_exfat` with `-n`/`-y`. Parsers and plans are unit-tested; the macOS commands are untested. APFS stays guidance-only. See `platforms.md` and `platform-checks.md` |
| 18 | Extra Windows 95 version | Not feasible | Modern Rust requires ≥ Win10-class APIs; fallback documented in `windows95.md` |
| 19 | Extra macOS Catalina 10.15 version | Roadmap | Needs an older toolchain/`eframe` pin and notarisation; see `catalina.md` |
| 20 | CLI version for recovery mode | Done | `sectorscope-cli recover … [--extract]` |
| 21 | Documentation under `project-root`, starting with Linux | Done (location moved) | This `docs/` tree; project at `sectorscope` with a move command in the README |
| 22 | Recover media attached to another PC on the same network | Yes, with caveats | Read-only NBD over SSH or a full remote image; see `network-recovery.md` |
| 23 | Inspect raw bytes as hex and ASCII | Done | `core/hex.rs`; **Hex / ASCII** GUI tab; `sectorscope-cli hex`; ASCII finder for literal text or printable runs, with jump-to-offset |
| 24 | Distinguish hardware damage from software/filesystem damage | Done | `core/triage.rs`; **Triage** tab; `sectorscope-cli triage`; see `triage.md` |
| 25 | Health/counter trend over time, not one snapshot | Done | `core/history.rs`; `sectorscope-cli history`; growth warnings in triage |
| 26 | Progress bar with percentage **and** expected time to finish | Done | `core/progress.rs` (EWMA rate, ETA, stages, stalled detection); CLI bar + `--json-progress`; GUI progress strip |
| 27 | State the space needed before exporting/recovering | Done | `core/space.rs` line-by-line estimate, 5% margin, shortfall, FAT32 4 GiB blocker. `image` and `salvage` both enforce an exact preflight with exit 3 before writing |
| 28 | Work from an image, not the failing drive | Done | `core/image.rs`; `sectorscope-cli image`; crash-safe map, resume, fast skip, rate limit; see `image.md` |
| 29 | Export the directory structure for reading before fixing | Done (FAT/exFAT/ext/NTFS/HFS+) | `salvage::plan` dispatches to `core/fat.rs`, `core/ext4.rs`, `core/ntfs.rs` or `core/hfs.rs`; shared plan/export/verify; `live/`, `deleted/`, `lost+found/`; tree + manifest JSON; see `fat-salvage.md` |
| 30 | Fix using the exported data, never the damaged volume | Done (FAT/exFAT re-link) | `core/relink.rs` builds the in-place fix from the verified plan/manifest, never by re-scanning for names |
| 31 | Recover deleted and orphaned FAT entries | Done | Deleted `0xE5` entries, VFAT LFN, fragmented chains, lost chains, overwritten/partial states |
| 32 | Crash-safe, resumable export | Done | Per-file `.part` + `fsync` + rename, CRC32 read-back, atomic manifest checkpoints, verified-file skip |
| 33 | Find text/strings in raw bytes | Done | `hex::find` bounded literal or printable-run search; CLI `hex --find`/`--strings`; GUI finder with jump-to-offset |
| 34 | Partition-table forensics | Done | `core/partition.rs` MBR + extended EBR chain + GPT primary/backup, CRC32, GUID labels, gaps/overlaps/hidden flags; CLI `partitions`; GUI **Forensics** tab; see `forensics.md` |
| 35 | Map bad sectors to affected filenames | Done (FAT/exFAT/ext4/NTFS/HFS+) | `core/impact.rs` joins scan/image-map ranges with salvage-plan cluster runs, per-file hit offsets and `intact`/`slow`/`damaged`/`destroyed`; CLI `impact`; GUI **Forensics** tab |
| 36 | Verify an export after writing it | Done | `fat::verify_export` re-hashes destination files against the manifest; CLI `verify`; GUI **Re-verify export**; see `evidence.md` |
| 37 | Keep the evidence trail together | Done | `core/evidence.rs` copies reports through `.part`+`fsync`+rename into a folder with CRC32 index and README; CLI `evidence`; GUI **Evidence bundle** |
| 38 | Visual contact sheet of recovered images | Done | GUI **Recovery → Contact sheet** decodes JPEG/PNG/GIF copies into bounded thumbnails (`image` crate) |
| 39 | exFAT directory salvage | Done | `core/fat.rs` parses exFAT boot geometry, entry sets, UTF-16 names, `NoFatChain` and FAT-chained files, deleted entries and the allocation bitmap; same plan/export/verify/impact pipeline |
| 40 | ext2/3/4 directory salvage | Done (live + orphan preview) | `core/ext4.rs` reads the superblock, group descriptors and inode table, converts extent trees and legacy block maps to block runs, preserves sparse holes and unwritten extents, and previews unlinked inodes with block-bitmap states; `core/salvage.rs` detects the format; same export/verify/impact pipeline |
| 41 | NTFS preview and export | Done (preview) | `core/ntfs.rs` parses the boot sector, MFT fixups, `$DATA` runlists and `$INDEX_ROOT`/`$INDEX_ALLOCATION` directories; deleted records are previewed from the MFT with `$Bitmap`-based states; resident and encrypted streams are reported, not guessed |
| 42 | Re-link in place (FAT/exFAT) + undo | Done | `core/relink.rs`: dry-run plan from the verified manifest, undo journal of every touched sector, root entry + FAT chain (FAT) or entry set + allocation bitmap/FAT links (exFAT), behind unmounted/root/backup/exact-`REPAIR` gates; `sectorscope-cli relink`/`undo`; GUI **Re-link in place** card; see `relink.md` |
| 43 | Flash-media health (USB/SD wear and age) | Done (best effort) | `core/flash.rs` reads SD CID identity/manufacture date, SD CSD capacity/speed class, eMMC `life_time`/`pre_eol_info`, USB bridge vendor/product/link speed, capacity and SMART wear counters when available; CLI `flash`; GUI **Health** tab; missing telemetry is reported as a limitation |
| 44 | HFS+ preview and export | Done (preview) | `core/hfs.rs` parses the volume header, catalog B-tree (UTF-16 names, folder paths), extent overflow B-tree and allocation bitmap; live files export through the shared pipeline, stale-node deleted records preview with bitmap-based states; data forks only, never written |

## Notes on the honest gaps

- **Calendar age vs usage age.** SMART reports power-on hours, not a
  manufacture date. SectorScope reports *usage age* precisely and labels
  *calendar age* as unknown rather than inventing a number.
- **"All filesystems"** is not a real guarantee anywhere: some filesystems
  deliberately have no safe fsck (APFS, ZFS, proprietary console stores). The
  app detects those and explains the correct tool instead of guessing.
- **Recovery is contiguous carving.** It finds files whose bytes are still
  adjacent on disk. Fragmented or partially overwritten files may be truncated;
  this is a property of the method, not a bug.
