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
| `--json` | off | Print the full dump object, including row-by-row ASCII |

Reads are buffered rather than `O_DIRECT`, so the offset does not need to be
sector-aligned. The source is opened read-only. A short window (end of media or
a partial read error) is reported on stderr; the bytes that were readable are
still printed. Exit code `1` means a read error occurred after the dump was
produced.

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
| 3 | Reserved: export space preflight refused (not enough free space; nothing written) |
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
