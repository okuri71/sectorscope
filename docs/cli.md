# CLI reference

Binary: `sectorscope-cli` (workspace crate `sectorscope-cli`).

```
sectorscope-cli <COMMAND> [OPTIONS]
```

Run raw-device commands as root (`sudo`). Image files work unprivileged.

## Commands

### `devices`

List disks, partitions, optical drives and virtual block devices.

```sh
sectorscope-cli devices
sectorscope-cli devices --json
```

Columns: `NAME TYPE SIZE FS MOUNT MODEL`.

### `health [target]`

Show SMART health and usage age for every **physical** drive (one row per disk,
not per partition), or for a single target. Removable/USB media is included
when the bridge passes SMART through.

```sh
sudo sectorscope-cli health
sudo sectorscope-cli health /dev/sdb
sudo sectorscope-cli health --json
```

Columns: `NAME MEDIA GRADE SCORE USAGE TEMP SUMMARY`, followed by the reasons
for any drive at `WARNING`/`CRITICAL` and the exact error for any `UNKNOWN`
drive.

| Grade | Meaning |
| --- | --- |
| `GOOD` | No warnings |
| `AGING` | Elevated wear/usage/temperature |
| `WARNING` | Reallocated/CRC/high wear — copy data now |
| `CRITICAL` | Failed self-test or pending/uncorrectable sectors |
| `UNKNOWN` | SMART unreadable (permissions, USB bridge, optical) |

Exit code: `0` if no drive is `WARNING`/`CRITICAL`, `1` otherwise. `UNKNOWN`
does not count as attention. See [health.md](health.md).

### `flash [target]`

Report USB/SD flash identity and age without pretending it is a hard drive.
Shows transport, capacity, SD CID data (OEM, product, serial, manufacture
date), bridge/device strings, and SMART wear counters when the bridge passes
them through. Missing SMART is reported as a limitation, not a failure.

```sh
sudo sectorscope-cli flash
sudo sectorscope-cli flash /dev/sdb
sudo sectorscope-cli flash --json
```

Columns: `NAME TRANSPORT GRADE CARD AGE SUMMARY`, followed by per-device
identity, wear, age note and caveats. Exit code is `1` when any device is
`WARNING`/`CRITICAL`, `0` otherwise. See [health.md](health.md).

### `info <target>`
Show identity, geometry, SMART health/age and filesystem metadata for one
target.

```sh
sectorscope-cli info /dev/sdb
sectorscope-cli info /dev/sdb1 --json
sectorscope-cli info disk.img --no-smart
sectorscope-cli info /dev/sdb --no-metadata
```

| Flag | Effect |
| --- | --- |
| `--json` | Machine-readable output for all sections |
| `--no-smart` | Skip `smartctl` |
| `--no-metadata` | Skip `tune2fs`/`ntfsinfo` probes |

The target may be a block device (`/dev/sdb1`) or a regular file (disk image).

### `hex <target>`

Read-only hex/ASCII dump of a byte range. Useful for checking boot sectors,
partition tables, filesystem superblocks and carved-file headers.

```sh
sudo sectorscope-cli hex /dev/sdb --offset 0 --length 512
sudo sectorscope-cli hex /dev/sdb --offset 0x1b8 --length 64 --width 8
sectorscope-cli hex disk.img --offset 0x400 --length 1MiB --json
```

| Flag | Default | Effect |
| --- | --- | --- |
| `--offset`, `-o` | `0` | Start byte; decimal, `0x200` or a size suffix |
| `--length`, `-n` | `512` | Bytes to read; capped at 1 MiB |
| `--width`, `-w` | `16` | Bytes per line (1–64) |
| `--find TEXT` | off | Search for literal ASCII text instead of dumping one window |
| `--strings` | off | Search for printable ASCII runs instead of a literal |
| `--find-start OFFSET` | `--offset` | First byte to search |
| `--find-bytes SIZE` | `16MiB` | Search span; capped at 4 GiB |
| `--min-run N` | `4` | Minimum printable run length for `--strings` |
| `--ignore-case`, `-i` | off | Case-insensitive literal search |
| `--find-limit N` | `200` | Stop after N hits (`0` = up to 10,000) |
| `--json` | off | Print the full dump or find report as JSON |

#### ASCII finder

```sh
# Find a literal string and show its offset and surrounding text
sectorscope-cli hex disk.img --find "Volume label"

# Case-insensitive, starting at 1 MiB, scanning 256 MiB
sectorscope-cli hex disk.img --find "password" -i --find-start 1MiB --find-bytes 256MiB

# Extract printable runs of at least 6 bytes
sectorscope-cli hex disk.img --strings --min-run 6
```

Matches are listed as `OFFSET SIZE TEXT`. `--find` exits `0` when at least one
match is found, `4` when none are found, and `130` when cancelled. A span that
ends before the end of the media is noted; raise `--find-bytes` or move
`--find-start` to continue.

Reads are buffered rather than `O_DIRECT`, so the offset does not need to be
sector-aligned. The source is opened read-only. A short window (end of media or
a partial read error) is reported on stderr; the bytes that were readable are
still printed. Exit code `1` means a read error occurred after the dump was
produced.

### `image <target> --output FILE`

Copy a failing source to an offset-preserving image on another disk. The source
is read-only; unreadable sectors are zero-filled and recorded in a map.

```sh
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --dry-run
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --rate 40MiB
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img \
    --from-scan sdb-scan.json
```

| Flag | Effect |
| --- | --- |
| `-o, --output FILE` | Destination image file (required) |
| `--map FILE` | Map path (default `<output>.map.json`) |
| `--dry-run` | Print the space preflight and write nothing |
| `--from-scan FILE` | Copy known-bad ranges from a scan report without re-probing |
| `--rate SIZE` | Limit throughput, e.g. `40MiB`; `0` = unlimited |
| `--chunk SIZE` | Read size before splitting errors (default `4MiB`) |
| `--retries N` | Attempts per chunk before sector splitting (default 1) |
| `--abort-on-bad` | Stop at the first unreadable sector instead of zero-filling |
| `--overwrite` | Replace an existing destination |
| `--no-resume` | Ignore the existing map and start over (needs `--overwrite` if the destination exists) |
| `--no-direct` | Buffered reads |
| `--json` | Print the final map as JSON |

Exit code `3` means the destination cannot hold the image; nothing is written.
Interrupted runs resume from the map with the same command. See
[image.md](image.md).

### `partitions <target>`

Describe the MBR, extended-partition chain and GPT (primary and backup headers,
CRC32, entries, UTF-16 names) without editing anything.

```sh
sectorscope-cli partitions /dev/sdb
sectorscope-cli partitions disk.img --json --report partitions.json
```

Warnings cover missing signatures, bad header/entries CRCs, a partition that
extends past the end of the target, and overlapping ranges. Gaps of at least
1 MiB are listed. See [forensics.md](forensics.md).

### `impact <target>`

Join bad/slow media ranges with the files that own them, using a salvage plan.

```sh
sectorscope-cli impact /dev/sdb1 --scan scan.json --salvage-plan plan.json
sectorscope-cli impact disk.img --image-map disk.img.map.json
sectorscope-cli impact /dev/sdb1 --scan scan.json --no-slow --intact
```

| Flag | Effect |
| --- | --- |
| `--scan FILE` | Take bad and slow ranges from a scan report |
| `--image-map FILE` | Take bad ranges from an image map |
| `--salvage-plan FILE` | Reuse a saved plan instead of reading the filesystem |
| `--no-slow` | Count unreadable ranges only |
| `--intact` | Include files with no bad or slow bytes |
| `--report FILE` | Save the full JSON report |
| `--json` | Print the report as JSON |

Exit code `1` means at least one file is affected. See
[forensics.md](forensics.md).

### `verify <manifest>`

Re-check an exported FAT tree against the size and CRC32 in its manifest. This
reads the destination only; the source is not opened.

```sh
sectorscope-cli verify ~/salvage/sectorscope-fat-manifest.json
sectorscope-cli verify ~/salvage/sectorscope-fat-manifest.json --report verify.json --json
```

Exit code `1` means a file is mismatched, missing or unreadable. See
[evidence.md](evidence.md).

### `evidence <target> --dest DIR`

Collect reports into one folder with a checksummed index and README.

```sh
sectorscope-cli evidence /dev/sdb1 --dest ~/case-01 \
    --scan scan.json --image-map disk.img.map.json --partitions partitions.json \
    --salvage-plan plan.json --salvage-manifest ~/salvage/sectorscope-fat-manifest.json \
    --impact impact.json --verify verify.json --smart smart.json
```

| Flag | Effect |
| --- | --- |
| `--dest DIR` | Destination folder (required) |
| `--scan FILE` | Surface-scan report; repeatable |
| `--image-map FILE` | Image map; repeatable |
| `--partitions FILE` | Partition report JSON (from `partitions --report`); repeatable |
| `--salvage-plan FILE` | Salvage plan; repeatable |
| `--salvage-manifest FILE` | Export manifest; repeatable |
| `--impact FILE` | Impact report; repeatable |
| `--triage FILE` | Triage report; repeatable |
| `--verify FILE` | Verification report; repeatable |
| `--smart FILE` | SMART snapshot; repeatable |
| `--extra FILE` | Any other artifact; repeatable |
| `--report FILE` | Copy the bundle index here too |
| `--json` | Print the bundle index as JSON |

Exit code `1` means the bundle was written but a requested artifact was
missing. See [evidence.md](evidence.md).

### `salvage <target> --dest DIR`

Plan and export a FAT12/16/32, exFAT, ext2/3/4 or NTFS filesystem from a device
or image, export-first. The filesystem is detected from the boot sector.
Without `--export` it only prints the plan and the space requirement.

```sh
# plan only
sectorscope-cli salvage /dev/sdb1 --dest /mnt/backup/sdb1-salvage

# export after the space gate passes
sectorscope-cli salvage /dev/sdb1 --dest /mnt/backup/sdb1-salvage --export

# from an image, with orphaned chains and a saved plan
sectorscope-cli salvage disk.img --dest /mnt/backup/salvage --export \
    --lost-chains --plan /mnt/backup/salvage-plan.json
```

| Flag | Effect |
| --- | --- |
| `--dest DIR` | Destination directory (required) |
| `--export` | Write the tree after a successful space preflight |
| `--no-deleted` | Exclude deleted entries |
| `--lost-chains` | Export orphaned allocations as `lost+found/lost_<cluster>.bin` |
| `--orphan-inodes` | Preview unlinked ext2/3/4 inodes and deleted NTFS MFT records; alias `--orphan-records` |
| `--include-overwritten` | Write zero-byte placeholders for fully overwritten entries |
| `--no-verify` | Skip the post-write CRC32 read-back |
| `--no-resume` | Ignore an existing manifest and rewrite everything |
| `--plan FILE` | Save the plan/structure JSON |
| `--json` | Print the plan or export report as JSON |

`--orphan-inodes` adds a linear unlinked-entry scan. On ext2/3/4 it walks the
inode table; unlinked inodes have no name, so their paths are placeholders. On
NTFS it walks MFT records that are no longer in use and keeps the name from
`$FILE_NAME`, but the parent path is unknown. In both cases the allocation
bitmap (`$Bitmap` for NTFS) downgrades an entry to `partial` or `overwritten`
when its blocks were reused.

The export writes `live/`, `deleted/` and `lost+found/` plus
`sectorscope-fat-tree.json` and `sectorscope-fat-manifest.json`. Verified files
are skipped on a re-run. Exit code `3` means the destination is short and
nothing was written. See [fat-salvage.md](fat-salvage.md).

### `relink <target> --manifest FILE`

Opt-in in-place repair for deleted FAT12/16/32 entries. It reads the verified
export plan, not the directory tree, and writes only a new root entry plus the
FAT chain needed to point at the recovered clusters. The default is a dry run.

```sh
# dry run: prints names, sizes, clusters, slots and journal path
sectorscope-cli relink /dev/sdb1 \
    --manifest /mnt/backup/sdb1/sectorscope-fat-manifest.json

# apply behind every gate
sectorscope-cli relink /dev/sdb1 \
    --manifest /mnt/backup/sdb1/sectorscope-fat-manifest.json \
    --apply --i-have-a-backup --confirm "REPAIR /dev/sdb1"
```

| Flag | Effect |
| --- | --- |
| `--manifest FILE` | Manifest from `salvage --export` (required) |
| `--apply` | Write the plan; without it nothing is written |
| `--i-have-a-backup` | Required acknowledgement for `--apply` |
| `--confirm "REPAIR <device>"` | Required exact confirmation for `--apply` |
| `--journal FILE` | Journal path (default: next to the manifest) |
| `--json` | Print the plan or apply report as JSON |

The target must be unmounted, and must be root-opened when it is a block
device. Image files can be rehearsed without root. See [relink.md](relink.md).

### `undo <target> --journal FILE`

Restore the sector before-images recorded by `relink --apply`. Every journal
payload is CRC32-checked first; a damaged entry stops the restore.

```sh
sectorscope-cli undo /dev/sdb1 \
    --journal /mnt/backup/sdb1/sectorscope-relink-journal.json
```

### `scan <target>`
Read-only sequential surface scan with bad-sector isolation.

```sh
sudo sectorscope-cli scan /dev/sdb
sudo sectorscope-cli scan /dev/sdb --chunk 4MiB --tiles 8192 --slow-ms 500
sudo sectorscope-cli scan /dev/sdb --report scan.json
sudo sectorscope-cli scan /dev/sdb --resume scan.json
sudo sectorscope-cli scan /dev/sdb --no-direct --stop-on-error
```

| Flag | Default | Effect |
| --- | --- | --- |
| `--chunk` | `4MiB` | Read size; accepts `4MiB`, `8M`, `1048576`, … |
| `--tiles` | `4096` | Number of map tiles (1..1,000,000) |
| `--slow-ms` | `750` | Mark a chunk "slow" at/above this latency |
| `--report` | auto | Report path; default under the data dir |
| `--resume` | – | Skip tiles already `Ok`/`Slow`/`Skipped` in this report |
| `--no-direct` | off | Force buffered I/O |
| `--stop-on-error` | off | Stop at the first unreadable region |
| `--no-smart` | off | Do not read SMART after the scan |
| `--json` | off | Print the whole report as JSON |

Exit codes: `0` clean, `1` bad/slow regions found, `130` cancelled.

### `check <target>`

Inspect filesystem check/repair plans and optionally run them.

```sh
# show the plan and the exact command (no execution)
sectorscope-cli check /dev/sdb1

# run the read-only check
sudo sectorscope-cli check /dev/sdb1 --run

# repair: all four gates required
sudo sectorscope-cli check /dev/sdb1 --run --repair \
    --i-have-a-backup --confirm 'REPAIR /dev/sdb1'
```

| Flag | Effect |
| --- | --- |
| `--run` | Execute (otherwise dry-run/plan only) |
| `--repair` | Choose the repair plan |
| `--confirm <STRING>` | Must be exactly `REPAIR <device>` |
| `--i-have-a-backup` | Required for repair |
| `--json` | JSON plan + outcome |

The target must be unmounted for both check and repair. Mounted targets are
refused with the mountpoint named.

### `triage <target>`

Classify the damage as media/hardware, transport/cable or filesystem, with a
confidence and the evidence behind it.

```sh
sudo sectorscope-cli triage /dev/sdb --scan-report scan.json
sudo sectorscope-cli triage /dev/sdb --scan --check
sudo sectorscope-cli triage disk.img --json
```

| Flag | Effect |
| --- | --- |
| `--scan-report FILE` | Reuse an existing scan report instead of scanning now |
| `--scan` | Run a fresh full surface scan as evidence |
| `--check` | Run the read-only filesystem check as evidence |
| `--no-smart` | Skip SMART (image files, USB bridges) |
| `--no-history` | Do not append this result to the trend history |
| `--json` | Machine-readable result |

Exit code: `1` for `HARDWARE`, `SOFTWARE` or `TRANSPORT`; `0` for
`INCONCLUSIVE`. See [triage.md](triage.md).

### `history <target>`

Print the recorded health trend for one target and any growth warnings.

```sh
sectorscope-cli history /dev/sdb
sectorscope-cli history /dev/sdb --json
```

Samples are appended automatically by `health`, `scan` and `triage`. One
reallocated sector is normal; growth over time is the signal.

### `recover <target>`

Survey recoverable files by type and optionally carve them.

```sh
# survey only (read-only): counts, sizes, space estimate
sudo sectorscope-cli recover /dev/sdb --dest /mnt/backup/recovered

# choose types
sudo sectorscope-cli recover /dev/sdb --dest /mnt/backup/rec \
    --types jpeg,png,pdf

# survey then write the files
sudo sectorscope-cli recover /dev/sdb --dest /mnt/backup/rec \
    --types jpeg,png --extract

# include truncated/unclosed candidates
sudo sectorscope-cli recover /dev/sdb --dest /mnt/backup/rec --salvage-truncated
```

| Flag | Default | Effect |
| --- | --- | --- |
| `--dest` | required | Destination directory (must be on another disk) |
| `--types` | `jpeg,png,pdf,zip,gif` | Comma list; aliases `jpg`, `docx`, `xlsx`, `pptx` |
| `--extract` | off | Write files after a successful survey |
| `--min-size` | `512` | Ignore smaller candidates |
| `--max-size` | per type | Override the type size cap |
| `--salvage-truncated` | off | Include candidates without an end marker |
| `--json` | off | JSON survey and recovery report |

The survey prints a per-type table plus:

```
Complete payload:              <size>
Required space (complete+5%):  <size>
If salvaging truncated files:  <size>
Free at destination:           <size>
SHORTFALL:                     <size>   # only when insufficient
```

### `selftest`

Creates a temporary image containing a PNG, scans it, surveys it, carves it,
and checks the manifest. Needs no root and touches no real device.

```sh
sectorscope-cli selftest
```

## Progress output

On a TTY the CLI draws a bar:

```
[##########------------------------]  31.25%  4.00 GB  /s  ETA 00:01:12  bad 0  slow 2
```

When stderr is not a TTY it prints periodic percentage lines instead, so logs
and CI capture stay readable. `--json` suppresses progress entirely.

The bar carries the current stage, percentage, bytes, rate, ETA and any bad or
slow sector counts. A long stall is marked `STALLED` rather than showing a
freezing percentage. All commands accept the global `--json-progress` flag,
which emits one NDJSON event per update instead of drawing a bar:

```sh
sudo sectorscope-cli scan /dev/sdb --json-progress > progress.ndjson
```

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success / clean |
| 1 | Completed but found issues (bad sectors, mismatched check) |
| 2 | Usage or runtime error |
| 3 | Space preflight refused: the destination cannot hold the image/export; nothing was written |
| 4 | `hex --find`/`--strings` completed but found no matches |
| 130 | Cancelled by Ctrl-C |

A second Ctrl-C forces immediate exit.

## Examples

Inspect a USB stick, scan it, and estimate photo recovery:

```sh
sudo sectorscope-cli info /dev/sdc
sudo sectorscope-cli scan /dev/sdc --report /var/tmp/usb-scan.json
sudo sectorscope-cli recover /dev/sdc --dest /mnt/backup/usb \
    --types jpeg,png,gif
```

Run the whole flow on a forensic image:

```sh
sectorscope-cli info evidence.dd --no-smart
sectorscope-cli scan evidence.dd --no-direct --report evidence-scan.json
sectorscope-cli recover evidence.dd --dest ./carved --types pdf,zip --extract
```
