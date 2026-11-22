# Image first: read the failing drive once

Every recovery action in SectorScope can read from a file. That is deliberate.
A failing drive should be read **once**, as gently as possible, and never
touched again until the recovered data has been verified somewhere else.

```
triage → image → work from the image → salvage/repair → verify → copy back
```

The `image` command copies a device or image file to a new file on another
disk while preserving every byte offset. Unreadable sectors are replaced with
zeros and recorded in a map, so filesystem structures stay at their original
offsets and every later tool sees a normal, full-length file.

## Why not work on the original?

- **Every extra read is a risk.** A drive that is reallocating sectors may lose
  more data each time it spins up.
- **Bad sectors stall everything.** `fsck`, carving and file browsers retry
  the same dying sector repeatedly; the image turns that into one known hole.
- **Repairs are irreversible.** A repair on the original can destroy the very
  metadata needed to reconstruct a directory tree. The image is a snapshot you
  can re-copy.
- **Results become reproducible.** Two people can run the same tools on the
  same image and compare.

## Basic use

```sh
# Check that there is room, without writing anything
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --dry-run

# Copy, rate-limited to 40 MiB/s
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --rate 40MiB

# If the run is interrupted, run exactly the same command again
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --rate 40MiB
```

The source is opened **read-only**. The destination must be a file on a
different physical disk; SectorScope refuses a destination on the source disk.

## Space preflight

Before a byte is written, the command prints how much space the copy still
needs. The check is a hard gate:

```
Image preflight
  Source:       /dev/sdb
  Destination:  /mnt/backup/sdb.img
  Map:          /mnt/backup/sdb.img.map.json
  Needed now:   931.51 GB
  Available:    1.82 TB
  note: The image preserves source offsets; unreadable sectors are zero-filled and mapped.
```

If the destination cannot hold the image, the command exits with code **3**
and creates nothing. `--dry-run` stops after this report. The exit code is
scriptable:

```sh
sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --dry-run || {
    [ $? -eq 3 ] && echo "pick a bigger disk"
}
```

## The map file

The map is JSON, written atomically next to the image by default
(`sdb.img.map.json`). It contains:

| Field | Meaning |
| --- | --- |
| `resume_offset` | Bytes durably copied. Everything below this is on disk. |
| `bad_ranges` | Unreadable ranges, by source offset and length |
| `zero_filled_bytes` | How much of the image is synthetic zeros |
| `error_events` | Failed read attempts, including ones recovered by splitting |
| `completed` / `cancelled` | Run state |
| `notes` | Human-readable explanation of the run |

The map is advanced only after the data up to that offset has been `fsync`ed.
A crash or power loss therefore loses at most the last checkpoint, not the
whole image.

`bad_ranges` is the authoritative record of what is missing. Later steps can
map a bad sector back to the file that occupied it (M4) and the evidence
bundle includes the map unchanged.

## Fast skip with a scan report

A surface scan already knows where the drive is unreadable. Feed that report to
the image pass so it copies those holes as zeros immediately instead of probing
them again for hours:

```sh
sudo sectorscope-cli scan /dev/sdb --report sdb-scan.json --no-direct
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --from-scan sdb-scan.json
```

This is the "fast-skip pass": known-bad regions are not retried, but they are
still represented at the correct offsets in the output.

## Retries, aborting and rate limiting

| Flag | Default | Effect |
| --- | --- | --- |
| `--chunk` | `4MiB` | Read size before splitting on error |
| `--retries` | `1` | Attempts per chunk before splitting to sectors |
| `--retry-delay-ms` | `100` | Pause between attempts |
| `--rate` | `0` | Bytes per second (`40MiB`, `5000000`); `0` = unlimited |
| `--abort-on-bad` | off | Stop at the first unreadable sector instead of zero-filling |
| `--no-direct` | off | Use buffered reads instead of `O_DIRECT` |
| `--overwrite` | off | Replace an existing destination |
| `--no-resume` | off | Ignore an existing map and start over (needs `--overwrite` if the destination exists) |

Unreadable sectors are located by recursively halving the failed read down to
one logical sector. Retries are deliberately trimmed there: a sector that fails
at the leaf is recorded once, not hammered.

A slow rate is not a weakness. On a mechanically failing drive, 20–40 MiB/s is
often the difference between a complete image and a drive that drops off the
bus. On flash media with a failing controller, slower is usually better too.

## Resume rules

The same command resumes automatically when all of these match:

1. the map belongs to the same source path and size;
2. the destination path is the same;
3. the destination file still exists at full length.

Otherwise the run is treated as new, and an existing destination is protected
by `DestinationExists` unless `--overwrite` is given. `--no-resume` is only
needed when you want to ignore a valid map and recopy from zero.

## JSON output

```sh
sudo sectorscope-cli image /dev/sdb -o /mnt/backup/sdb.img --json
```

The final object is the map, so the report and the JSON are the same data.
`--json-progress` additionally emits one NDJSON progress event per update on
stderr, including stage, fraction, throughput, ETA and bad-range counts.

## What this does not do

- It does not repair anything; it only copies.
- It does not compress or deduplicate.
- It does not hide bad sectors from later tools; it marks them with zeros and
  records exactly where they are.
- It cannot recover data that was never readable in the first place. The map
  tells you precisely what was lost.

Continue with [recovery.md](recovery.md) for filetype recovery, or with the
filesystem rebuild workflow once it lands.
