# Recovery: filetypes, estimates, limits

## What "recovery" means here

SectorScope performs **signature-based, contiguous carving**. It does not read
the filesystem's deleted-file index (that requires per-filesystem metadata
parsing). Instead it reads the raw byte stream and looks for known headers,
then searches forward for a matching footer.

```
[ header ............ payload ............ footer ]
        └──────── one contiguous file ────────┘
```

This works on any filesystem, including destroyed ones, because it depends only
on the bytes. Its limitation is fragmentation: if a file's blocks are not
adjacent on disk, carving stops at the first gap.

## Supported types

| Type | Start signature | End signature | Default cap | Notes |
| --- | --- | --- | --- | --- |
| JPEG | `FF D8 FF` + valid marker | `FF D9` | 256 MiB | Photos, many cameras |
| PNG | `89 50 4E 47 0D 0A 1A 0A` + `IHDR` | `IEND` CRC | 512 MiB | Screenshots, exports |
| PDF | `%PDF-` | `%%EOF` | 1 GiB | Documents |
| ZIP / OOXML | `PK 03 04` | `PK 05 06` (EOCD) | 4 GiB | `.zip`, `.docx`, `.xlsx`, `.pptx` |
| GIF | `GIF87a` / `GIF89a` | `3B` | 128 MiB | Animations, images |

Aliases accepted by `--types`: `jpg`→jpeg, `docx`/`xlsx`/`pptx`→zip.

These five cover the majority of accidental-deletion cases (photos, documents,
archives). More types can be added in `carve::FileKind` without changing the
engine.

## Complete vs unclosed candidates

- **Complete** — both a valid header and the type's end marker were found
  within the size cap. These are the default extraction set.
- **Unclosed** — a valid header was found but no end marker within the cap or
  before end-of-device. Likely truncated, fragmented, or a false positive.

The survey reports both counts and byte totals separately. `--salvage-truncated`
adds unclosed candidates to extraction; they may be partially usable, e.g. a
JPEG that still opens or a PDF that fails near the end.

## Space estimate

The estimate is deliberately conservative:

```
required = payload + 5% + 1 MiB
```

- **payload** — sum of the sizes of the candidates that would be extracted
  (complete only, or complete + unclosed in salvage mode).
- **+5%** — filesystem overhead, block rounding, manifest and small metadata.
- **+1 MiB** — fixed headroom for the manifest and small files.

The survey prints three numbers:

| Field | Meaning |
| --- | --- |
| `complete_bytes` | Bytes of complete candidates |
| `required_bytes` | Space needed for complete extraction |
| `required_with_truncated_bytes` | Space needed if salvaging unclosed too |

`free_bytes` at the destination is compared and a shortfall is reported before
any write.

## False positives and validation

A three-byte header alone is weak. Each type has a validator:

- **JPEG** requires the marker byte after `FF D8 FF` to be ≥ `C0`.
- **PNG** requires `IHDR` at offset 12–16.
- **ZIP** must start with a local-file header `PK 03 04`.
- **GIF/PDF** require their full fixed prefix.

Candidates smaller than `--min-size` (default 512 B) are dropped.

## Extraction guarantees

- Files are created with `create_new`, so an existing file is never overwritten.
- Names encode order, type and source offset:
  `000123_jpeg_000000045678.jpg`.
- A failed candidate is deleted from the destination and recorded in
  `failures[]`; it is not left as a misleading partial file.
- A manifest (`sectorscope-recovery-manifest.json`) records target, options,
  every recovered file, every failure, bytes written, and free space before/
  after.

## Limits you should know

1. **Fragmentation** — non-contiguous files are truncated at the first gap.
2. **Overwriting** — sectors reused by newer files cannot be recovered; there
   is no signal to distinguish them.
3. **Encryption** — LUKS/BitLocker/file-level encryption produce no plaintext
   signatures. Unlock first or carve the decrypted mapper.
4. **Compression** — compressed filesystems/archives hide inner signatures;
   only the outer container is found.
5. **Large files** — files above a type's cap are reported unclosed unless the
   cap is raised with `--max-size` (still bounded by the type maximum).
6. **Speed** — surveying reads the whole device once. A 1 TB HDD at 150 MB/s
   takes roughly two hours; the progress bar and ETA reflect actual speed.

## Recommended workflow

1. Stop using the source device immediately (every write risks the data).
2. Clone the device if possible (`ddrescue` is ideal) and carve the clone.
3. Survey first — it is free of writes — and read the space estimate.
4. Extract to a **different physical disk**.
5. Verify the recovered files before considering the source reusable.
6. If a file matters, try a filesystem-aware tool (e.g. `testdisk`,
   `photorec`) as a second opinion; different methods recover different files.
