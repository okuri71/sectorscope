# Testing

SectorScope is tested at three levels. None of them require a real disk or
root, which keeps the suite safe to run anywhere.

## 1. Unit tests (core)

```sh
cargo test -p sectorscope-core
```

Current coverage (55 tests, all passing):

| Area | Tests |
| --- | --- |
| Formatting | decimal/IEC sizes, duration, shell escaping |
| Device | target kind labels |
| SMART | attribute raw-string parsing, failed SMART → critical, pending sectors → critical |
| Filesystem | read-only vs repair plans, exact-confirmation enforcement, missing target safety |
| Safety | confirmation string must match exactly |
| Scan | aligned buffer, full image scan, resumed scan skips completed tiles |
| Carve | type-list parsing, end-to-end PNG survey + extraction + manifest |
| Progress | EWMA rate, ETA, completion, stall detection, stage weighting |
| Triage | media vs filesystem vs transport scoring, split evidence, missing evidence |
| History | JSONL round-trip, growth warnings, corrupt-line tolerance |
| Space | margin/rounding, shortfall, FAT32 4 GiB blocker, nearest existing parent |
| Image | byte-for-byte copy, preflight, destination guard, fast-skip zeros, resume offset, rate limit |

These run against temporary images under `tempfile`. No device is touched.

## 2. CLI self-test (end-to-end)

```sh
cargo run -q -p sectorscope-cli -- selftest
```

It creates a temporary image containing a valid PNG, then:

1. scans it and asserts zero errors;
2. surveys it and asserts exactly one complete PNG candidate;
3. extracts it and asserts the file and manifest exist;
4. removes the temporary directory.

Expected output:

```
Selftest image: /tmp/.../selftest.img (8.83 KB)
Scan OK: 8.83 KB read, 0 errors
Survey OK: 1 complete candidate(s), estimated payload 641 B
Extract OK: /tmp/.../000001_png_000000004096.png (641 B), manifest ...
Selftest passed.
```

## 3. Image check

Imaging is safe to exercise on a file, and the map is the important output:

```sh
head -c 8388608 /dev/urandom > /tmp/src.img
sectorscope-cli image /tmp/src.img -o /tmp/out.img --dry-run
sectorscope-cli image /tmp/src.img -o /tmp/out.img --rate 40MiB
cmp /tmp/src.img /tmp/out.img
sectorscope-cli image /tmp/src.img -o /tmp/out.img      # already complete
```

Verify that:

- the dry run prints required and available space and writes nothing,
- an 8 MiB copy matches `cmp` byte for byte,
- the map reports `completed: true` and `resume_offset` equals the size,
- editing `resume_offset` to half and re-running copies only the second half,
- pointing the destination at a full filesystem exits `3` and creates no file.

## 4. Health sweep check

The health feature is read-only and needs no writes:

```sh
sectorscope-cli health          # user mode: shows UNKNOWN + permission reason
sudo sectorscope-cli health     # root: real SMART grades
sectorscope-cli health --json   # machine-readable array
```

Verify that:

- each physical disk appears once (partitions are rolled up),
- removable media is included,
- an unreadable drive reports the exact reason instead of a blank grade,
- exit code is `1` when any drive is `WARNING`/`CRITICAL`.

## 5. Manual GUI check (X11)

```sh
WINIT_UNIX_BACKEND=x11 ./target/debug/sectorscope
```

Verify:

- Device list populates and a target is auto-selected.
- Overview shows identity, geometry, health and filesystem panels.
- Surface scan tab: start a scan on an image file, confirm the progress bar
  moves, the percentage updates, and the current tile pulses.
- Recovery tab: survey an image with a known PNG/JPEG, confirm the per-type
  table and space estimate.
- Hex/ASCII tab: open an image, confirm bytes and the ASCII gutter, then use
  Start/Prev/Next/End and change bytes-per-line; the offset field and dump must
  stay in sync.
- Check/repair tab: confirm the read-only plan is shown and the repair button
  stays disabled until the confirmation string matches.
- Triage tab: run it on an image, confirm the verdict card, confidence, scores,
  evidence rows and the trend/history panel render. With no scan/check the
  verdict should be `INCONCLUSIVE`, not `GOOD`.
- Global progress strip: start a scan and a triage run, confirm the strip shows
  stage, percent, rate, ETA and elapsed, and that stray results do not leave a
  phantom bar.
- Log tab records each action.

A screenshot can be captured with:

```sh
import -window "$(xdotool search --name SectorScope | head -1)" shot.png
```

## Testing on a real device (careful)

If you want to exercise SMART or raw I/O for real:

- Use a **spare** drive, not your system disk.
- Prefer an image file for anything that writes.
- For SMART/permission checks, `sectorscope-cli info /dev/sdX` as root is
  enough; it is read-only.
- Never test repair on a drive you care about.

## CI suggestion

A minimal pipeline:

```yaml
steps:
  - run: cargo fmt --check
  - run: cargo clippy -- -D warnings
  - run: cargo test -p sectorscope-core
  - run: cargo run -q -p sectorscope-cli -- selftest
  - run: cargo build --release
```

The GUI build needs X11/GL headers; cache the Rust toolchain and `target/`.
