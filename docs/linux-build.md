# Linux build and packaging

## Supported environment

Tested on Kali GNU/Linux Rolling (kernel 7.x) with Rust 1.97.1. The workspace
declares `rust-version = "1.81"`, so any current stable toolchain should build
it.

```sh
rustc --version
cargo --version
```

## System packages

Debian/Ubuntu/Kali:

```sh
sudo apt update
sudo apt install -y \
    build-essential pkg-config \
    libx11-dev libgl1-mesa-dev libxkbcommon-dev \
    libwayland-dev \
    smartmontools util-linux \
    e2fsprogs dosfstools exfatprogs ntfs-3g xfsprogs btrfs-progs \
    f2fs-tools hfsprogs
```

Fedora:

```sh
sudo dnf install gcc pkg-config libX11-devel mesa-libGL-devel \
    libxkbcommon-devel wayland-devel smartmontools util-linux e2fsprogs \
    dosfstools exfatprogs ntfs-3g xfsprogs btrfs-progs f2fs-tools hfsplus-tools
```

The GUI needs X11 or Wayland client libraries at build time (`eframe` with the
`glow` backend). Headless machines can build/run the CLI only.

## Build

```sh
cd sectorscope
cargo build --release
```

Artifacts:

```
target/release/sectorscope       # GUI
target/release/sectorscope-cli   # CLI
```

The release profile is thin-LTO, one codegen unit, stripped symbols — a good
balance of size and scan throughput.

## Run

GUI:

```sh
sudo ./target/release/sectorscope
# Wayland session:
./target/release/sectorscope
# Force X11 if autodetection misbehaves:
WINIT_UNIX_BACKEND=x11 ./target/release/sectorscope
```

CLI:

```sh
sudo ./target/release/sectorscope-cli devices
```

## Privileges

Raw block devices need root on Linux. Two supported patterns:

1. **Run the whole app under `sudo`.** Simplest; the GUI shows a `root` badge.
2. **Image-first workflow.** Image the device with `ddrescue` as root, then run
   SectorScope unprivileged against the image file. This is the safest pattern
   for forensic work and for demoing the GUI.

A future privileged helper (polkit) is on the roadmap so the GUI can request
only the specific raw-read operation.

### udev note

If you want a non-root user to read a specific device, the standard approach is
a udev rule granting a group read access. SectorScope does not install such
rules automatically; doing so silently would weaken the safety model.

## Data locations

| Item | Default |
| --- | --- |
| Reports | `~/.local/share/sectorscope/reports` |
| Override | `SECTORSCOPE_DATA_DIR=/some/dir` |
| Recovery default destination | `~/sectorscope-recovery` |

## Install (manual)

```sh
sudo install -m755 target/release/sectorscope-cli /usr/local/bin/
sudo install -m755 target/release/sectorscope     /usr/local/bin/
```

Desktop entry (optional), save as
`~/.local/share/applications/sectorscope.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=SectorScope
Comment=Read-only disk triage, surface scan and recovery
Exec=pkexec /usr/local/bin/sectorscope
Icon=drive-harddisk
Terminal=false
Categories=System;Utility;
```

`pkexec` prompts for privileges; without it, launch from a terminal with
`sudo`.

## Running tests

```sh
cargo test -p sectorscope-core
cargo run -q -p sectorscope-cli -- selftest
```

The self-test uses `/tmp` and needs no root. See [testing.md](testing.md).

## Troubleshooting

| Symptom | Cause | Fix |
| --- | --- | --- |
| `Permission denied` opening `/dev/sdX` | Not root | Use `sudo` or an image file |
| SMART unavailable | Not root, USB bridge hides it, or `smartmontools` missing | Install `smartmontools`; try another enclosure; some USB bridges need `-d sat` |
| `O_DIRECT was rejected` | USB bridge or filesystem | Harmless; buffered fallback is automatic |
| GUI window does not appear | No X11/Wayland or wrong backend | Set `WINIT_UNIX_BACKEND=x11`; check `DISPLAY` |
| `Tool missing: install …` | fsck tool absent | Install the package named in the message |
| Build fails on `gl`/`x11` | Missing dev headers | Install the packages above |
