# Filesystem check and repair on each platform

SectorScope plans filesystem checks and gated repairs with the tools the host
actually has. The safety model is identical everywhere: a read-only plan never
writes, and a repair plan runs only when the target is unmounted, a backup is
acknowledged, privileges are held, and the confirmation string is exactly
`REPAIR <device>`.

Linux is the tested implementation. Windows and macOS are **scaffolds**: the
plans are unit-tested, but the commands have not been run on those hosts here.
See [platforms.md](platforms.md) for the overall support matrix.

## What gets planned

| Filesystem | Linux read-only | Linux repair | Windows read-only | Windows repair | macOS read-only | macOS repair |
| --- | --- | --- | --- | --- | --- | --- |
| ext2/3/4 | `e2fsck -f -n` | `e2fsck -f -p` | — | — | — | — |
| FAT12/16/32 | `fsck.fat -n -v` | `fsck.fat -a -v` | `chkdsk X:` | `chkdsk X: /f` | `fsck_msdos -n` | `fsck_msdos -y` |
| exFAT | `fsck.exfat -n` | `fsck.exfat -y` | `chkdsk X:` | `chkdsk X: /f` | `fsck_exfat -n` | `fsck_exfat -y` |
| NTFS | `ntfsfix -n` | `ntfsfix` | `chkdsk X:` | `chkdsk X: /f` | — | — |
| HFS+ | `fsck.hfsplus -n` | — | — | — | `fsck_hfs -n` | `fsck_hfs -f -y` |
| XFS | `xfs_repair -n` | `xfs_repair` | — | — | — | — |
| Btrfs | `btrfs check --readonly` | `btrfs check --repair` | — | — | — | — |
| F2FS | — | `fsck.f2fs -f` | — | — | — | — |
| Minix | `fsck.minix -n` | `fsck.minix -a` | — | — | — | — |
| APFS | — | — | — | — | — | — |

A dash means no safe automated plan exists. SectorScope says so instead of
guessing. APFS has no offline fsck; use `diskutil verifyVolume` / first aid and
a backup. Encrypted volumes (LUKS, BitLocker, FileVault) must be unlocked first.
RAID/LVM members must be assembled first. ZFS and read-only image filesystems
are guidance-only.

## Windows

### Commands

- Read-only: `chkdsk X:` (no `/f`).
- Repair: `chkdsk X: /f`.

The letter comes from the partition's `C:\` mount point (or a target named
`C:`). Partitions without a drive letter are skipped because there is no
generically openable path for them yet.

### Privileges

Windows has no uid 0. `util::is_root()` runs a PowerShell probe once and caches
the answer:

```powershell
([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
  [Security.Principal.WindowsBuiltInRole]::Administrator)
```

The read-only `True`/`False` output is parsed by a unit-tested helper. Launch
SectorScope from an elevated terminal (or as administrator) for check and
repair. **The probe and elevation path have not been compiled or run on
Windows here.**

### Limits

- `chkdsk /f` may dismount the volume and can take a long time. Image the
  volume first whenever possible.
- BitLocker volumes must be unlocked; raw access sees ciphertext.
- `chkdsk` needs a drive letter; raw images are not a target for it.
- SMART uses `smartctl.exe` with the same JSON parser as Linux. A USB bridge
  may still hide telemetry.

## macOS

### Commands

- Read-only: `fsck_hfs -n`, `fsck_msdos -n`, `fsck_exfat -n`.
- Repair: `fsck_hfs -f -y`, `fsck_msdos -y`, `fsck_exfat -y`.

The plan prints `/dev/diskN`. SectorScope reads the unbuffered `/dev/rdiskN`
character device but normalizes the name before calling `fsck` or `smartctl`,
which expect the non-raw device.

### Privileges

`fsck` on a raw device needs root, and a GUI launched from Finder may also need
**Full Disk Access** (System Settings → Privacy & Security). Run from a
terminal with `sudo` for the least surprising result.

### Limits

- APFS has no offline fsck; this is guidance-only.
- Unmount the volume first (`diskutil unmount`). The repair button stays
  disabled while a mount point is detected.
- `fsck_hfs -y` repairs automatically and can make damaged metadata worse.
  Clone the volume first when possible.
- The `diskutil`/`fsck` paths have not been compiled or run on macOS here.

## The gates, in order

1. **A plan exists** for the detected filesystem, and its tool is installed.
2. **The target is not mounted** (including child partitions of a whole disk).
3. **Privileges**: root on Linux/macOS, an elevated token on Windows.
4. **Backup acknowledgement** for repair.
5. **Exact confirmation** `REPAIR <device path>` for repair.

If any gate fails, nothing is executed. A read-only plan can never be used for
repair; `run_check` rejects that combination before running anything.

## Inspecting plans without running them

```sh
# read-only plan (the default)
sectorscope-cli check /dev/sdb1 --json

# repair plan preview; still does not write unless --run is given
sectorscope-cli check /dev/sdb1 --repair --confirm "REPAIR /dev/sdb1" --i-have-a-backup --json
```

The GUI **Check / repair** tab shows the same command, whether the tool is
installed, the mounted state, and the exact gate that is blocking a run. The
platform planner, the button-enable logic and these blockers are covered by
headless unit tests with synthetic mounted/unmounted Windows and macOS plans.

`check_dry_run_lines` is pure and unit-tested, so `check` without `--run` is
proven to print the planned `chkdsk`/`fsck_hfs` command and repair hint without
starting a process. CLI integration tests go further on Linux: they build a
4 MiB FAT12 image with `mkfs.fat`, run `check --run --json`, and assert the
outcome is a successful read-only `fsck.fat` command; a second test proves
repair is refused both without the backup acknowledgement and with a wrong
confirmation. They skip when dosfstools is not installed.

`.github/workflows/platform-check.yml` runs the full suite on Ubuntu (with
dosfstools installed) and `cargo check --workspace --all-targets` on
`windows-latest` and `macos-latest`.

## Exit codes and interpretation

The CLI keeps the same codes on every platform: `0` success, `1` attention or
nothing to do, `2` runtime error. The check tool's own exit status is preserved
in the report and interpreted (errors corrected, errors remain, usage error,
cancelled). SectorScope does not translate `chkdsk` or `fsck` output into a
different truth: the raw stdout/stderr is included in `CheckOutcome`.

## Why platform metadata is still limited

Linux exposes everything through `/proc`, sysfs and the standard fsck tools.
Windows and macOS need separate APIs for volume enumeration, mount state,
BitLocker/FileVault, elevation and TCC. The current scaffolds cover device and
partition enumeration, mount points, SMART path normalization and check/repair
planning. They do **not** yet cover filesystem metadata parsing, same-disk
destination checks or privileged execution on those hosts.
