# Triage: media, transport or filesystem?

"Damaged" is not one failure. A drive can be physically dying, the cable can be
corrupting data, or the filesystem can be inconsistent on perfectly readable
media. The right next step is different in each case, so SectorScope tries to
separate them before recommending anything.

## The three layers

| Layer | Question it answers | Evidence |
| --- | --- | --- |
| Firmware / media | Are the platters or NAND still reliable? | SMART, raw sector reads |
| Transport | Is data being mangled between the drive and the host? | Interface CRC counters, behaviour on another port |
| Filesystem | Are the on-disk structures consistent? | Read-only `fsck` |

The key trick is that **raw reads bypass the filesystem** and **fsck ignores bad
sectors**. Run both and compare where the damage is.

## Verdicts

| Verdict | Meaning | Next step |
| --- | --- | --- |
| `HARDWARE / MEDIA` | Pending, reallocated, uncorrectable or NVMe media errors; or raw reads failed | Stop writing. Image the drive before any repair. |
| `SOFTWARE / FILESYSTEM` | Raw reads are clean but the filesystem check found inconsistent metadata | Repair the filesystem, or rebuild the directory from a verified export. |
| `TRANSPORT / CABLE` | Interface CRC errors without media evidence | Retest on a direct SATA connection or another enclosure. |
| `INCONCLUSIVE` | Missing or split evidence | Add a surface scan and a read-only check. |

Confidence is reported as `high`, `medium` or `low`. Two close hypotheses are
deliberately reported as `INCONCLUSIVE` rather than picking a winner.

## Decision rules

- Raw read errors are media or transport evidence. They are never "just a
  filesystem problem".
- A filesystem error on a volume with raw read errors is treated as collateral
  damage and does not outvote the media evidence.
- CRC growth alone points at the cable, enclosure or USB bridge.
- A completed raw scan with zero errors is strong evidence that filesystem
  inconsistency is *not* caused by unreadable media.
- Nothing at all is `INCONCLUSIVE`, not `GOOD`.

## Usage

```sh
# SMART plus the last scan report
sudo sectorscope-cli triage /dev/sdb --scan-report scan.json

# Full evidence: SMART, a fresh surface scan, and a read-only check
sudo sectorscope-cli triage /dev/sdb --scan --check
```

In the GUI, the **Triage** tab collects the same evidence in the background and
shows the scores and the individual reasons. Run a surface scan first so the tab
can reuse its report.

Exit status: `1` for `HARDWARE`, `SOFTWARE` or `TRANSPORT`; `0` for
`INCONCLUSIVE`.

## Trend history

A single snapshot cannot answer "is it dying?". Every `health`, `scan` and
`triage` run appends a sample to a per-target JSON Lines file under
`~/.local/share/sectorscope/history/`. The triage result includes growth
warnings when counters move:

- pending, uncorrectable or NVMe media errors growing → `critical`
- reallocated sectors, CRC errors or spin retries growing → `warning`
- health score dropping by ten points or more → `warning`
- peak temperature at or above 60 °C → `warning`

```sh
sectorscope-cli history /dev/sdb
```

One reallocated sector on an old drive is normal. Ten more this week is not.
