# Handoff — SectorScope

Written 2026-11-29 for the next agent (opencode). The repo is at
`sectorscope` (the `project-root` path in the brief is
root-owned; do not try to create it).

## Where the project stands

| Milestone | State |
| --- | --- |
| M0 progress model + git/tag | Done — tags `v0.1`, `m5`, `m6`, `m6b`, `m7a` |
| M1 triage + history | Done |
| M2 image-first acquisition | Done |
| M3 FAT12/16/32 salvage + space gate + export/verify | Done |
| M4 partition forensics + bad-sector→file impact | Done |
| M5 verify UI + contact sheet + evidence bundle | Done |
| M6 exFAT, ext4, ext4 orphan preview, NTFS preview/export | Done |
| M7 in-place re-link + undo | **Partial — FAT12/16/32 done; exFAT and GUI card remain** |
| M8 flash health / HFS+ / Windows / macOS | Not started |

Latest commits: `M7: in-place FAT re-link with undo` (tag `m7a`), then
`017ee67` M6 NTFS (tag `m6b`), `b5260d9` ext4 orphan preview, `6a9961c`
exFAT + ext4. Working tree is clean. **90 core tests pass.**

## Read these first

- `docs/requirements.md` — requirement → code map and honest gaps.
- `docs/architecture.md` — module layout and data flows.
- `docs/fat-salvage.md` — export-first pipeline for FAT/exFAT/ext4/NTFS.
- `docs/relink.md` — the M7 design: gates, journal, limits.
- `docs/testing.md` — every feature exercised without root.
- `crates/core/src/relink.rs` — newest module; FAT planner, journal, apply, undo.
- `crates/core/src/fat.rs` — `SalvagePlan`/`FatEntry`/`FatInfo`, export/verify.
- `crates/core/src/safety.rs` — existing repair gates.
- `crates/core/src/ext4.rs`, `crates/core/src/ntfs.rs` — other readers.

## Verify the current state

```sh
cd sectorscope
cargo test -p sectorscope-core          # 90 passed
cargo check --workspace                 # GUI included
cargo build -p sectorscope-cli
./target/debug/sectorscope-cli selftest
```

Re-link rehearsal (no root, no mounting):

```sh
R=/tmp/relinktest; rm -rf "$R"; mkdir -p "$R"
head -c 600 /dev/urandom > "$R/hello.bin"
head -c 100 /dev/urandom > "$R/gone.bin"
mformat -C -i "$R/fat.img" -t 128 -h 4 -n 32 -v RELINK -c 1 ::
mcopy -i "$R/fat.img" "$R/hello.bin" ::HELLO.TXT
mcopy -i "$R/fat.img" "$R/gone.bin" ::GONE.BIN
mdel -i "$R/fat.img" ::GONE.BIN
cp "$R/fat.img" "$R/fat.orig"
sectorscope-cli salvage "$R/fat.img" --dest "$R/out" --export
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json"
cmp "$R/fat.img" "$R/fat.orig"                       # dry run changed nothing
sectorscope-cli relink "$R/fat.img" --manifest "$R/out/sectorscope-fat-manifest.json" \
    --apply --i-have-a-backup --confirm "REPAIR $R/fat.img"
mdir -i "$R/fat.img" ::                             # _ONE.BIN is back
mcopy -i "$R/fat.img" ::_ONE.BIN "$R/recovered.bin"
cmp "$R/gone.bin" "$R/recovered.bin"
sectorscope-cli undo "$R/fat.img" --journal "$R/out/sectorscope-relink-journal.json"
cmp "$R/fat.img" "$R/fat.orig"                       # byte-identical undo
```

Real ext4 and NTFS recipes are in `docs/testing.md` sections 5 and 6.

## Remaining M7 work

### 1. exFAT re-link (core slice)

`relink::prepare` currently returns `Unsupported` for exFAT. Implement it in
`crates/core/src/relink.rs` by branching on `info.kind == FatKind::Exfat`
before the FAT-only code:

- **Find the allocation bitmap.** exFAT stores a `0x81` system entry in the
  root directory whose first cluster is the bitmap start. Scan the root
  directory entry-set chain (the FAT has those clusters) to locate it. The
  bitmap is indexed by `cluster - 2`, one bit per cluster.
- **Choose the name form.** exFAT names are UTF-16 and can use the full name,
  unlike the FAT 8.3 fallback: primary `0x85`, stream `0xC0` (name length at
  0x03, first cluster at 0x14, data length at 0x18, flags at 0x01 bit 0x02 =
  `NoFatChain`), then one `0xC1` per 15 UTF-16 code units. Entry sets occupy a
  contiguous run of free 32-byte slots in the root directory chain.
- **Allocation.** For a contiguous run set `NoFatChain` and mark every cluster
  in the bitmap. For fragmented runs, write FAT links and clear `NoFatChain`.
  Refuse any cluster already marked used by someone else.
- **Writes to journal:** bitmap sectors, FAT sectors (fragmented case) and the
  new entry-set slots. Everything else stays unchanged.
- Reuse the journal, gates, read-back and undo code unchanged; `undo` already
  restores arbitrary sectors.
- **Tests:** the exFAT builder lives at the bottom of `crates/core/src/fat.rs`
  tests (`build_exfat`); either copy a minimal version into `relink.rs` tests or
  lift a small shared test helper. Cover: dry-run no writes, apply restores the
  file, bitmap bits set, undo byte-identical, a used cluster blocks the
  candidate.
- **Docs:** extend `docs/relink.md` and change requirement 42 to Done once
  exFAT works; update `docs/testing.md` and this file.

### 2. GUI card

Add a **Re-link (dangerous)** card in the Filesystem salvage tab after the
export result. It must show the dry-run plan and never auto-apply. Require the
same typed `REPAIR <device>` confirmation and a backup checkbox; keep the
button disabled until both match. Use `relink::prepare`/`apply` and surface
blockers. Add an **Undo** button that runs `relink::undo` on the journal path.
GUI verification is via Xvfb only (`DISPLAY=:99`).

### 3. Finish and tag

When both slices pass: update README/docs/HANDOFF, commit as
`M7: in-place FAT/exFAT re-link with undo`, tag `m7` (leave `m7a` in place).

## After M7: M8

- Flash-media health (USB/SD wear, erase counts, life estimates).
- HFS+ catalog preview (no rebuild).
- Windows/macOS backends; keep Linux-first documentation.
- Nothing here should weaken the read-only default.

## Hard rules and environment constraints

- **Never write to the source by default.** Reads are read-only; exports write
  only to `--dest`. `relink --apply` and `undo` are the single gated exception.
- **Never mount images.** All testing uses images plus `mkfs.*`, `debugfs`,
  `mtools`, `ntfs*` userspace tools. Never run `sudo` — no passwordless sudo.
- **Do not test on the real display** (locked). `Xvfb :99` is available.
- **`cargo fmt`/`clippy` are not installed.** Do not claim them; say so.
- CLI exit codes: `0` ok, `1` nothing to do/incomplete, `2` runtime, `3` space
  refusal, `4` finder no-match, `130` cancelled.
- `verify_export` counts skipped files in `checked` but not `ok`.
- Sparse holes are `ClusterRun { start: 0, count }`; export writes zeros and
  `impact` skips them.
- New manifest fields must be `#[serde(default)]` to keep older reports
  readable.
- Re-link limits are deliberate: root directory only, no LFN for FAT, partial
  files truncated, no cluster stealing, no NTFS/ext4 writes.

## Definition of done for the next session

- `cargo test -p sectorscope-core` green (new total ≥ 95).
- `cargo check --workspace` green.
- exFAT re-link dry-run/apply/undo demonstrated on a synthetic image with
  `cmp` proving the undo is byte-exact.
- Docs and `HANDOFF.md` updated; commit made and tagged `m7`.
