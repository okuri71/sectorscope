# SectorScope documentation

This directory is the manual. It starts with Linux because Linux is the first
fully implementable platform; the Windows and macOS pages describe both the
supported path and the honest gaps.

## Start here

| Document | What it covers |
| --- | --- |
| [Requirements map](requirements.md) | Every request from the original brief and where it is implemented. |
| [Architecture](architecture.md) | Crates, data flow, threads and report formats. |
| [Health and age](health.md) | Drive states, grading, metrics, removable media, permissions. |
| [Flash telemetry](flash-telemetry.md) | SD CID/CSD/SD Status and eMMC lifetime fields, bit by bit, plus USB bridge identity. |
| [Triage](triage.md) | Separating media, transport and filesystem damage; trend history. |
| [Image first](image.md) | Copy a failing drive once, with a crash-safe map and space preflight. |
| [Filesystem salvage](fat-salvage.md) | Export-first directory recovery for FAT12/16/32, exFAT, ext2/3/4 and NTFS with verification and resume. |
| [In-place re-link](relink.md) | Opt-in FAT re-link from the verified export, with a sector journal and byte-exact undo. |
| [Forensics](forensics.md) | Read-only MBR/GPT inspection and naming the files that own bad sectors. |
| [Verification & evidence](evidence.md) | Re-check an export, build a checksummed case bundle, preview recovered images. |
| [Safety model](safety.md) | Read-only guarantees, repair gates, same-disk checks. |
| [CLI reference](cli.md) | Commands, flags, exit codes, examples. |
| [Recovery guide](recovery.md) | Filetypes, spatial estimates, carving limits. |
| [Platform support](platforms.md) | Linux / Windows / macOS status matrix. |
| [Platform checks](platform-checks.md) | `chkdsk`, `fsck_hfs`/`fsck_msdos`/`fsck_exfat` and the shared repair gates. |
| [Linux build](linux-build.md) | Packages, build, privileges, packaging. |
| [Network recovery](network-recovery.md) | Recovering media attached to another PC. |
| [Catalina 10.15](catalina.md) | Why Catalina needs a legacy-compatible build. |
| [Windows 95](windows95.md) | Why modern Rust cannot target Win95, and the fallback. |
| [Testing](testing.md) | Unit tests, self-test, safe manual checks. |
| [Roadmap](roadmap.md) | What is next and what is deliberately out of scope. |

## The two front-ends

```
sectorscope        GUI  ─┐
                         ├──► sectorscope-core ──► OS tools / raw devices
sectorscope-cli    CLI  ─┘
```

Everything the GUI can do is expressible in the CLI and vice versa, because
both call the same library. A scan started from the GUI is reproducible from
the CLI with the same JSON report.

## One-paragraph mental model

SectorScope treats a drive as a sequence of bytes that must never be written
during diagnosis. It reads those bytes through the operating system's block
layer, records their readability, asks the drive's SMART firmware how worn it
is, asks the filesystem's own tools whether its metadata is consistent, and
searches the raw byte stream for file signatures that survive deletion. Only
the last optional step — filesystem repair — writes to the source, and only
after four independent gates.
