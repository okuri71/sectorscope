# Architecture

## Workspace layout

```
sectorscope/
├── Cargo.toml                 # workspace, shared deps, release profile
├── crates/
│   ├── core/                  # sectorscope-core — all logic
│   │   └── src/
│   │       ├── lib.rs         # module exports, version, report schema
│   │       ├── util.rs        # formatting, mounts, free space, root check
│   │       ├── device.rs      # enumeration, TargetInfo, open modes, safety helpers
│   │       ├── smart.rs       # smartctl JSON parse + health heuristics
│   │       ├── fs.rs          # fs metadata, check/repair plans, gated execution
│   │       ├── hex.rs         # read-only hex/ASCII window reader + ASCII finder
│   │       ├── scan.rs        # read-only surface scan, error isolation, tiles
│   │       ├── progress.rs    # shared stage/rate/ETA model for GUI + CLI
│   │       ├── triage.rs      # hardware vs transport vs filesystem classifier
│   │       ├── history.rs     # JSONL health trend and growth warnings
│   │       ├── space.rs       # export space preflight and blockers
│   │       ├── image.rs       # offset-preserving imaging, map, resume, rate limit
│   │       ├── fat.rs         # FAT12/16/32 + exFAT parser, salvage plan, verified export
│   │       ├── flash.rs       # USB/SD identity, SD CID age, bridge-passed wear
│   │       ├── ext4.rs        # ext2/3/4 inode, extent, block-map and orphan preview
│   │       ├── ntfs.rs        # NTFS MFT, runlist, index and deleted-record reader
│   │       ├── hfs.rs         # HFS+ volume header, catalog/extent B-trees, bitmap preview
│   │       ├── salvage.rs     # boot-region detection + shared plan/export dispatch
│   │       ├── relink.rs      # gated in-place FAT/exFAT re-link + sector undo journal
│   │       ├── impact.rs      # bad/slow media ranges → named files
│   │       ├── partition.rs   # read-only MBR/GPT/extended-chain forensics
│   │       ├── evidence.rs    # checksummed evidence bundles + README/index
│   │       ├── carve.rs       # signature survey, extraction, manifests
│   │       ├── safety.rs      # destination/root/mount/confirmation guards
│   │       └── report.rs      # report paths + atomic JSON read/write
│   ├── cli/                   # sectorscope-cli
│   └── gui/                   # sectorscope (eframe/egui)
└── docs/                      # this manual
```

The core has no GUI or CLI dependency. It can be embedded in another Rust
program, a future daemon, or a privileged helper.

## Central types

- `device::TargetInfo` — one selectable object: a disk, partition, optical
  drive, virtual block device or image file. It carries identity, geometry,
  bus/removable flags, filesystem hints, mountpoints and the sysfs path.
  `device::physical_targets()` collapses partitions into their parent disk for
  the all-drive health sweep.
- `scan::ScanSnapshot` — a cheap, cloneable progress frame sent over an
  `mpsc` channel: bytes done/total, percent, tile states, current tile, error
  counts, speed, ETA.
- `scan::ScanReport` — the durable JSON result, resumable and schema-tagged.
- `smart::SmartInfo` + `smart::HealthAssessment` — raw telemetry and the
  explainable grade derived from it.
- `fs::FsInfo`/`CheckPlan`/`CheckOutcome` — what could be run, the exact command
  preview, and the result with an interpretation of the tool's exit code.
- `hex::HexDump`/`HexRow` — a bounded, read-only byte window with per-row offset,
  bytes and ASCII gutter, plus truncation/error notes.
- `carve::SurveyReport` + `Survey` — per-type counts/sizes and the candidate
  list retained for extraction.
- `progress::Meter`/`Stage`/`Sample` — the single progress model shared by both
  front ends: EWMA rate, smoothed ETA, stage weights, indeterminate mode and a
  10 Hz throttle. `overall()` combines weighted stages; `pipeline_parts()`
  describes the triage→export pipeline.
- `triage::Triage` + `Verdict`/`Evidence` — the classified damage layer, the
  score per hypothesis and the human-readable reasons. `classify()` takes
  optional `ScanFacts` and `CheckFacts` so missing evidence lowers confidence
  instead of guessing.
- `history::HealthSample`/`Delta`/`Trend` — one JSONL sample per run and the
  growth warnings derived by comparing them.
- `space::SpaceEstimate` — the exact, line-by-line destination requirement:
  payload, per-type rounding, 5% margin, shortfall, and hard blockers such as
  the FAT32 4 GiB file limit.

## Data flow: surface scan

```
GUI or CLI
   │  ScanOptions
   ▼
core::scan::scan(target, options, resume, cancel, on_progress)
   │
   ├─ open target read-only (O_DIRECT, fallback buffered)
   ├─ aligned buffer, chunked sequential reads
   ├─ on read error: retry, then halve down to one sector,
   │                 record BadRange, mark tile Error
   ├─ mark tiles Ok / Slow / Error, emit ScanSnapshot ≥ every 50 ms
   ├─ optionally read SMART at the end
   ▼
ScanReport ──► JSON report  +  final snapshot
```

The GUI worker thread owns the scan and sends snapshots. The UI thread only
polls the channel and repaints, so the window stays responsive and the pulsing
tile animates independently of I/O.

## Data flow: triage and history

```
SMART ──┐
raw scan report ──┤          core::triage::classify
read-only fsck ──┘   ──►  Verdict + Confidence + Evidence[]
                                   │
                                   ├─► CLI table / JSON
                                   ├─► GUI Triage tab
                                   └─► core::history::record  (JSONL)
                                               │
                                        history / trend
```

Raw reads bypass the filesystem and fsck ignores unreadable sectors, so running
both locates the damage in the stack: media, transport or metadata. Recording
each run makes "is it getting worse?" answerable without a second snapshot.
History is best-effort: a read-only home directory or a full disk never fails
the scan or health command.

## Data flow: image first

```
preflight (free space, existing map)
   │
   ▼
source (read-only) ──► chunk read ──► write at same offset ──► destination
                          │ fail: retry, halve to one sector,
                          │       zero-fill, record in map
                          ▼
                    fsync data, then atomically advance map
```

The map is the contract between this module and everything after it: salvage,
repair and verification read the image, not the original. A finished image is
exactly `source.size_bytes`, so offsets never move. `bad_ranges` is the list of
places where the bytes are synthetic zeros.

## Data flow: filesystem salvage (export first)

```
salvage::plan (read-only)           export (writes destination only)
  detect FAT/exFAT/ext4/NTFS           for each exportable entry:
  FAT/exFAT: FAT copies + entry sets     create parent under live/deleted/lost+found
  ext4: inode table + extent trees       write .part, fsync, rename
  NTFS: MFT fixups + runlists + indexes
  follow runs, classify entries          CRC32, read back if verifying
  state: ready/partial/overwritten       checkpoint manifest atomically
  space preflight (hard gate)              │
        │                                  ▼
        └──────── verified plan ──────► manifest + tree JSON
```

The fixer never re-scans the damaged volume. It reads the verified manifest and
works from the exported tree. The source is opened read-only; every byte lands
in the destination. A manifest written after each file makes an interrupted
multi-hour export resumable: verified files are skipped on the next run.

## Data flow: in-place re-link (opt-in)

```
verified manifest + plan            apply (only behind every gate)
  candidates: ready/partial            capture touched sectors in journal
  free/intact chain, free root slot    write entry (+ bitmap/FAT for exFAT)
  FAT: 8.3 name; exFAT: UTF-16 set     read every write back
  dry-run byte plan ─────────────►     undo: restore before-images
```

`relink` never re-scans for names: the file list and runs come from the
verified export. Reading FAT/root metadata (and the exFAT allocation bitmap)
only chooses free slots and checks allocation ownership. `undo` reads the
journal, verifies each sector CRC32 and writes the original bytes back.

## Data flow: forensics

```
partition::inspect                        impact::from_plan
  sector 0 → MBR slots / 0x55AA             scan.bad_ranges / slow_ranges  ─┐
  extended EBR chain → logicals              or image_map.bad_ranges       ├─► MediaSpan[]
  LBA 1 → GPT header + entries CRC32        fat::SalvagePlan.entries       │
  last LBA → backup GPT                     └─ cluster runs ───────────────┘
  layout → gaps / overlaps / out-of-range              │
        │                                              ▼
        └──────── PartitionReport               ImpactReport per file
```

Both reports are pure descriptions. `partition` never writes the table;
`impact` never opens the filesystem again when a saved plan is supplied. An
unassigned bad byte count separates media damage that hit user data from damage
that only hit metadata or free space.

## Data flow: verification and evidence

```
exported tree + manifest
        │
        ▼
fat::verify_export ──► VerifyReport (size + CRC32 per file)
        │
        ├───────────────┐
        ▼               ▼
   CLI `verify`     evidence::collect
                          │  copy through .part → fsync → rename
                          │  CRC32 every copy
                          ▼
                    bundle/README.md + bundle/sectorscope-evidence.json
```

`verify_export` reads only the destination. `evidence::collect` reads every
source read-only, tolerates missing artifacts as warnings, and writes the index
and README last. The GUI re-verifies from the **Filesystem salvage** tab and
collects from the **Forensics** tab.

## Data flow: recovery

```
survey (read-only)                    extract (writes destination only)
  read entire source in 8 MiB windows   for each selected candidate:
  find signatures, validate headers       create_new destination file
  find end marker within type limit       copy [offset, offset+size)
  classify complete vs unclosed           write manifest JSON
  per-type stats + space estimate
        │                                      ▲
        └──────── candidates (Arc<Vec>) ───────┘
```

Extraction never re-reads the source through the filesystem and never writes
to it. The destination is validated first: exists, is a directory, is writable,
is not on the same physical disk as the source, and has enough free space.

## Threading model (GUI)

| Thread | Work |
| --- | --- |
| UI (main) | egui repaint, polls channels, ~60 fps while work is active |
| Info worker | SMART + filesystem probe for the selected target |
| Health worker | SMART sweep of every physical drive for the Health tab |
| Scan worker | one scan at a time; cancel flag is an `AtomicBool` |
| Salvage worker | FAT plan or export; one at a time |
| Recovery worker | survey or extract; one at a time |
| Check worker | one fsck/repair subprocess |
| Hex worker | one bounded read-only dump window (maximum 1 MiB) |
| Triage worker | SMART + optional scan/check, then classification and history append |
| Forensics worker | partition-table parse, or a salvage-plan join for file impact |
| Verify worker | re-check an exported tree against its manifest |
| Evidence worker | copy reports into a bundle, hash and index them |
| Contact-sheet worker | decode recovered images into thumbnails |

Cancellation is cooperative: the scan checks the flag between chunks, so it
stops within one I/O chunk rather than killing a syscall.

## Report formats

All reports are JSON with `schema` and `tool_version`. They are written
atomically (temp file + rename) so a crash cannot leave a half-written report.

Default locations (`report::data_dir`):

| Platform | Path |
| --- | --- |
| Linux | `$XDG_DATA_HOME`-style `~/.local/share/sectorscope/reports` |
| macOS | `~/Library/Application Support/SectorScope` |
| Windows | `%APPDATA%\SectorScope` |

Override with `SECTORSCOPE_DATA_DIR`. Recovery writes a
`sectorscope-recovery-manifest.json` into the destination. Trend history is
JSON Lines, one file per target, under `.../sectorscope/history/` (FNV-hashed
name with a readable prefix). A damaged line is skipped rather than discarding
the whole file. An image map is JSON next to the image
(`<output>.map.json`), written atomically after each data sync. A FAT export
writes `sectorscope-fat-tree.json` and `sectorscope-fat-manifest.json` into the
destination, the manifest atomically after each verified file.

## Why external tools

`smartctl`, `e2fsck`, `fsck.fat`, `ntfsfix`, `xfs_repair`, `btrfs` and friends
encode decades of vendor- and filesystem-specific knowledge. Reimplementing
them would be less safe, not more. SectorScope's job is to *orchestrate* them
safely, show exactly what will run, and interpret the result. The raw reading,
signature scanning and safety logic are all native Rust.
