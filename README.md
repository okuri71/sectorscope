# SectorScope

SectorScope is a Rust disk-triage toolkit for hard drives, SSDs and removable
media. It inspects what a drive is, how old and healthy it is, reads the whole
surface without writing to it, checks and (optionally) repairs filesystems, and
estimates plus performs by-filetype data recovery.

It ships two front-ends over one shared library:

| Binary | Purpose |
| --- | --- |
| `sectorscope` | Desktop GUI (Linux first) with progress bar, pulsing block map and recovery tables. |
| `sectorscope-cli` | Scriptable CLI, including a recovery mode for headless use. |

> **Status:** Linux is the implemented platform. Windows and macOS are
> supported by the architecture and documented as roadmap items; they are not
> yet buildable end-to-end. See [Platform support](docs/platforms.md).
>
> **Location note:** the requested `project-root` directory is root-owned on this
> machine and could not be created without an interactive password. The project
> lives in `sectorscope`. To move it to `project-root`:
>
> ```sh
> sudo mkdir -p project-root
> sudo mv sectorscope sectorscope
> sudo chown -R "$USER":"$USER" sectorscope
> ```

## What it does

- **Full device inventory** – every disk/partition/optical device via
  `lsblk --json`, with a sysfs fallback: model, vendor, serial, firmware,
  transport, size, logical/physical sector size, removable flag, partition
  table, labels, UUIDs, mountpoints.
- **Health and age** – SMART via `smartctl -a -j`: overall status, power-on
  hours (usage age), power cycles, temperature, reallocated/pending/
  uncorrectable sectors, CRC errors, NVMe wear and bytes written. A
  conservative, explainable A–F-style grade (`GOOD → AGING → WARNING →
  CRITICAL`) with a health score and reasons. A background sweep shows the
  state of **every** physical HDD/SSD/removable drive at once in the **Health**
  tab, as badges in the target list, and via `sectorscope-cli health`. Flash
  media also gets SD CID identity, manufacture date and any bridge-passed wear
  counters via `sectorscope-cli flash`.
- **Image-first acquisition** – copy a failing drive to a full-length image on
  another disk, once. Unreadable sectors are zero-filled and mapped, the map is
  crash-safe and resumable, known-bad ranges from a scan are skipped without
  re-probing, and throughput can be capped to keep a weak drive alive.
- **Damage triage** – separate failing media from a failing cable and a
  failing filesystem by combining SMART, raw-error and read-only fsck evidence,
  with an explicit confidence and the reasons behind the verdict. Recorded
  health trends expose counters that are *growing*, not just high.
- **Export space preflight** – before any salvage, report the exact destination
  space needed in a line-by-line breakdown, with the shortfall and hard
  blockers (for example the FAT32 4 GiB file limit).
- **Read-only surface scan** – sequential reads with `O_DIRECT` when available,
  recursively splits a failed read down to a single logical sector, records bad
  and slow ranges, writes resumable JSON reports.
- **Hex / ASCII reader** – inspect any byte offset of a disk or image in the
  GUI **Hex / ASCII** tab or with `sectorscope-cli hex`, with adjustable bytes
  per line, ASCII gutter, page navigation and colour-coded printable, control
  and high-bit bytes. An **ASCII finder** searches a bounded span for literal
  text (case-insensitive optional) or extracts printable string runs, lists
  each hit with its offset, and jumps straight to it in the dump.
- **Progress + block map** – a shared stage-aware progress model drives a GUI
  progress bar and a CLI bar with percentage, throughput, ETA and elapsed time;
  `--json-progress` emits NDJSON. The GUI adds a whole-device grid of coloured
  tiles, with the tile currently being read pulsing white/blue.
- **Filesystem check/repair** – plans and runs `e2fsck`, `fsck.fat`,
  `fsck.exfat`, `ntfsfix`, `xfs_repair`, `btrfs check`, `fsck.f2fs`,
  `fsck.minix`, `fsck.hfsplus` — read-only first, repair only behind explicit
  gates. Encrypted, RAID, LVM and ZFS targets get safe guidance instead of
  dangerous automation.
- **Export-first filesystem salvage** – plan a FAT12/16/32, exFAT or ext2/3/4 filesystem read-only, list recoverable files with a ready/partial/overwritten state, state the exact export space needed, then write a verified tree into `live/`, `deleted/` and `lost+found/` with a CRC32-checked, crash-safe, resumable manifest. exFAT handles `NoFatChain` contiguous files, FAT-chained fragments, UTF-16 names and bitmap-based orphan detection; ext4 handles inode trees, extent maps, sparse holes and opt-in unlinked-inode preview; NTFS reads MFT records, runlists and directory indexes, with an opt-in deleted-record preview; HFS+ reads the catalog and extent-overflow B-trees and previews deleted files from stale catalog nodes with the allocation bitmap. The GUI **Filesystem salvage** tab and `sectorscope-cli salvage` share the engine.
- **In-place re-link (opt-in, FAT/exFAT)** – after a verified export, put a deleted entry back into the root directory: FAT rebuilds its chain; exFAT writes a checksummed `0x85/0xC0/0xC1` entry set and allocation-bitmap bits (FAT links only when fragmented). File data is never touched. Every changed sector is journaled before the first write; `undo` restores the before-images byte for byte. Gated by unmounted + root + backup acknowledgement + exact `REPAIR <device>`; the GUI card uses the same gates.
- **Partition-table forensics** – read the MBR, extended EBR chain and GPT primary/backup headers, validate CRC32s, name known partition types, flag hidden/protective slots, and report gaps, overlaps and out-of-range partitions without editing anything.
- **Bad-sector → filename impact** – join a scan or image map with a salvage plan to name every file that owns damaged bytes, with per-file overlap offsets, `intact`/`slow`/`damaged`/`destroyed` states and an unassigned-byte count for metadata-only damage.
- **Verification and evidence bundles** – re-hash an exported tree against its manifest (`verify`), then collect scan, map, partition, impact, salvage, verification and SMART reports into one folder with a CRC32 index and README (`evidence`). Recovered images can be previewed as a bounded contact sheet.
- **Recovery by filetype** – read-only signature survey for JPEG, PNG, PDF,
  ZIP/OOXML and GIF, with per-type counts, complete/unclosed sizes, and an
  estimate of destination space (payload + 5% + 1 MiB). Extraction writes only
  to a separate destination.
- **Safety by construction** – raw sources are opened read-only; recovery
  refuses to write to the source disk; repair requires an unmounted target,
  root, a backup acknowledgement and the exact string `REPAIR <device>`.

## Quick start (Linux)

Prerequisites (Debian/Kali names):

```sh
sudo apt install build-essential pkg-config libx11-dev libgl1-mesa-dev \
    smartmontools util-linux dosfstools exfatprogs e2fsprogs ntfs-3g \
    xfsprogs btrfs-progs f2fs-tools hfsprogs
```

Build and test:

```sh
cd sectorscope
cargo build --release
cargo test -p sectorscope-core
cargo run -q -p sectorscope-cli -- selftest
```

Run the GUI (raw devices need root):

```sh
sudo ./target/release/sectorscope
# or, for an unprivileged demo on an image file:
WINIT_UNIX_BACKEND=x11 ./target/release/sectorscope
```

Run the CLI:

```sh
sudo ./target/release/sectorscope-cli devices
sudo ./target/release/sectorscope-cli health
sudo ./target/release/sectorscope-cli info /dev/sdb
sudo ./target/release/sectorscope-cli hex /dev/sdb --offset 0 --length 512
sudo ./target/release/sectorscope-cli scan /dev/sdb --report scan.json
sudo ./target/release/sectorscope-cli recover /dev/sdb --dest ~/recovered --types jpeg,png,pdf
sudo ./target/release/sectorscope-cli salvage /dev/sdb1 --dest ~/salvage --export
```

Read-only operations work on image files without root, which is how the
self-test and CI-style checks run.

## Documentation

Start at [docs/README.md](docs/README.md):

- [Requirements → implementation map](docs/requirements.md)
- [Architecture](docs/architecture.md)
- [Safety model](docs/safety.md)
- [CLI reference](docs/cli.md)
- [Recovery: types, estimates, limits](docs/recovery.md)
- [Filesystem salvage: export first](docs/fat-salvage.md)
- [In-place re-link and undo](docs/relink.md)
- [Health, age and flash media](docs/health.md)
- [Flash telemetry: SD/eMMC registers and USB bridges](docs/flash-telemetry.md)
- [Forensics: partitions and file impact](docs/forensics.md)
- [Verification, evidence and contact sheets](docs/evidence.md)
- [Platform support matrix](docs/platforms.md)
- [Platform check/repair plans](docs/platform-checks.md)
- [Linux build and packaging](docs/linux-build.md)
- [Recovering media on another PC over the network](docs/network-recovery.md)
- [macOS Catalina 10.15 notes](docs/catalina.md)
- [Windows 95 notes and fallback](docs/windows95.md)
- [Testing](docs/testing.md)
- [Roadmap](docs/roadmap.md)

## Short answer: media on another PC on the same network

**Yes, for raw recovery — if the remote machine exposes the block device
read-only over the network.** Mounting a share over SMB/NFS is *not* enough:
those protocols expose files, not unallocated sectors, so deleted data is
invisible. Use read-only NBD over SSH (see
[docs/network-recovery.md](docs/network-recovery.md)) or image the drive on the
remote machine and copy the image bit-for-bit. A native authenticated agent is
on the roadmap.

## Authors

- **Freebuff** — author: implementation, tests and documentation.
- **okuri71** — ideator: the project concept and requirements.

## Licence

MIT OR Apache-2.0. See [LICENSE.md](LICENSE.md).
