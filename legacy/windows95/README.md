# Windows 95 / DOS fallback

Modern Rust cannot build a Windows 95 binary, so this directory holds the
realistic fallback: notes and a skeleton for a small **read-only** DOS surface
scanner that can run on Windows 95-era hardware or FreeDOS.

See [`../../docs/windows95.md`](../../docs/windows95.md) for the full rationale.

## Goal

Given a BIOS-visible drive, read every sector once and report:

- total size and sector size,
- throughput,
- unreadable sectors (LBA ranges),
- a simple pass/fail summary.

It must never write to the drive.

## Why DOS/FreeDOS

- Boots on the same hardware Windows 95 ran on.
- No modern kernel or USB stack required.
- INT 13h extended reads (`AH=42h`) address large disks via LBA.
- A C compiler (OpenWatcom or DJGPP) is enough.

## Skeleton (C, OpenWatcom/DJGPP)

This is intentionally minimal and illustrative; it needs a DOS build
environment and testing on real or emulated hardware (e.g. DOSBox-X with a
disk image).

```c
/* readscan.c - read-only surface scan for DOS.
 * Build (DJGPP):  gcc -O2 -o readscan.exe readscan.c
 * Build (Watcom): wcc readscan.c && wlink system dos file readscan.obj
 *
 * WARNING: verify the drive number before running. Reads only.
 */
#include <stdio.h>
#include <dos.h>
#include <string.h>

#define SECTOR 512
static unsigned char buf[SECTOR] __attribute__((aligned(2)));

/* INT 13h extended read, one sector. Returns 0 on success. */
static int read_sector(unsigned char drive, unsigned long lba) {
    union REGS r;
    struct SREGS s;
    struct {
        unsigned char size;      /* 0x10 */
        unsigned char reserved;
        unsigned short count;    /* 1 */
        unsigned short offset;   /* buffer offset */
        unsigned short segment;  /* buffer segment */
        unsigned long lba_low;
        unsigned long lba_high;
    } __attribute__((packed)) dap;

    memset(&dap, 0, sizeof dap);
    dap.size = 0x10;
    dap.count = 1;
    dap.offset = (unsigned short)((unsigned long)buf & 0xFFFF);
    dap.segment = (unsigned short)(((unsigned long)buf >> 16) & 0xFFFF);
    dap.lba_low = lba;
    dap.lba_high = 0;

    memset(&r, 0, sizeof r);
    r.h.ah = 0x42;
    r.h.dl = drive;            /* 0x80 = first HDD */
    r.x.si = (unsigned short)((unsigned long)&dap & 0xFFFF);
    s.ds = (unsigned short)(((unsigned long)&dap >> 16) & 0xFFFF);
    int86x(0x13, &r, &r, &s);
    return r.x.cflag ? r.h.ah : 0;
}

int main(int argc, char **argv) {
    unsigned char drive = 0x80;
    unsigned long sectors = 0, bad = 0, i;
    union REGS r;

    if (argc > 1) drive = (unsigned char)strtoul(argv[1], 0, 0);
    printf("Read-only scan of drive 0x%02X. Ctrl-C to abort.\n", drive);

    memset(&r, 0, sizeof r);
    r.h.ah = 0x48;             /* get drive parameters */
    r.h.dl = drive;
    int86(0x13, &r, &r);
    if (!r.x.cflag) {
        sectors = (unsigned long)r.x.cx << 16 | r.x.dx;
    }
    if (sectors == 0) { printf("Cannot query geometry.\n"); return 1; }

    printf("Sectors: %lu (%lu MB)\n", sectors, sectors / 2048UL);
    for (i = 0; i < sectors; i++) {
        if (read_sector(drive, i) != 0) {
            bad++;
            printf("BAD LBA %lu\n", i);
        }
        if ((i & 0x7FF) == 0) printf("\r%lu / %lu", i, sectors);
    }
    printf("\nDone. Bad sectors: %lu\n", bad);
    return bad ? 2 : 0;
}
```

`strtoul` needs `<stdlib.h>`; add it. Test in an emulator before using on real
hardware.

## Scope limits

- Read-only; no repair, no filesystem parsing, no carving.
- One drive at a time, BIOS/LBA addressing.
- Drives larger than the BIOS can address need ATA PIO or a modern machine.

## Recommended modern alternative

Attach the drive to a modern PC with a USB/IDE adapter and run SectorScope on
Linux. That gives full SMART, scan, carving and reports without the DOS
constraints.
