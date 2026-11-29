# Platform support

SectorScope is designed cross-platform but implemented Linux-first. This table
is the honest status, not a marketing claim.

| Capability | Linux | Windows | macOS |
| --- | --- | --- | --- |
| Build the workspace | **Yes** | Core/CLI likely; GUI untested | Core/CLI likely; GUI untested |
| Device enumeration | **Yes** (`lsblk` + sysfs) | **Scaffolded, untested** (`Win32_DiskDrive` via PowerShell) | **Scaffolded, untested** (`diskutil list` / `info -plist`) |
| Raw read access | **Yes** (`/dev/sdX`) | **Scaffolded, untested** (`\\.\PhysicalDriveN`) | **Scaffolded, untested** (`/dev/rdiskN`) |
| SMART | **Yes** (`smartctl`) | **Scaffolded, untested** (`smartctl.exe`) | **Scaffolded, untested** (`smartctl`, `/dev/diskN`) |
| Filesystem metadata | **Yes** (ext/NTFS) | Planned | Planned |
| Read-only check | **Yes** | **Scaffolded, untested** (`chkdsk X:`) | **Scaffolded, untested** (`fsck_hfs`/`fsck_msdos`/`fsck_exfat -n`) |
| Repair | **Yes** (gated) | **Scaffolded, untested** (`chkdsk X: /f`, same gates) | **Scaffolded, untested** (`fsck_* -y`, same gates) |
| Surface scan | **Yes** | Planned | Planned |
| Carving | **Yes** | Portable core, needs raw I/O shim | Portable core, needs raw I/O shim |
| GUI | **Yes** (X11/Wayland) | `eframe` supports it; untested | `eframe` supports it; untested |

## What is already portable

The following are OS-independent and would run unchanged once raw I/O and
enumeration exist for a platform:

- `carve.rs` — signature survey/extraction over any `Read + Seek`-style source.
- `scan.rs` — the scan loop, error isolation, tiles and reports.
- `smart.rs` — parses `smartctl` JSON, which is identical on all platforms.
- `report.rs` — paths adapt to `APPDATA`/`Library/Application Support`/XDG.
- `safety.rs` — confirmation and space logic.

The platform-specific seam is small and deliberate: `device.rs` (how to list
devices and open them) plus the path used for `related_mounts`.

## Platform-specific notes

### Linux

The reference implementation. Uses `lsblk --json --bytes`, `/sys/class/block`
for geometry and model data, `/proc/self/mounts` for mount state, and
`O_DIRECT` for cache-bypassing reads when the kernel and device allow it.

### Windows

Two realistic routes, in order of preference:

1. **Read-only handle to `\\.\PhysicalDriveN`** opened with
   `FILE_FLAG_NO_BUFFERING`, plus `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX` and
   `IOCTL_STORAGE_QUERY_PROPERTY` for identity. Check requires
   `chkdsk X: /scan` (read-only) and repair `chkdsk X: /f` behind the same
   gates. SMART comes from `smartctl` (ships as a Windows binary).
2. **Raw image + portable core** — image on Windows, analyse with the same
   core. This is a useful interim path.

The code already gates repair on "block device + root"; the Windows port would
replace "root" with "elevated administrator token".

**Current scaffold:** `device.rs` runs PowerShell to read `Win32_DiskDrive`
and maps index/model/serial/size/interface/media type to `TargetInfo`. A second
query joins `Get-Partition` with `Get-Volume` to add lettered partitions with
their filesystem, label and `C:\` mount point; partitions inherit the parent
disk's model/transport/removable state, and a mounted volume counts as busy
for the repair gates. The JSON mappings have unit tests that run on Linux; the
PowerShell calls, raw reads and `\\.\PhysicalDriveN` path handling have **not**
been compiled or executed on Windows here. Partitions without a drive letter
are skipped. SMART runs through `smartctl.exe` with the same JSON parser as
Linux, and check/repair plans use `chkdsk X:` / `chkdsk X: /f` behind the same
backup and exact-`REPAIR` gates. `util::is_root()` probes the process for an
elevated administrator token with a cached PowerShell query. The probe is
unit-tested on its output but has not run on Windows. Treat the Windows entry
as a starting point, not a supported build. Details: [platform-checks.md](platform-checks.md).

### macOS

Read `/dev/rdiskN` (character device, unbuffered) rather than `/dev/diskN`.
Enumeration via `diskutil list -plist` / `diskutil info -plist`. `fsck` variants
cover HFS+; APFS has no offline fsck and is intentionally guidance-only.
`smartctl` works for many internal and USB drives. System Integrity Protection
and Full Disk Access/TCC must be handled by the installer.

**Current scaffold:** `device.rs` parses physical whole disks and partitions
from `diskutil list`, then `diskutil info -plist` into `TargetInfo` (name,
media name, total size, block size, removable/ejectable, solid-state, bus
protocol, volume name, filesystem and mount point). Partitions inherit the
parent disk's identity, and a mounted volume counts as busy for the repair
gates. The plain-text and plist parsers have unit tests that run on Linux; the
`diskutil` calls themselves have **not** been compiled or run on macOS here.
SMART uses `smartctl` with the raw `/dev/rdiskN` path normalized to
`/dev/diskN`, and check/repair plans use the built-in `fsck_hfs`, `fsck_msdos`
and `fsck_exfat` (`-n` for read-only, `-y` for gated repair). APFS still has no
offline fsck and remains guidance-only; execution and TCC permissions are
untested. Details: [platform-checks.md](platform-checks.md).

### macOS Catalina 10.15 (extra version)

See [catalina.md](catalina.md). It needs an older Rust/`eframe` pin and a
deployment target of 10.15, because current `eframe` releases target newer SDKs.

### Windows 95 (extra version)

See [windows95.md](windows95.md). Modern Rust cannot produce Win95 binaries;
the documented fallback is a DOS/FreeDOS scanner on the same read-only
principles.

## Console storage

Console internal drives are usually proprietary, encrypted or both. SectorScope
sees them only to the extent the host OS exposes them as block devices:

- **Removable memory cards / USB drives** — fully supported; many consoles use
  FAT/exFAT, which the tool understands.
- **Optical game media** — visible as `sr0`/ISO9660.
- **Internal console drives** — typically not mountable on a PC; raw carving
  could run if the device is exposed, but filesystem-aware recovery is not
  implemented. Treat as best-effort/unsupported.
