# Roadmap

Ordered by value per unit of risk. Nothing here is promised; it reflects the
current design direction.

## Near term

1. **Privileged helper (polkit)** — let the GUI request only the specific
   raw-read/open operation instead of running the whole app as root. This is
   the biggest usability win on Linux.
2. **Resume across sessions in the GUI** — load a prior `ScanReport` and
   continue, matching the CLI's `--resume`.
3. **More carved types** — HEIC, MP4/MOV, DOCX internals, SQLite, RAW camera
   formats. The engine is type-agnostic; each type is a start/end/validator.
4. **Deeper deleted-entry recovery** — attach parent paths to unlinked ext4 and
   NTFS entries, follow NTFS `$ATTRIBUTE_LIST` extents and recover resident
   streams, as a complement to the live-tree export and contiguous carving.
5. **Copy/imaging mode with `ddrescue`-style maps** — image a failing drive
   with multi-pass retries, then analyse the image.

## Platform work

6. **Windows backend** — `\\.\PhysicalDriveN` read-only handles,
   `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`, `chkdsk /scan` (read) and `chkdsk /f`
   (gated repair), `smartctl.exe`.
7. **macOS backend** — `diskutil` plist enumeration, `/dev/rdiskN` reads,
   `fsck`/`smartctl`, TCC/Full Disk Access guidance.
8. **Catalina 10.15 build** — pin dependencies, deployment target 10.15,
   sign/notarise. See [catalina.md](catalina.md).
9. **Network agent** — small authenticated remote agent that streams a
   restricted read-only device view to the GUI, removing manual NBD setup. See
   [network-recovery.md](network-recovery.md).

## Quality and safety

10. **Report viewer** — open a saved JSON report in the GUI and render its
    block map offline.
11. **Bad-sector re-test pass** — after a full scan, re-read only the bad
    ranges with more retries and slower I/O to distinguish transient from
    permanent faults.
12. **Signed releases + checksums** for Linux (AppImage/deb) and future
    platforms.
13. **Fuzzing** of the SMART JSON parser and carve validators.

## Explicitly out of scope

- **Native Windows 95 build.** Not feasible with modern Rust; a DOS/FreeDOS
  read-only scanner is the documented fallback ([windows95.md](windows95.md)).
- **Writing to a source device for "repair while scanning".** Contradicts the
  evidence-preservation model.
- **Guaranteed recovery of fragmented or overwritten files.** No tool can
  honestly promise this; SectorScope labels what it finds.
- **Bypassing disk encryption.** Unlocking is the user's responsibility and
  requires the key.

## Success criteria for "v1.0"

- Linux GUI + CLI with the full scan/recovery/check flow.
- Windows and macOS backends at parity for scan and carve.
- A privileged helper so the GUI no longer needs full root.
- Reports reproducible across GUI and CLI.
- A documented, tested Catalina build and a DOS fallback for Win95-era
  hardware.
