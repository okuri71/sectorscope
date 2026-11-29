# In-place re-link (FAT/exFAT) and undo

The recommended repair is still **export first, restore to a different disk**.
`relink` is the opt-in alternative for a deleted FAT12/16/32 or exFAT entry
whose data is still on the volume and whose clusters were not reused: it points
a new root-directory entry at the recovered data and rebuilds the allocation
metadata when the clusters are free.

Nothing is written until the plan is shown and every gate is satisfied.

```
verify export → build plan (read-only) → journal every touched sector
      → write root entry (+ allocation metadata) → read back → undo available
```

## What it changes — and what it never touches

- **FAT writes:** one 32-byte root-directory entry per re-linked file, and the
  FAT sectors needed to rebuild its chain.
- **exFAT writes:** the allocation-bitmap sectors for every cluster the file
  uses, a `0x85`/`0xC0`/`0xC1` entry set in the root directory, and FAT links
  only when the recovered runs are not contiguous (`NoFatChain` is set for a
  contiguous file). The set checksum and the UTF-16 name hash from the volume's
  up-case table are written as exFAT requires.
- **Never writes:** file data clusters, the boot sector, or any other directory.
- **Never re-scans for names.** The file list comes from the verified export
  plan and manifest. Reading the FAT, root directory and allocation bitmap to
  find free clusters and a free slot is allocation bookkeeping, not a recovery
  scan.
- **Root directory only.** The original nested path is not rebuilt; the file
  reappears in the root.
- **Names:** FAT uses an 8.3 short name (the original long name stays in the
  export). exFAT keeps the full UTF-16 name, with `~1` suffixes on collisions.

## Gates

`--apply` is refused unless all of these hold:

| Gate | Meaning |
| --- | --- |
| export verifies | `sectorscope-cli verify` is healthy; the manifest is the source of truth |
| unmounted | no mount of the target or its parent disk is active |
| root (block devices) | image files can be rehearsed without root |
| `--i-have-a-backup` | explicit acknowledgement that another copy exists |
| `--confirm "REPAIR <device>"` | exact confirmation string |

A dry run is the default and performs no writes.

## CLI

```sh
# 1. export and verify first
sectorscope-cli salvage /dev/sdb1 --dest /mnt/backup/sdb1 --export
sectorscope-cli verify /mnt/backup/sdb1/sectorscope-fat-manifest.json

# 2. rehearse: prints names, sizes, clusters, slots and byte writes
sectorscope-cli relink /dev/sdb1 \
    --manifest /mnt/backup/sdb1/sectorscope-fat-manifest.json

# 3. apply behind every gate (unmount first)
sectorscope-cli relink /dev/sdb1 \
    --manifest /mnt/backup/sdb1/sectorscope-fat-manifest.json \
    --apply --i-have-a-backup --confirm "REPAIR /dev/sdb1"

# 4. if the result is wrong, restore the before-images
sectorscope-cli undo /dev/sdb1 \
    --journal /mnt/backup/sdb1/sectorscope-relink-journal.json
```

`--journal FILE` writes the undo journal somewhere other than next to the
manifest. `--json` prints the plan or the apply report as JSON.

Exit codes: `0` planned/applied, `1` nothing to re-link, `2` runtime error,
and the safety-gate refusal is reported as an error.

## The undo journal

Before the first write, every sector the plan will touch is copied into
`sectorscope-relink-journal.json`:

```json
{
  "target": { "path": "/dev/sdb1", "...": "..." },
  "device_size": 32000000000,
  "entries": [
    { "offset": 1048576, "length": 512, "crc32": 123456, "original_hex": "..." }
  ]
}
```

The journal is written through `.part` + `fsync` + atomic rename. `undo`
verifies each payload's CRC32 and refuses to write a damaged entry. It does
not delete the journal; keep it until the restored files have been checked.

## GUI

The **Filesystem salvage** tab shows a **Re-link in place (dangerous)** card
once an export verifies.

1. **Preview re-link (read-only)** builds the plan and lists every file, write
   count, journal path, warnings and blockers. The source is untouched.
2. Tick **I have a separate backup of this device** and type the exact
   `REPAIR <device>` string. The red **Re-link in place** button stays disabled
   until both match and the plan has no blockers.
3. **Undo last re-link** restores the journaled sectors; it is enabled only
   when the journal exists and the target is still the same size.

The CLI applies the same gates; the GUI never weakens them.

## Limits

- **Supported formats:** FAT12/16/32 and exFAT. NTFS and ext2/3/4 re-link are
  not implemented and are reported as unsupported rather than guessed.
- A candidate must be `ready` (full chain) or `partial` (recoverable prefix).
  A `partial` file is re-linked truncated, with a warning.
- Clusters already owned by another chain block the candidate; the tool never
  steals an allocation. For exFAT, a cluster still marked in the bitmap is
  accepted only when the entry is `ready` (no live file claims it); a `partial`
  entry needs genuinely free clusters.
- No new clusters are allocated: the root directory must already have a free
  entry set, and the file's clusters must be free or still form its intact
  chain. A fragmented exFAT bitmap is refused.
- FAT: no LFN, no nested-path restoration. exFAT: no nested-path restoration.
- No NTFS/ext4 writes.

## Related

- [Filesystem salvage](fat-salvage.md) — the export this reads.
- [Safety model](safety.md) — read-only defaults and repair gates.
- [CLI reference](cli.md) — every command and flag.
