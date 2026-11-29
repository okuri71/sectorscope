# Flash telemetry: SD, eMMC and USB bridges

Flash media usually has no SMART. Instead, the kernel exposes the card's own
registers and the USB bridge's descriptors. SectorScope reads those, reports
what the hardware actually says, and marks the rest as unavailable. This page
is the field-level reference behind `sectorscope-cli flash` and the GUI
**Health** tab; [health.md](health.md) covers the grading model.

Nothing here writes to the card. The registers are read-only attributes in
sysfs.

## Where the data lives (Linux)

| Device | Path |
| --- | --- |
| SD card | `/sys/class/block/mmcblk0/device/` → `cid`, `csd`, `ssr`, `name`, `serial` |
| eMMC | `/sys/class/block/mmcblk0/device/` → `cid`, `name`, `date`, `manfid`, `serial`, `fwrev`, `life_time`, `pre_eol_info` |
| USB bridge | the USB device directory above the mass-storage interface → `idVendor`, `idProduct`, `manufacturer`, `product`, `serial`, `speed` |

`device` is a symlink; SectorScope canonicalizes it before walking up to the
USB device, so it finds the bridge rather than a SCSI target directory.

## SD CID (identity)

The CID is 128 bits, exposed as 32 hex characters, most significant bit first.
The kernel prints `raw_cid[0]` first, so the hex string order matches the
register bit order.

| Bits | Field | Meaning |
| --- | --- | --- |
| 127:120 | MID | Manufacturer ID |
| 119:112 | CBX | OEM/application ID |
| 111:104 | OID | OEM ID (two ASCII characters) |
| 103:64 | PNM | Product name (five ASCII characters) |
| 63:56 | PRV | Product revision |
| 55:24 | PSN | Serial number (bytes 9–12) |
| 19:12 | MDT year | Year minus 2000 |
| 11:8 | MDT month | 1–12 |
| 7:1 | CRC7 | Checksum |

For SD, the manufacture date is split across bytes 13–14: the year is the low
nibble of byte 13 followed by the high nibble of byte 14 (offset 2000), and
the month is the low nibble of byte 14. That gives a real calendar age, which
is why an old card with no wear telemetry is graded `AGING` rather than
`GOOD`.

eMMC uses the same 128-bit CID but the date year is an offset from 1997. The
kernel's `date` attribute already resolves it as `MM/YYYY`, so SectorScope uses
that instead of re-decoding the CID for eMMC.

## SD CSD (capacity, block size, write protect)

The CSD is also 128 bits / 32 hex characters. SectorScope decodes:

| Bits | Field | Use |
| --- | --- | --- |
| 127:126 | CSD_STRUCTURE | 0 = 1.0 (SDSC), 1 = 2.0 (SDHC/SDXC), 2 = 3.0 (SDUC) |
| 83:80 | READ_BL_LEN | Read block size = 2^value bytes |
| 73:62 | C_SIZE (v1) | Block count for SDSC |
| 69:48 | C_SIZE (v2) | 22-bit capacity in 512 KiB units |
| 75:48 | C_SIZE (v3) | 28-bit capacity in 512 KiB units |
| 49:47 | C_SIZE_MULT (v1) | Multiplier for SDSC |
| 25:22 | WRITE_BL_LEN | Write block size = 2^value bytes |
| 13 | PERM_WRITE_PROTECT | Permanent lock |
| 12 | TMP_WRITE_PROTECT | Temporary lock |

Capacity formulas:

- v1: `(C_SIZE + 1) × 2^(C_SIZE_MULT + 2) × 2^READ_BL_LEN` bytes.
- v2/v3: `(C_SIZE + 1) × 512 KiB`.

A write-protect bit is reported as a note; SectorScope does not attempt to
clear it.

## SD Status (SSR: speed class and allocation unit)

The SD Status register is 512 bits, exposed as 128 hex characters. The fields
SectorScope reads are:

| Bits | Field | Values reported |
| --- | --- | --- |
| 447:440 | SPEED_CLASS | Class 2 (1), Class 4 (2), Class 6 (3), Class 10 (4) |
| 431:428 | AU_SIZE | 16 KiB × 2^value; 0 = not defined |
| 399:396 | UHS_SPEED_GRADE | U1 = 10 MB/s (1), U3 = 30 MB/s (2) |
| 391:384 | VIDEO_SPEED_CLASS | V6/V10/V30/V60/V90 for values 1–5 |
| 313 | DISCARD_SUPPORT | 1 = supported |

Speed class is a *minimum sequential write* guarantee, not a measured speed.
A card can exceed it and still be class-rated; the rating is what the vendor
promises.

## eMMC lifetime and end-of-life

eMMC 5.0 and later store health in EXT_CSD bytes 267–269, which Linux exposes
as two sysfs attributes:

```sh
cat /sys/class/block/mmcblk0/device/life_time      # "0x01 0x03"
cat /sys/class/block/mmcblk0/device/pre_eol_info   # "0x01"
```

### `life_time`

Two values, type A and type B:

- **Type A** estimates wear of SLC-area eraseblocks.
- **Type B** estimates wear of MLC/TLC-area eraseblocks.

Each value is a 10% band:

| Raw | Meaning |
| --- | --- |
| `0x00` | Not defined |
| `0x01` | 0–10% used |
| `0x02` | 10–20% used |
| … | … |
| `0x0A` | 90–100% used |
| `0x0B` | Estimated lifetime exceeded |

SectorScope reports the band midpoint (for example `0x09` → “about 85% used”)
and grades the higher of the two estimates:

| Used | Grade contribution |
| --- | --- |
| under 50% | no penalty |
| 50%+ | `AGING` |
| 80%+ | `WARNING` |
| 90%+ or exceeded | `CRITICAL` |

### `pre_eol_info`

Reserved-block consumption:

| Raw | Meaning | Grade contribution |
| --- | --- | --- |
| `0x00` | Not defined | none |
| `0x01` | Normal, under 80% of reserved blocks used | none |
| `0x02` | Warning, 80% used | `WARNING` |
| `0x03` | Urgent, 90% used | `CRITICAL` |

When the reserved blocks are exhausted, many eMMC devices switch to
read-only. That is a device-protection behaviour, not a filesystem error.

If both eMMC telemetry attributes are missing, the report says so; the kernel
only provides them on eMMC 5.0 and later.

## USB bridges

A USB mass-storage device is two things: the bridge chip and the flash behind
it. `smartctl` often reaches only the bridge firmware, which may return no
telemetry or bridge-specific values. SectorScope reports the bridge identity
from the USB device directory:

- `idVendor` and `idProduct` (for example `0781:5583`),
- `manufacturer`, `product`, `serial`,
- `speed` in Mb/s (480 = USB 2.0, 5000 = USB 3.x 5 Gb/s, 10000 = 10 Gb/s).

That distinguishes “this reader has no SMART” from “this flash is failing”.
It is also why a healthy card in a cheap reader can be `UNKNOWN` while still
being fully scannable.

## How to read it

```sh
sectorscope-cli flash                 # every physical drive, flash detail expanded
sectorscope-cli flash /dev/mmcblk0    # one target
sectorscope-cli flash --json          # machine-readable FlashHealth array
```

The GUI **Health** tab shows the same fields in each flash card: transport,
capacity, SD identity and date, CSD capacity, speed class, eMMC lifetime and
PRE_EOL, USB bridge ID, plus any SMART wear counters the bridge passes through.

Useful cross-checks on a Linux host:

```sh
lsblk -o NAME,TRAN,RM,ROTA,SIZE,MODEL,SERIAL
cat /sys/class/block/mmcblk0/device/{cid,csd,ssr} 2>/dev/null
sudo mmc extcsd read /dev/mmcblk0 | grep -E 'LIFE_TIME|PRE_EOL'
sudo smartctl -a -d sat /dev/sdb
```

`csd`/`ssr` are only present when the host controller exposes them; absence is
not an error and does not change the read path.

## Limits

- Register values are vendor-declared, not measured. A card can fail well
  before its wear estimate reaches 100%.
- A USB bridge can hide or fake SMART. Treat bridge telemetry as indicative.
- eMMC lifetime estimates do not exist before eMMC 5.0.
- Calendar age is not wear. An unused ten-year-old card can be electrically
  fine, and a two-year-old card can be worn out.
- The meaningful read test remains a **surface scan**, and the only real
  protection is a separate, verified backup.

## Sources

- SD Specifications, Part 1: Physical Layer Simplified Specification (CID,
  CSD, SD Status register layouts).
- JEDEC eMMC Electrical Standard 5.x (EXT_CSD `DEVICE_LIFE_TIME_EST_TYP_A/B`
  and `PRE_EOL_INFO`).
- Linux `drivers/mmc/core/mmc.c` and `sd.c` for the sysfs attribute names and
  value formats.
