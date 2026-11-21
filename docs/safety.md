# Safety model

The guiding rule: **diagnosis must not change the evidence.** A drive that is
failing is the only copy of what it holds until you have extracted it. Every
design choice flows from that.

## Read-only guarantees

- Raw sources are opened with `OpenOptions::new().read(true)` only.
  `O_DIRECT` is added on Linux when possible; it is still read-only.
- Surface scans issue only reads. They never issue `ioctl` writes, never
  re-mount, never "repair while scanning".
- Hex/ASCII windows and recovery surveys are reads. Extraction reads the source
  and writes only to the destination directory.
- Filesystem checks default to the tool's read-only mode
  (`e2fsck -n`, `fsck.fat -n`, `xfs_repair -n`, `btrfs check --readonly`, …).

## Repair gates

Repair is the one operation that writes to the source. It requires **all** of:

1. **Unmounted target** — `related_mounts` must be empty. A whole disk is also
   considered busy if any child partition is mounted.
2. **Root** for block devices — checked with `geteuid()`.
3. **Backup acknowledgement** — an explicit boolean, never inferred.
4. **Exact confirmation** — the typed string must equal `REPAIR <device>`,
   e.g. `REPAIR /dev/sdb1`. Case and spacing matter.

If any gate fails, the command is not executed and the reason is returned
(`FsError::Mounted`, `NotRoot`, `BackupNotAcknowledged`,
`BadConfirmation`). The GUI disables the button until the confirmation matches;
the CLI rejects it server-side as well, so a script cannot bypass the UI.

### Even read-only fsck needs care

Most fsck tools require raw read access, so the CLI/API still demand root for
block devices on a read-only check. That is a privilege requirement, not a
write: the read-only plan uses the tool's no-write flag.

## Recovery destination gates

`carve::survey`/`extract` call `safety::inspect_destination`, which checks:

- the destination exists and is a directory;
- a probe file can be created and removed (writability);
- the destination is **not the source image path**;
- the destination is **not on the same physical disk** as the source, by
  resolving the destination's mount source and comparing the parent disk;
- free space ≥ the estimate before extraction.

The last two are the important ones. Writing recovered files onto the failing
drive is the classic way to destroy the very data being recovered. The
same-disk check resolves `/dev/sdb1` → `/dev/sdb` via sysfs, so a destination
on a different partition of the same disk is also refused.

## Why "just mount it read-only" is not enough

A read-only mount still lets the kernel update atime (unless `noatime`) and,
more importantly, hides deleted data: the filesystem layer only exposes live
files. Recovery needs the block device, not the mounted hierarchy. SectorScope
therefore scans the device and only reads the filesystem layer to *describe*
it.

## Failure behaviour

- A failed raw read is isolated, recorded, and the scan continues unless
  `--stop-on-error` is set.
- A report is written atomically; an interrupted run leaves the previous report
  intact.
- A cancelled scan still writes a report marked `cancelled: true`, so partial
  progress can be resumed.
- A tool that times out (fsck is wrapped in `timeout --foreground 7200`) is
  reported as an operational failure, not silently accepted.

## What SectorScope will not do

- It will not repair a mounted filesystem.
- It will not "fix" APFS, ZFS or RAID by guessing; it explains the correct
  tool.
- It will not bypass encryption. A LUKS/BitLocker volume must be unlocked
  (mapper device) before raw recovery is meaningful.
- It will not promise that carved files are intact. It labels complete vs
  unclosed candidates and recommends verifying before deleting anything.
