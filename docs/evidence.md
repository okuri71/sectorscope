# Verification, evidence bundles and contact sheets

Recovery is not finished when bytes reach a destination. SectorScope adds three
read-only steps so the result can be trusted later:

1. re-check the exported tree against its manifest;
2. collect the reports into one checksummed bundle;
3. preview recovered images as a contact sheet.

None of them writes to the source.

## Re-verify an exported tree

```sh
sectorscope-cli verify ~/salvage/sectorscope-fat-manifest.json
sectorscope-cli verify ~/salvage/sectorscope-fat-manifest.json --report verify.json --json
```

The command reads the manifest, opens every file it names, and compares the
size and CRC32 recorded at export time. It reports:

| Status | Meaning |
| --- | --- |
| `ok` | Size and CRC32 match the manifest |
| `mismatch` | The file exists but its bytes changed |
| `missing` | The file named in the manifest is gone |
| `failed` | The file exists but cannot be read |
| `skipped` | The manifest marked this entry as skipped |

Exit code `1` means at least one file is not `ok`. A mismatch can mean media
rot in the export, a faulty copy to another disk, or a deliberate edit; the
matter is reported, not "fixed".

The GUI exposes the same check as **Filesystem salvage → Export result →
Re-verify export**. The table lists every non-ok file with its expected size, CRC and
path.

Like the export itself, verification never needs the damaged source. Copy the
export to a new disk and verify it there.

## Evidence bundle

```sh
sectorscope-cli evidence /dev/sdb1 --dest ~/case-01 \
    --scan scan.json \
    --image-map disk.img.map.json \
    --partitions partitions.json \
    --salvage-plan salvage-plan.json \
    --salvage-manifest ~/salvage/sectorscope-fat-manifest.json \
    --impact impact.json \
    --verify verify.json \
    --smart smart.json
```

Every `--` option accepts more than one file. Use `--extra` for anything else.
The folder receives:

```text
case-01/
├── README.md                        # human summary and artifact table
├── sectorscope-evidence.json        # machine-readable index
├── scan-scan.json
├── image-map-disk.img.map.json
├── partitions-partitions.json
├── salvage-plan-salvage-plan.json
├── salvage-manifest-sectorscope-fat-manifest.json
├── impact-impact.json
├── verify-verify.json
└── smart-smart.json
```

Names are prefixed by artifact kind and sanitised. A name collision gets a
`-2`, `-3`, … suffix instead of overwriting. Each file is copied through a
`.part` name, flushed with `fsync`, and renamed, so an interrupted collection
cannot leave a half-written artifact. The index and README are written last.

The index records the source path, byte count and CRC32 of every copy. CRC32
describes the copy in the bundle, not the original location. Missing sources
are warnings, not a fatal error, so one stale path cannot lose the rest.

Exit code `1` means the bundle was written but at least one requested artifact
was missing; exit `0` means every requested artifact was present.

In the GUI, **Forensics → Evidence bundle** collects whatever exists in the
current session: the last scan (saved report or in-memory JSON), the target's
`.map.json`, the partition and impact reports, the salvage plan/manifest, the
verification report and the SMART snapshot. In-memory reports are written into
the folder first, then indexed in place.

## Contact sheet

After extracting files, the **Recovery** tab offers **Load thumbnails**. It
decodes up to 120 recovered JPEG, PNG and GIF files at thumbnail size and
shows each one with its recovered name, size and destination path. Files over
64 MiB are skipped to keep memory bounded; undecodable files are ignored rather
than failing the sheet.

This reads only the recovered copies. It is a quick way to spot whether the
carver produced real images or fragments before opening hundreds of files.

## Why this belongs in the evidence trail

An exported tree without its scan, map, partition table, plan and impact report
is hard to interpret months later. The bundle keeps those descriptions next to
the data, with checksums that expose silent corruption. The recommended order is
described in [forensics.md](forensics.md) and
[fat-salvage.md](fat-salvage.md).
