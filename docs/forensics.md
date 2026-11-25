# Forensics: partition tables and file impact

Two read-only reports answer the questions that come before any repair:

1. **What does the partition table claim, and is it internally consistent?**
2. **Which named files own the bytes that failed to read?**

Both work on a device or an image file. Neither writes to the source, and
neither changes a table or a filesystem.

## Partition-table forensics

```sh
sectorscope-cli partitions /dev/sdb
sectorscope-cli partitions disk.img --json --report partitions.json
```

The GUI equivalent is the **Forensics** tab → *Inspect partition table*.

The reader accepts the target's logical sector size (512 or 4096) and reports:

| Area | What is checked |
| --- | --- |
| MBR | `0x55AA` signature, disk signature, boot flag, all four primary slots |
| Extended chain | EBR signature, logical partitions, absolute offsets, loop/overflow guards |
| Protective MBR | `0xEE` slot indicating a GPT disk |
| GPT primary | `EFI PART` signature, header size, header CRC32, my-LBA/alternate-LBA, usable range |
| GPT backup | same checks on the last LBA, and whether the primary was unusable |
| GPT entries | entry size, array bounds, entries CRC32, type GUID, unique GUID, UTF-16 name |
| Layout | partitions past the end of the target, overlaps, and gaps ≥ 1 MiB |

Known GUIDs are given names (EFI System, Microsoft basic data, Linux filesystem
/ swap / LVM / RAID, Apple HFS+/APFS/RAID, ChromeOS, BIOS boot, and so on).
Unknown GUIDs are shown verbatim rather than guessed.

Every entry carries flags such as `primary`, `logical`, `extended`, `hidden`,
`protective`, `gpt`, `from backup table`, `missing unique GUID` and `invalid LBA
range`. Warnings explain a failed CRC, a missing signature, or a partition that
runs past the end of the media.

Example:

```
Partition table: GPT (512 B logical sector)
  MBR:         signature ok, protective yes, 0 logical partition(s)
  GPT:         primary ok, backup ok, entries 128/128 (128 B each)
  Header CRC:  ok  entries CRC: ok
  Disk GUID:   99999999-8888-7777-6666-555555555555

SLOT        TYPE                          START    SECTORS       SIZE  NAME/FLAGS
GPT 1       EFI System                     2048       2048    1.05 MB  EFI [gpt]
GPT 2       Linux filesystem               4096       4096    2.10 MB  data [gpt]
warning: primary GPT header is invalid; the backup header was used
```

The report is a description, not a recommendation. A damaged table is evidence;
the fixer's export-first workflow means the table is not rewritten on the failing
drive while data is still being recovered from it.

## Bad-sector → file impact

A surface scan says *where* the media failed. A FAT salvage plan says *which
clusters* each file owns. `impact` joins the two:

```sh
# after a scan and a plan
sectorscope-cli impact /dev/sdb1 \
    --scan scan.json \
    --salvage-plan salvage-plan.json

# image-first: use the map written next to the image
sectorscope-cli impact disk.img --image-map disk.img.map.json

# both evidence sources; slow ranges too, and list untouched files as well
sectorscope-cli impact /dev/sdb1 --scan scan.json --image-map disk.img.map.json \
    --no-slow --intact --report impact.json
```

If neither `--scan` nor `--image-map` is supplied there is nothing to map, so the
command refuses. If no `--salvage-plan` is supplied, a FAT plan is built
read-only from the target first; other filesystems need a saved plan or the
image-first route.

The GUI equivalent is the **Forensics** tab → *Map damage to files*. It uses the
last in-memory scan automatically, falls back to `<target>.map.json`, and reuses
the plan from the FAT salvage tab when one exists.

### Output

| Column | Meaning |
| --- | --- |
| `STATE` | `intact`, `slow`, `damaged` (some bad bytes) or `destroyed` (all data bytes bad) |
| `KIND` | `live`, `deleted` or `lost` (orphaned chain) |
| `BAD` | bytes of this file that fall inside an unreadable range |
| `SLOW` | bytes inside a slow-but-readable range |
| `SIZE` | declared size from the directory entry |
| `PATH` | the path recorded in the salvage plan |

Each file also carries the exact intersections (`offset`, `length`, `overlap`,
`file_offset`, `kind`) in the JSON report, so a reader can jump straight to the
damaged byte in the **Hex / ASCII** tab.

`unassigned_bad_bytes` counts bad bytes that no file owns — metadata, free
space, or clusters outside every recovered chain. A large unassigned figure next
to a clean file list usually points at filesystem metadata damage rather than
lost user data.

Exit code `1` means at least one file is affected. Exit code `0` means the bad
ranges touched no known file (but they are still real media damage).

### Limits, stated plainly

- The plan and the scan/map must describe the **same source offsets**. The CLI
  warns if their target paths differ; image-first workflows satisfy this by
  construction because the image preserves offsets.
- Mapping is per cluster. A bad range inside one cluster is charged to every
  file that owns that cluster; FAT normally has one owner, but a duplicated
  chain is reported rather than hidden.
- Only filesystems with a parser can be mapped. FAT12/16/32 is the first; the
  same join will work for exFAT and ext4 once their plan types exist.
- `slow` is advisory: those bytes are readable *now* but may fail later. The
  default includes them; `--no-slow` restricts the report to hard failures.

## Recommended order

1. `image` the failing source (offsets preserved, bad ranges zero-filled and
   recorded) — or scan it read-only if it is still healthy enough.
2. `partitions` on the image to confirm the layout you are about to trust.
3. `salvage` the filesystem to build the plan and the space preflight.
4. `impact` to learn which files the damage actually reached.
5. Export, verify, and only then consider any repair, from the export.

`docs/triage.md` explains how to combine these results with SMART data to decide
whether the problem is the media or the filesystem.
