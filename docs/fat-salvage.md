# Filesystem salvage: export first, then repair

SectorScope's filesystem fixer never edits the damaged volume first. It reads
the filesystem once, **exports** every recoverable file and all the metadata it
can trust into a normal directory on another disk, **verifies** that export,
and only then works from the verified copy. The source stays read-only
throughout, so a failed repair can never destroy the evidence needed for the
next attempt.

```
plan → space preflight → export → verify → (later) fix from the export
```

This page describes the implemented readers: FAT12, FAT16, FAT32, exFAT,
ext2/3/4, NTFS and HFS+. APFS is out of scope for rebuilds.

## Why export first

- **The original is never the workspace.** Carving, directory reconstruction
  and file browsing all read from the export, not from the failing drive.
- **Nothing is lost to a bad repair.** The export is a normal directory of
  normal files; you can copy it, checksum it or throw the target away.
- **The space cost is stated up front.** Before writing anything, the tool
  prints exactly how many bytes it needs and refuses to start if they do not
  fit.
- **Resumable.** Each file is recorded in a manifest. An interrupted export
  resumes from the last verified file instead of starting over.

## Supported filesystems

| Filesystem | Status | Notes |
| --- | --- | --- |
| FAT12 | Done | Floppy/legacy media, small volumes |
| FAT16 | Done | Small cards, DOS-era volumes |
| FAT32 | Done | Large cards, USB sticks; 4 GiB per-file limit |
| exFAT | Done | Entry sets, `NoFatChain` contiguous files, FAT-chained files, allocation bitmap, deleted entries |
| ext2/3/4 | Done | Inode tree, extents, sparse holes, legacy block maps; opt-in unlinked-inode preview |
| NTFS | Done (preview) | MFT records, runlists, directory indexes, deleted-record preview; resident files skipped |
| HFS+ | Done (preview) | Volume header, catalog B-tree, extent overflow, allocation bitmap; live files, stale-node deleted preview; data forks only |
| APFS | Out of scope | No rebuild; export guidance only |

If the boot sector matches none of those filesystems, the command stops with a
clear message and suggests imaging the source and using a
filesystem-specific tool.

### exFAT specifics

exFAT stores each file as a set of 32-byte entries: a primary `0x85` entry, a
`0xC0` stream extension and one or more `0xC1` name entries. Clearing the
in-use bit (`0x80`) marks the set deleted, so the stream extension and the
UTF-16 name survive. The reader also handles:

- `NoFatChain` files, whose clusters are contiguous and whose FAT entries are
  not meaningful — the run is derived from the stream length instead;
- fragmented files that do use a 32-bit FAT chain;
- the allocation bitmap (`0x81`) for orphan detection, because a contiguous
  file has no usable FAT chain;
- the volume label (`0x83`) and the upcase-table/bitmap system entries, which
  are claimed before deleted files are evaluated.

### ext2/3/4 specifics

ext4 is inode-based. The planner walks the inode tree from inode 2, converts
each file's extent tree into ordered block runs, and hands them to the same
export writer as the FAT reader. It also handles:

- **legacy block maps** — ext2/ext3 files (and ext4 files without the extent
  flag) use direct, single, double and triple indirect pointers instead;
- **sparse holes** — a gap between extents is exported as zeros, so a sparse
  file keeps its declared size without reading the source;
- **unwritten extents** — allocated but never-written ranges are exported as
  zeros rather than stale media content;
- **64-bit block numbers** — the high half of the block count, group
  descriptor and extent start fields is read when the `64bit` feature is set;
- **ext2 vs ext3 vs ext4 naming** — derived from the journal, extent, 64-bit
  and `meta_bg` feature flags, and shown in the plan.

**Unlinked-inode preview** is opt-in (`--orphan-inodes`, or the GUI checkbox).
It walks the whole inode table for regular inodes that no live directory entry
references and that have lost their links or carry a delete time. Because the
directory entry is gone, each candidate is named `inode_<n>.bin` and exported
under `deleted/`. The block bitmap decides how much trust to place in it:

- every block still free → `ready`;
- some blocks reallocated since deletion → `partial`, with a warning giving the
  reused block count;
- every block reallocated → `overwritten`, so the file is not exported by
  default.

This is a preview, not a guaranteed recovery: ext4 may zero the inode on delete,
and blocks may be reused at any time. It is off by default because the scan is
linear in the inode count. Inline-data files are reported but not exported, and
a volume with the encrypt feature warns that encrypted names stay unreadable.
Symlinks and device/fifo/socket inodes are counted and skipped.

### NTFS specifics

NTFS is record-based. The reader finds the MFT from the boot sector, applies
the update-sequence fixup to every `FILE` record, decodes the non-resident
`$DATA` runlist (length/offset nibble pairs, with a zero offset meaning a
sparse VCN gap), and walks directories through `$INDEX_ROOT` and
`$INDEX_ALLOCATION` (`$I30`) entries. Large directories are read from their
`INDX` blocks, fixups included.

Deleted NTFS files lose their directory index entry, so the opt-in preview
scans MFT records below the live tree instead. Each candidate keeps the name
from its `$FILE_NAME` attribute, but the parent path is unknown, so it lands
directly under `deleted/`. `$Bitmap` classifies each data run:

- every cluster still free → `ready`;
- some clusters reallocated → `partial`, with the reused count in a warning;
- every cluster reallocated → `overwritten`, so it is not exported by default.

Honest limits: files whose data is **resident** in the MFT record are listed as
skipped, not guessed; **encrypted** streams are skipped; **compressed** streams
are exported as their raw compressed bytes and marked `partial`; and an
`$ATTRIBUTE_LIST` is reported because extra extents in other MFT records are
not followed yet.

### HFS+ specifics

HFS+ is B-tree based. The reader starts at the volume header (offset 1024),
checks the `H+`/`HX` signature, and follows the catalog fork. Catalog keys are
`(parentID, name)` with UTF-16 names, so the folder tree is rebuilt from the
parent chain rather than from a recursive directory walk. Each record's
80-byte fork descriptor holds up to eight extents; when those do not cover the
declared length, the **extent overflow** B-tree continues the fork keyed by the
logical block where the next extent starts. That path is exercised by the
synthetic test image, whose catalog fork deliberately starts with one inline
extent and continues in the overflow file.

Deleted HFS+ files lose their catalog record, so the preview scans catalog
nodes that are no longer part of the live leaf chain and keeps file records
whose CNID is not live. Those records are stale copies, which is why the
parent path is reported as unknown and the file lands under `deleted/`. The
allocation bitmap then decides how much survives:

- every block still free → `ready`;
- some blocks reallocated → `partial`, stopping before the reused block;
- every block reallocated → `overwritten`, so it is not exported by default.

The deleted scan is bounded: only the first 16,384 catalog nodes are read by
default, with a warning when the volume has more. Data forks are exported;
a non-empty resource fork is reported in the entry warning and left alone.
HFS+ is never written to, and a journaled volume is noted because the journal
is not replayed.

## What the plan contains

`plan` (CLI without `--export`, or the GUI **Build plan** button) walks the
boot sector, every FAT copy and the directory tree, and produces:

- **Geometry** – sectors per cluster, cluster size, cluster count, FAT kind,
  volume label, OEM name, serial, boot signature.
- **Entries** – every directory record, with:
  - its path and (for deleted records) whether the short name was
    reconstructed from the 11-byte on-disk name;
  - `live`, `deleted` or `lost chain` kind;
  - `ready`, `partial`, `overwritten` or `empty` state;
  - declared size, recoverable size, cluster runs and whether the file is
    contiguous.
- **Totals** – file counts by kind, bytes by kind, counts per state and the
  total recoverable bytes.
- **Space estimate** – the exact destination requirement (see below).
- **Warnings** – mismatched FAT copies, impossible cluster values, directory
  loops, entries that point outside the data region and similar damage.

### Live, deleted and lost

| Kind | Meaning |
| --- | --- |
| `live` | Referenced by a live directory entry whose cluster chain is valid |
| `deleted` | Directory entry marked `0xE5`; the first name byte is gone |
| `lost chain` | Allocated clusters not owned by any directory entry |

A deleted entry is `ready` when its whole cluster chain is still free and its
size is known. If a live file has reused any of its clusters it becomes
`overwritten` (nothing to recover) and is skipped unless
`--include-overwritten` asks for a zero-byte placeholder that records the name
and size. If only part of the chain is free it is `partial`, and the export
writes the recoverable prefix.

Small files (under one cluster) are recovered from their cluster while it
remains unallocated; SectorScope reports the exact recoverable length rather
than guessing past it.

## Space preflight

Before export, the plan prints a line-by-line requirement. The check is a hard
gate: if the destination is short, the command exits with code **3** and
writes nothing.

```
Space preflight
  Needed:      2.18 MB  (+ 1.05 MB safety margin)
  Available:   6.11 GB
    payload                  12.29 KB  (3 file(s), rounded to 4096-byte units)
    manifest and reports      1.05 MB  (4 node(s))
    metadata snapshot        67.58 KB
    safety margin (5%)        1.05 MB
  note: 6.11 GB would remain free afterwards.
```

| Line | What it covers |
| --- | --- |
| payload | File data, rounded up to filesystem allocation units |
| manifest and reports | Per-file manifest, tree JSON and the report |
| metadata snapshot | Directory and boot-sector metadata kept with the export |
| safety margin | 5% headroom for partially written files and retries |

The estimate uses the recoverable byte count, not the declared size, so
overwritten and truncated entries do not inflate the requirement.

## Output layout

The destination is split by provenance so nothing is ambiguous:

```
<dest>/
  live/                 files reachable from a live directory entry
  deleted/              files reachable only from a deleted entry
  lost+found/           orphaned allocations as lost_<cluster>.bin
  sectorscope-fat-tree.json
  sectorscope-fat-manifest.json
```

- Paths are preserved under `live/` and `deleted/`, including subdirectories.
- A deleted short name loses its first byte. SectorScope writes `_ELETED.BIN`
  rather than inventing a character, and the manifest records that the name was
  reconstructed.
- `lost+found/lost_<cluster>.bin` holds a chain that is allocated but
  unreferenced. It has no name to recover, so the start cluster is the label.

### The tree file

`sectorscope-fat-tree.json` is the readable structure: filesystem geometry,
the full entry list with paths, kinds, states, sizes, cluster runs and any
warnings. This is the file a person inspects to decide what matters.

### The manifest

`sectorscope-fat-manifest.json` is the crash-safe progress record. For each
file it stores the id, path, export path, declared and written size, CRC32,
verification result, skip flag and any error, plus the run totals. It is
written atomically (`fsync` + rename) after every file, so an interrupted run
leaves a valid manifest behind.

## Export, verify, resume

`export` reuses the verified plan, never re-scans the damaged volume, and:

1. creates parent directories under `live/`, `deleted/` or `lost+found/`;
2. writes each file through a `.part` temporary, then `fsync`s and renames it
   into place;
3. records the CRC32 of what it wrote;
4. reads the finished file back and compares the CRC32 when verification is on;
5. checkpoints the manifest atomically.

On the next run with `--no-resume` absent, files already present and verified
are skipped, so an interrupted multi-hour export continues where it stopped.
A completed, fully verified export is a no-op.

Verification can be disabled with `--no-verify` for speed, but the manifest
then records `verified: null` rather than claiming success.

## CLI

```sh
# Plan only — prints geometry, entries and the space requirement.
sectorscope-cli salvage /dev/sdb1 --dest /mnt/backup/sdb1-salvage

# Export after a successful preflight.
sectorscope-cli salvage /dev/sdb1 --dest /mnt/backup/sdb1-salvage --export

# Work from an image, include orphaned chains, save the plan JSON.
sectorscope-cli salvage disk.img --dest /mnt/backup/salvage --export \
    --lost-chains --plan /mnt/backup/salvage-plan.json

# Machine-readable plan or report.
sectorscope-cli salvage disk.img --dest /mnt/backup/salvage --json
```

| Flag | Effect |
| --- | --- |
| `--dest DIR` | Destination directory (required) |
| `--export` | Write after the space gate passes; without it, plan only |
| `--no-deleted` | Exclude deleted entries |
| `--lost-chains` | Export orphaned allocations as `lost+found` files |
| `--include-overwritten` | Write zero-byte placeholders for overwritten entries |
| `--no-verify` | Skip the read-back CRC32 check |
| `--no-resume` | Ignore an existing manifest and rewrite everything |
| `--plan FILE` | Save the plan JSON to a path |
| `--json` | Print JSON instead of the human report |

Progress is printed as a bar with stage, percentage, bytes, rate, ETA and the
current path. `--json-progress` (global) emits NDJSON snapshots.

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Plan complete, export complete, or fully verified no-op |
| 1 | Export finished but some files failed |
| 2 | Runtime error (I/O, not FAT, destination unusable) |
| 3 | Space preflight refused; nothing written |
| 130 | Cancelled |

## GUI

The **Filesystem salvage** tab mirrors the CLI and auto-detects FAT, exFAT or
ext4 from the boot region:

1. choose a destination directory;
2. toggle deleted entries, unlinked-inode/MFT-record preview, orphaned chains,
   overwritten placeholders, verification and resume;
3. **Build plan** — read-only, shows geometry, per-entry state, the space
   breakdown and a green/red fits verdict;
4. **Export now** — enabled only when the plan fits; the global progress strip
   shows the current file and file count.

## Limits

- **Fragmentation is followed** through the FAT runs, but a chain cut by
  overwritten clusters yields only its recoverable prefix.
- **Deleted names** cannot be fully reconstructed when the first byte is lost;
  the tool marks this instead of guessing.
- **FAT32 caps a single file at 4 GiB**; the plan reports this as a blocker.
- **Lost chains have no name or length**; each is exported as a raw blob from
  its start cluster to the end of its allocation run. exFAT orphan detection
  depends on a readable allocation bitmap; without one it falls back to the
  FAT chain and misses contiguous orphans.
- **ext2/3/4 orphan preview depends on what the filesystem left behind.**
  Deleted inodes without a usable extent root, inline data and encrypted names
  are reported honestly instead of guessed.
- **NTFS resident and encrypted data is not exported.** Resident streams live
  inside MFT records, encrypted streams need the key, and compressed streams
  are copied in their on-disk compressed form.

## Related

- [Image first](image.md) — make the read-only image this salvage stage reads.
- [In-place re-link](relink.md) — opt-in FAT repair from the verified export, with undo.
- [Recovery guide](recovery.md) — raw by-filetype carving for non-FAT media.
- [Safety model](safety.md) — why the source is never written.
- [CLI reference](cli.md) — full command and flag reference.
