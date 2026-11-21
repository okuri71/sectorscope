# Recovering media attached to another PC on the same network

**Short answer: yes — but only if you can read the remote *block device*, not
just a shared folder.** The rest of this page explains why and gives concrete,
safe methods.

## Why a network share is not enough

SMB/CIFS (Windows shares, Samba) and NFS expose a **filesystem**, not a disk:

- They show live files and directories only.
- Deleted files are already removed from the remote filesystem's index.
- Unallocated sectors — where carved data lives — are not addressable at all.
- The remote OS may be actively writing, changing the evidence.

So `\\PC\share` or `nfs://pc/export` cannot support SectorScope's raw survey.
You would be recovering only from a copy of the live files, which is a backup,
not recovery.

What you need is a way to read the remote **block device** (e.g. `/dev/sdb` on
Linux, `\\.\PhysicalDrive2` on Windows, `/dev/rdisk2` on macOS) over the
network, read-only.

## Option A — read-only NBD over SSH (recommended)

Network Block Device is a Linux kernel feature that maps a remote block device
to a local one. With `nbdkit` on the remote machine and an SSH tunnel, the
traffic is authenticated and encrypted.

### On the remote machine (the one with the drive)

Install `nbdkit`:

```sh
sudo apt install nbdkit nbdkit-plugin-ssh   # Debian/Ubuntu/Kali
```

Expose the device read-only, reachable only on localhost:

```sh
sudo nbdkit --readonly --bind 127.0.0.1 --port 10809 \
     file /dev/sdb
```

If the remote is Windows, use a Linux live environment with `nbdkit`, or expose
the physical drive from WSL2 only if it is not mounted by Windows (Windows locks
the volume). The reliable route for Windows media is a Linux live USB on the
remote machine.

### On your machine

Forward the port over SSH and attach a local NBD device:

```sh
ssh -N -L 10809:127.0.0.1:10809 user@remote-pc

sudo modprobe nbd max_part=16
sudo nbd-client 127.0.0.1 10809 /dev/nbd0
```

Now `/dev/nbd0` is the remote drive, read-only. Use SectorScope on it exactly
as if it were local:

```sh
sudo sectorscope-cli info /dev/nbd0
sudo sectorscope-cli scan /dev/nbd0 --report remote-scan.json
sudo sectorscope-cli recover /dev/nbd0 --dest /mnt/local-backup/remote \
     --types jpeg,png,pdf
```

**Important:** do not write to `/dev/nbd0`. `nbdkit --readonly` enforces this,
and SectorScope opens sources read-only anyway. Detach when done:

```sh
sudo nbd-client -d /dev/nbd0
```

### Why this is the best option

- Reads unallocated sectors, so deleted-file recovery works.
- Authenticated and encrypted by SSH.
- `--readonly` is enforced by the remote exporter, not just by good manners.
- No need to physically remove the drive.

### Requirements

- Remote machine runs Linux (or a Linux live environment).
- SSH access to the remote machine.
- `nbd` kernel module on the local machine (`modprobe nbd`).
- The remote drive must not be mounted read-write while scanning. Ideally
  unmount it first; at minimum, expect some inconsistency.

## Option B — image remotely, analyse locally

If NBD is awkward (e.g. Windows-only remote), create a bit-for-bit image on the
remote and copy it:

```sh
# On the remote Linux machine / live USB
sudo ddrescue -n /dev/sdb remote.img remote.map
# or
sudo dd if=/dev/sdb of=remote.img bs=4M conv=noerror,sync status=progress
```

Then transfer and analyse:

```sh
rsync -avP user@remote-pc:remote.img ./
sectorscope-cli scan remote.img --no-direct
sectorscope-cli recover remote.img --dest ./recovered --types jpeg,png
```

This is slower and needs space equal to the whole drive, but it freezes the
evidence and lets you work unprivileged. It is the safest option for forensic
work.

## Option C — a laptop + USB adapter (simplest, no network)

If you can physically access the drive, remove it (or use a USB/SATA adapter)
and attach it to the machine running SectorScope. No network path can beat a
direct read-only attachment for reliability.

## Option D — remote agent (roadmap)

A small privileged agent on the remote machine could stream a restricted,
authenticated read-only view of a chosen device to the SectorScope GUI. This
would remove the manual NBD steps and work on Windows/macOS remotes. It is on
the [roadmap](roadmap.md); it is not implemented.

## What does not work

| Method | Why it fails for recovery |
| --- | --- |
| SMB / Windows share | Exposes live files only; no unallocated bytes |
| NFS export | Same limitation |
| `rsync` of a mounted folder | Copies live files, not deleted data |
| Remote desktop + running the GUI there | Works, but the drive is local to that PC; fine if that is acceptable |
| Cloud sync folder | Copy of current files, not a device |

## Safety checklist for networked recovery

1. Stop write activity on the remote drive (unmount, or boot a live USB).
2. Export read-only (`nbdkit --readonly`), never read-write.
3. Tunnel over SSH; do not expose NBD on a public interface.
4. Write recovered files to a **local** disk, never back through NBD.
5. Keep the remote drive attached and unchanged until verification is complete.
6. If the drive is failing, image it first with `ddrescue`; a flaky remote
   read can make things worse.
