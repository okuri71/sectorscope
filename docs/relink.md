# In-place re-link (FAT) and undo

The recommended repair is still **export first, restore to a different disk**.
`relink` is the opt-in alternative for a deleted FAT12/16/32 entry whose data
is still on the volume and whose clusters were not reused: it points a new
root-directory entry at the recovered data and rebuilds the FAT chain when the
clusters are free.

Nothing is written until the plan is shown and every gate is satisfied.

```
verify export → build plan (read-only) → journal every touched sector
      → write root entry + FAT chain → read back → undo available
```

## What it changes — and what it never touches

- **Writes:** one 32-byte root-directory entry per re-linked file, and the FAT
  sectors needed to rebuild its chain.
- **Never writes:** file data clusters, the boot sector, or any other directory.
- **Never re-scans for names.** The file list comes from the verified export
  plan and manifest. Reading the FAT and root directory to find free clusters
  and a free slot is allocation bookkeeping, not a recovery scan.
- **Root directory only.** The original nested path is not rebuilt; the file
  reappears in the root with a short 8.3 name.
- **Short names only.** Long names are truncated to 8.3 for the re-link; the
  verified export keeps the original name.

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

## Limits

- **FAT12/16/32 only today.** exFAT re-link needs allocation-bitmap edits and
  entry-set reconstruction; it is reported as unsupported rather than guessed.
- A candidate must be `ready` (full chain) or `partial` (recoverable prefix).
  A `partial` file is re-linked truncated, with a warning.
- Clusters already owned by another chain block the candidate; the tool never
  steals an allocation.
- No new clusters are allocated: the root directory must already have a free
  entry, and the file's clusters must be free or still form its intact chain.
- No LFN, no nested-path restoration, no NTFS/ext4 writes.

## Related

- [Filesystem salvage](fat-salvage.md) — the export this reads.
- [Safety model](safety.md) — read-only defaults and repair gates.
- [CLI reference](cli.md) — every command and flag.
