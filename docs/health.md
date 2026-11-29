# Health and age

SectorScope shows the health state of every **physical drive** — internal HDDs,
SSDs, NVMe, optical drives and removable USB/SD media — in one place. Health
comes from the drive's own SMART firmware, read through `smartctl`.

## Where to see it

| Surface | What it shows |
| --- | --- |
| **GUI → Health tab** | One card per physical drive: grade, score bar, media type, usage age, temperature, error counters and reasons. |
| **GUI → target list** | A coloured grade badge next to each disk/partition (`GOOD`, `AGING`, `WARNING`, `CRITICAL`, `UNKNOWN`). |
| **GUI → Overview** | Full detail for the selected drive. |
| **CLI → `health`** | Table for every drive, or one target. |
| **CLI → `info <target>`** | Detailed SMART attributes for one target. |

The scan runs in the background at startup, so the window never blocks while
`smartctl` talks to a slow USB bridge. Use **Re-scan health** (GUI) or re-run
the command (CLI) after attaching new media.

## The five states

| State | Meaning | What to do |
| --- | --- | --- |
| `GOOD` | No SMART warnings; counters and temperature normal. | Keep backups current. |
| `AGING` | Elevated usage, wear or temperature, but no failure indicators. | Keep a current backup; watch it. |
| `WARNING` | Reallocated sectors, CRC errors, high temperature or high wear. | Copy important data **now**. |
| `CRITICAL` | SMART self-test failed, pending/uncorrectable sectors, or media errors. | Stop using for critical data; clone/recover first. |
| `UNKNOWN` | SMART could not be read (permissions, USB bridge, virtual/optical device). | Run with root; try another enclosure; else rely on a surface scan. |

The grade is the **worst** finding, and the health score starts at 100 and
drops as findings accumulate. It is a conservative heuristic, not a
manufacturer warranty prediction.

## What is measured

| Signal | Source | Why it matters |
| --- | --- | --- |
| Overall SMART status | `smart_status.passed` | Firmware's own pass/fail |
| Reallocated sectors | attribute 5 | Sectors remapped after failure |
| Pending sectors | attribute 197 | Unstable sectors waiting for remap |
| Uncorrectable sectors | attribute 198 | Reads that could not be corrected |
| Interface CRC errors | attribute 199 | Cable/enclosure/controller problems |
| Spin retry count | attribute 10 | Mechanical spin-up trouble |
| Power-on hours | attributes 9 / NVMe log | **Usage age** in days/years |
| Power cycles | attribute 12 / NVMe log | Load history |
| Temperature | attributes 194 / NVMe log | Heat accelerates wear |
| NVMe wear | `percentage_used` | Endurance consumed |
| Bytes written | NVMe data units | Total write volume |

## Usage age vs calendar age

SMART exposes **power-on hours**, so SectorScope reports usage age precisely:

```
usage_years = power_on_hours / 8760
```

It does **not** invent a manufacture date. Calendar age is reported as unknown,
because no portable SMART field provides it. For an approximate calendar age,
check the drive label or the vendor's serial lookup.

Typical grading thresholds:

- HDD: aging at 20,000 h, warning at 40,000 h, critical at 60,000 h.
- SSD/NVMe: aging at 20,000 h, warning at 50,000 h, critical at 80,000 h.
- NVMe wear: aging at 50%, warning at 70–80%, critical at 90–100%.
- Temperature: aging at 50 °C, warning at 55 °C, critical at 65 °C.

These only nudge the grade; pending/uncorrectable sectors and a failed
self-assessment dominate.

## Removable media and USB bridges

- Many USB enclosures do **not** pass SMART through. The drive is then
  `UNKNOWN` even if it is healthy. Try a different bridge or a direct SATA
  connection.
- Some bridges need the `-d sat` translation, which SectorScope adds
  automatically for USB transports.
- SD cards and cheap USB sticks often have no SMART at all. For those, the
  **surface scan** is the meaningful health check: it finds unreadable or slow
  regions.
- Optical drives are enumerated, but usually do not expose health telemetry.

## Flash media (USB and SD)

USB sticks and SD cards get their own identity/age report rather than being
forced into a SMART-shaped answer:

```sh
sudo sectorscope-cli flash /dev/sdb
sudo sectorscope-cli flash --json
```

The **Health** tab also shows the transport, capacity, SD card identity and
manufacture date, and any wear counters the bridge exposes.

- **SD/MMC identity:** the kernel exposes the 16-byte CID, which contains the
  manufacturer, OEM, product name, serial and manufacture date. That date gives
  a real **calendar age**, unlike HDD/SSD SMART. A card about ten years old with
  no wear telemetry is graded `AGING`, not `GOOD`.
- **SD speed and capacity:** the CSD supplies the structure version, read/write
  block size, write-protect flags and the C_SIZE capacity (SDSC, SDHC/SDXC or
  SDUC). The 512-bit SD Status register supplies the speed class (Class
  2/4/6/10), UHS speed grade (U1/U3), video speed class (V6–V90) and
  allocation-unit size. These appear when the host exposes `csd`/`ssr` in
  sysfs; a reader that hides them simply shows the identity fields.
- **eMMC wear:** eMMC 5.0 and later expose `life_time` (two estimates in 10%
  bands: type A for SLC-area cells, type B for MLC/TLC cells) and
  `pre_eol_info` (reserved-block consumption). SectorScope reports the band
  midpoint (for example “about 85% used”) and grades 80%+ as `WARNING`, 90%+
  or PRE_EOL urgent as `CRITICAL`. `pre_eol_info` warning is `WARNING`.
- **USB bridge:** vendor/product IDs, manufacturer, product, serial and link
  speed come from the USB device directory that owns the mass-storage
  interface. This identifies the **bridge**, which is what usually answers
  SMART, not the flash controller behind it.
- **Wear:** `percentage_used`, media errors and bytes written are shown when
  `smartctl` can talk to the controller (some USB SSDs and NVMe bridges).
- **Limits:** cheap flash can fail with no warning. A surface scan remains the
  meaningful read test, and a separate verified backup remains the only real
  protection. Missing `life_time` on an eMMC is reported as a limitation, not
  as a failure.

The exact register bits, capacity formulas, speed-class codes and eMMC
lifetime bands are in [flash-telemetry.md](flash-telemetry.md).

## Permissions

On Linux, `smartctl` needs raw device access, so SMART is normally available
only as root:

```sh
sudo sectorscope
sudo sectorscope-cli health
```

In user mode the Health tab shows `UNKNOWN` with the exact reason (e.g.
`Permission denied`) and a hint to relaunch with `sudo`. Image files never
expose SMART, which is expected.

## CLI examples

```sh
# every physical disk and removable device
sudo sectorscope-cli health

# one target
sudo sectorscope-cli health /dev/sdb

# machine-readable
sudo sectorscope-cli health --json
```

Exit code is `1` when any drive is `WARNING` or `CRITICAL`, so it can gate a
backup script:

```sh
if ! sudo sectorscope-cli health >/tmp/health.txt; then
    echo "A drive needs attention:"; cat /tmp/health.txt
fi
```

Example table:

```
NAME     MEDIA          GRADE     SCORE     USAGE   TEMP  SUMMARY
sda      SSD            GOOD        100      1.2y    34C  Drive telemetry looks healthy
sdb      HDD / rem      WARNING      62      6.8y    41C  Drive needs attention; copy important data now
```

## Relationship to the surface scan

SMART predicts failure from the drive's internal logs. A surface scan proves
whether the platter/flash can actually be read today. They are complementary:

- `CRITICAL` SMART → do not scan for hours; **clone/recover first**.
- `GOOD` SMART but read errors during a scan → trust the scan, not the grade.
- `UNKNOWN` SMART → the scan is your best available health signal.

## From a grade to a diagnosis

A grade says *how* healthy the drive looks, not *why* data is unreadable. When
the question is "is this the disk, the cable or the filesystem?", run
`triage` and read [triage.md](triage.md). `history` shows whether counters such
as reallocated sectors or CRC errors are growing between runs.
