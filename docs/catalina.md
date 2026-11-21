# macOS Catalina 10.15 notes

The brief asked for an extra version that runs on Catalina (10.15). This page
records what that actually requires and the recommended path.

## Why a separate build is needed

Catalina is the last macOS that runs 32-bit apps and the first with strict
notarisation and a read-only system volume. For a Rust GUI:

- Current `eframe`/`winit` releases assume newer SDKs and APIs than 10.15 may
  provide.
- A Rust toolchain that still targets 10.15 (deployment target
  `x86_64-apple-darwin` with `MACOSX_DEPLOYMENT_TARGET=10.15`) is required.
- The app must be code-signed and notarised to run without Gatekeeper warnings
  on a stock Catalina machine.

So "Catalina support" means **pinning older dependency versions and building
with an explicit deployment target**, not just recompiling the Linux code.

## Recommended approach

1. **Freeze the core, not the GUI.** The recovery/scan/SMART core is portable
   and does not depend on GUI APIs. Build a Catalina-compatible CLI first:

   ```sh
   rustup target add x86_64-apple-darwin
   MACOSX_DEPLOYMENT_TARGET=10.15 \
     cargo build --release -p sectorscope-cli --target x86_64-apple-darwin
   ```

   The CLI has a much smaller surface and is the right first deliverable for a
   legacy OS.

2. **Pin the GUI dependencies.** Choose the newest `eframe`/`winit` pair whose
   `rust-version` and macOS APIs still work on 10.15, and record the exact
   versions in a `Cargo.catalina.lock` or a dedicated branch. Do not assume the
   workspace's current `eframe 0.31.1` works on 10.15 without testing.

3. **Use raw device paths.** On macOS, read `/dev/rdiskN` (character device,
   unbuffered) rather than `/dev/diskN`. Enumeration via
   `diskutil list -plist` and `diskutil info -plist`.

4. **Handle TCC / Full Disk Access.** Catalina requires the user to grant Full
   Disk Access to terminal/apps that read raw disks. Document this in the
   installer; the app cannot grant it to itself.

5. **Sign and notarise.** Catalina enforces notarisation for downloaded apps.
   Ad-hoc signing is enough for local use but not for distribution.

## What is implemented today

- The portable core compiles on any Rust-supported macOS.
- Raw-device enumeration and mount detection are **not yet implemented** for
  macOS; they are roadmap items (see [platforms.md](platforms.md)).
- There is no Catalina-specific branch or CI runner yet.

## Honest status

**Catalina is documented and planned, not shipped.** A Catalina build is a
realistic follow-up because the hard part (portable carving/scanning) is done;
the remaining work is the macOS raw-I/O shim, an older dependency pin, and
signing.

## Suggested milestone for Catalina

1. macOS CLI with `diskutil` enumeration + `/dev/rdiskN` reads.
2. Verified `scan` and `recover` on a Catalina VM with a USB image.
3. Optional GUI on a pinned `eframe`, signed and notarised.
4. Document Full Disk Access and the deployment-target build command.
