# Windows 95 notes and fallback

The brief asked for an extra version for Windows 95. This page states the
constraint plainly and describes what can actually be delivered.

## Can modern Rust target Windows 95?

**No.** Windows 95 support was dropped from Rust long ago. Current Rust targets
Windows 10+ APIs (`kernel32`, `ntdll`, modern C runtime), uses a 64-bit default,
and its standard library assumes features Win95 does not have. `eframe`/`egui`
and virtually all crates in the dependency tree also assume far newer Windows.
There is no maintained Windows 95 target triple that will build this project.

Other hard blockers on a real Win95 machine:

- No modern TLS, so `cargo` cannot fetch crates;
- FAT16/FAT32-only boot environments with tiny RAM (typically 16–64 MB);
- No USB mass-storage support without third-party drivers;
- `smartctl` and fsck tools have no Win95 builds.

Pretending otherwise would be misinformation. Instead, this project documents a
**supported fallback** that preserves the read-only philosophy on that era of
hardware.

## Recommended fallback: DOS/FreeDOS read-only scanner

Run a small real-mode DOS utility (or a FreeDOS live floppy/USB) that:

1. Reads the BIOS-visible drives through INT 13h / direct ATA PIO.
2. Performs a sequential read-only surface check (sector-by-sector read).
3. Reports unreadable sectors and rough throughput.
4. Does **not** attempt to parse modern filesystems or repair.

This is feasible in C or assembly with a DOS compiler (OpenWatcom, DJGPP), and
it can run on genuine Windows 95-era hardware. It covers the "is this old drive
failing?" question, which is the realistic need on such a machine.

A skeleton and build notes live in
[`legacy/windows95/`](../legacy/windows95/README.md).

## What to use instead on modern hardware

If the goal is to inspect a disk from a Windows 95-era machine, the practical
route is:

1. Remove the drive and attach it to a modern PC with a USB/IDE adapter.
2. Use SectorScope on Linux (or the planned Windows build) read-only.
3. If the machine must stay in service, boot a Linux live USB on it.

## Summary

| Request | Outcome |
| --- | --- |
| Rust app natively on Windows 95 | **Not feasible**; no modern Rust support |
| Inspect/scan old drives | **Feasible** via DOS/FreeDOS read-only scanner or a modern PC |
| Full GUI/recovery on Win95 | **Out of scope**; no toolchain, no USB stack, no modern FS |

The honest deliverable is the fallback, and it is documented rather than
promised as a native Rust port that cannot exist.
