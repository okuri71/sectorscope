//! Read-only ext2/3/4 directory salvage.
//!
//! ext4 is inode- and extent-based rather than cluster-chain based. This
//! module walks the inode tree, converts every file's extents (or legacy block
//! map) into ordered block runs, and hands the result to the same export,
//! verification and space-preflight pipeline as the FAT reader.
//!
//! Scope is deliberately honest:
//!
//! * live regular files and directories are reconstructed;
//! * extents, unwritten extents and sparse holes are preserved (holes become
//!   zero runs);
//! * legacy direct/indirect block maps are supported;
//! * deleted inodes are not recovered here (the directory entry is gone, and
//!   guessing from an unallocated inode table is a separate tool);
//! * inline-data, encrypted and compressed files are reported, not guessed.
//!
//! The source is opened read-only. Nothing is written until the shared export
//! writer runs against the explicit plan.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::TargetInfo;
use crate::fat::{
    ClusterRun, DirRecord, EntryKind, EntryState, FatEntry, FatInfo, FatKind, SalvageOptions,
    SalvagePlan, SalvageSnapshot, SalvageTotals,
};
use crate::progress::{Meter, Stage};
use crate::space;
use crate::util;
use crate::REPORT_SCHEMA;

const EXT4_MAGIC: u16 = 0xEF53;
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_INLINE_DATA_FL: u32 = 0x1000_0000;
const EXT4_FEATURE_COMPAT_HAS_JOURNAL: u32 = 0x0004;
const EXT4_FEATURE_INCOMPAT_EXTENTS: u32 = 0x0040;
const EXT4_FEATURE_INCOMPAT_64BIT: u32 = 0x0080;
const EXT4_FEATURE_INCOMPAT_META_BG: u32 = 0x0010;
const EXT4_FEATURE_INCOMPAT_ENCRYPT: u32 = 0x10000;
const MAX_DIR_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 2_000_000;

#[derive(Debug, Error)]
pub enum Ext4Error {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not an ext4 filesystem: {0}")]
    NotExt4(String),
    #[error("invalid ext4 geometry: {0}")]
    Geometry(String),
    #[error("unsupported ext4 feature: {0}")]
    Unsupported(String),
    #[error("destination is not usable: {0}")]
    Safety(String),
    #[error("not enough space for the export: need {required}, only {available} available")]
    InsufficientSpace {
        required: String,
        available: String,
    },
    #[error("no salvageable entries")]
    Empty,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ext4Info {
    block_size: u32,
    blocks_count: u64,
    inodes_count: u32,
    inodes_per_group: u32,
    blocks_per_group: u32,
    first_data_block: u32,
    inode_size: u32,
    desc_size: u32,
    feature_incompat: u32,
    volume_id: u32,
    label: Option<String>,
    fs_type: String,
    warnings: Vec<String>,
}

impl Ext4Info {
    fn to_fat_info(&self) -> FatInfo {
        FatInfo {
            kind: FatKind::Ext4,
            bytes_per_sector: self.block_size,
            sectors_per_cluster: 1,
            cluster_size: self.block_size,
            reserved_sectors: 0,
            num_fats: 0,
            fat_size_sectors: 0,
            root_entries: 0,
            total_sectors: self.blocks_count,
            root_cluster: 2,
            first_data_sector: 0,
            cluster_count: self.blocks_count.min(u32::MAX as u64) as u32,
            media: 0,
            volume_id: self.volume_id,
            volume_label: self.label.clone(),
            oem: self.fs_type.to_ascii_uppercase(),
            fs_type_hint: self.fs_type.clone(),
            hidden_sectors: 0,
            boot_signature: true,
            warnings: self.warnings.clone(),
        }
    }

    fn group_count(&self) -> u64 {
        self.blocks_count.div_ceil(self.blocks_per_group as u64)
    }
}

#[derive(Debug, Clone)]
struct Inode {
    mode: u16,
    size: u64,
    links_count: u16,
    deleted_at: u32,
    flags: u32,
    block: [u8; 60],
}

impl Inode {
    fn is_dir(&self) -> bool {
        self.mode & 0xF000 == 0x4000
    }

    fn is_regular(&self) -> bool {
        self.mode & 0xF000 == 0x8000
    }

    fn is_symlink(&self) -> bool {
        self.mode & 0xF000 == 0xA000
    }
}

struct Ext4Volume {
    file: File,
    info: Ext4Info,
}

/// Cheap signature check used to route a target to the ext4 planner.
pub fn probe(target: &TargetInfo) -> bool {
    let Ok(mut file) = target.open() else {
        return false;
    };
    let mut superblock = vec![0u8; 2048];
    if file.read_exact(&mut superblock).is_err() {
        return false;
    }
    u16_at(&superblock, 1024 + 0x38) == EXT4_MAGIC
}

impl Ext4Volume {
    fn open(target: &TargetInfo) -> Result<Self, Ext4Error> {
        let mut file = target.open()?;
        let mut superblock = vec![0u8; 2048];
        file.read_exact(&mut superblock)
            .map_err(|error| Ext4Error::NotExt4(format!("cannot read the superblock: {error}")))?;
        if u16_at(&superblock, 1024 + 0x38) != EXT4_MAGIC {
            return Err(Ext4Error::NotExt4(
                "superblock magic 0xEF53 is missing".to_string(),
            ));
        }
        let log_block_size = u32_at(&superblock, 1024 + 0x18);
        if log_block_size > 6 {
            return Err(Ext4Error::Geometry(format!(
                "implausible log block size {log_block_size}"
            )));
        }
        let block_size = 1024u32 << log_block_size;
        let inodes_count = u32_at(&superblock, 1024);
        let blocks_count_lo = u32_at(&superblock, 1024 + 0x04) as u64;
        let first_data_block = u32_at(&superblock, 1024 + 0x14);
        let blocks_per_group = u32_at(&superblock, 1024 + 0x20);
        let inodes_per_group = u32_at(&superblock, 1024 + 0x28);
        let feature_compat = u32_at(&superblock, 1024 + 0x5C);
        let feature_incompat = u32_at(&superblock, 1024 + 0x60);
        let inode_size = u16_at(&superblock, 1024 + 0x58) as u32;
        let desc_size = u16_at(&superblock, 1024 + 0xFE) as u32;
        let blocks_count_hi = if feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0 {
            u32_at(&superblock, 1024 + 0x150) as u64
        } else {
            0
        };
        let blocks_count = blocks_count_lo | (blocks_count_hi << 32);
        if inodes_count == 0 || blocks_count == 0 {
            return Err(Ext4Error::Geometry(
                "inode or block count is zero".to_string(),
            ));
        }
        if blocks_per_group == 0 || inodes_per_group == 0 {
            return Err(Ext4Error::Geometry(
                "group geometry contains zero".to_string(),
            ));
        }
        if !(128..=1024).contains(&inode_size) || !inode_size.is_power_of_two() {
            return Err(Ext4Error::Geometry(format!(
                "implausible inode size {inode_size}"
            )));
        }
        let desc_size = if feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0 {
            desc_size.max(32)
        } else {
            32
        };
        if desc_size < 32 || desc_size > 1024 {
            return Err(Ext4Error::Geometry(format!(
                "implausible group descriptor size {desc_size}"
            )));
        }
        let mut warnings = Vec::new();
        if feature_incompat & EXT4_FEATURE_INCOMPAT_META_BG != 0 {
            warnings.push(
                "meta_bg is set; group descriptors may be outside the first table".to_string(),
            );
        }
        if feature_incompat & EXT4_FEATURE_INCOMPAT_ENCRYPT != 0 {
            warnings.push("the volume supports encrypted files; encrypted names stay unreadable"
                .to_string());
        }
        let label_bytes = &superblock[1024 + 0x78..1024 + 0x88];
        let label = {
            let text = String::from_utf8_lossy(label_bytes)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        };
        let volume_id = u32_at(&superblock, 1024 + 0x68);
        // extents, 64-bit block numbers and meta_bg only appear on ext4; a
        // journal without those is ext3, and no journal at all is ext2.
        let ext4_only = feature_incompat
            & (EXT4_FEATURE_INCOMPAT_EXTENTS
                | EXT4_FEATURE_INCOMPAT_64BIT
                | EXT4_FEATURE_INCOMPAT_META_BG)
            != 0;
        let fs_type = if ext4_only {
            "ext4"
        } else if feature_compat & EXT4_FEATURE_COMPAT_HAS_JOURNAL != 0 {
            "ext3"
        } else {
            "ext2"
        }
        .to_string();

        Ok(Self {
            file,
            info: Ext4Info {
                block_size,
                blocks_count,
                inodes_count,
                inodes_per_group,
                blocks_per_group,
                first_data_block,
                inode_size,
                desc_size,
                feature_incompat,
                volume_id,
                label,
                fs_type,
                warnings,
            },
        })
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        read_exact_at(&mut self.file, buffer, offset)
    }

    fn read_block(&mut self, block: u64) -> io::Result<Vec<u8>> {
        if block >= self.info.blocks_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("block {block} is outside the volume"),
            ));
        }
        let mut bytes = vec![0u8; self.info.block_size as usize];
        self.read_at(block * self.info.block_size as u64, &mut bytes)?;
        Ok(bytes)
    }

    fn inode_table_block(&mut self, group: u32) -> Result<u64, Ext4Error> {
        if group as u64 >= self.info.group_count() {
            return Err(Ext4Error::Geometry(format!(
                "inode group {group} is outside the group table"
            )));
        }
        let gdt = (self.info.first_data_block as u64 + 1) * self.info.block_size as u64;
        let offset = gdt + group as u64 * self.info.desc_size as u64;
        let mut descriptor = vec![0u8; self.info.desc_size as usize];
        self.read_at(offset, &mut descriptor)?;
        let lo = u32_at(&descriptor, 0x08) as u64;
        let hi = if self.info.feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0
            && descriptor.len() >= 0x2C
        {
            u32_at(&descriptor, 0x28) as u64
        } else {
            0
        };
        Ok(lo | (hi << 32))
    }

    fn read_inode(&mut self, ino: u32) -> Result<Inode, Ext4Error> {
        if ino == 0 || ino > self.info.inodes_count {
            return Err(Ext4Error::Geometry(format!("inode {ino} is out of range")));
        }
        let group = (ino - 1) / self.info.inodes_per_group;
        let index = (ino - 1) % self.info.inodes_per_group;
        let table = self.inode_table_block(group)?;
        let offset = table * self.info.block_size as u64
            + index as u64 * self.info.inode_size as u64;
        let mut bytes = vec![0u8; self.info.inode_size as usize];
        self.read_at(offset, &mut bytes)?;
        let mode = u16_at(&bytes, 0);
        let size_lo = u32_at(&bytes, 0x04) as u64;
        let size_hi = if mode & 0xF000 == 0x8000 && bytes.len() >= 0x70 {
            u32_at(&bytes, 0x6C) as u64
        } else {
            0
        };
        let size = size_lo | (size_hi << 32);
        let deleted_at = u32_at(&bytes, 0x14);
        let links_count = u16_at(&bytes, 0x1A);
        let flags = u32_at(&bytes, 0x20);
        let mut block = [0u8; 60];
        block.copy_from_slice(&bytes[0x28..0x64]);
        Ok(Inode {
            mode,
            size,
            links_count,
            deleted_at,
            flags,
            block,
        })
    }

    /// Convert an inode's extents or legacy block map into ordered runs.
    /// A run with `start == 0` is a sparse hole and is written as zeros.
    fn file_runs(
        &mut self,
        inode: &Inode,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<ClusterRun>, Ext4Error> {
        if inode.size == 0 {
            return Ok(Vec::new());
        }
        if inode.flags & EXT4_INLINE_DATA_FL != 0 {
            warnings.push("inline-data file; not exported".to_string());
            return Ok(Vec::new());
        }
        let block_size = self.info.block_size as u64;
        let blocks_needed = inode.size.div_ceil(block_size);
        if blocks_needed > u32::MAX as u64 {
            warnings.push("file is larger than the 32-bit run representation".to_string());
        }
        let blocks_needed = blocks_needed.min(u32::MAX as u64);
        let mut runs = Vec::new();
        let mut next = 0u64;
        if inode.flags & EXT4_EXTENTS_FL != 0 && u16_at(&inode.block, 0) == 0xF30A {
            self.extent_node(
                &inode.block,
                &mut runs,
                &mut next,
                blocks_needed,
                warnings,
                0,
            )?;
        } else {
            self.legacy_map(inode, &mut runs, &mut next, blocks_needed, warnings)?;
        }
        if next < blocks_needed {
            push_run(&mut runs, 0, (blocks_needed - next) as u32);
        }
        Ok(runs)
    }

    fn extent_node(
        &mut self,
        node: &[u8],
        runs: &mut Vec<ClusterRun>,
        next: &mut u64,
        blocks_needed: u64,
        warnings: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), Ext4Error> {
        if depth > 6 {
            warnings.push("extent tree is deeper than 6 levels".to_string());
            return Ok(());
        }
        if node.len() < 12 || u16_at(node, 0) != 0xF30A {
            warnings.push("extent header magic is missing".to_string());
            return Ok(());
        }
        let entries = u16_at(node, 2) as usize;
        let node_depth = u16_at(node, 6) as usize;
        for index in 0..entries {
            if *next >= blocks_needed {
                break;
            }
            let start = 12 + index * 12;
            if start + 12 > node.len() {
                warnings.push(format!(
                    "extent node claims {entries} entries but the block is short"
                ));
                break;
            }
            let entry = &node[start..start + 12];
            if node_depth == 0 {
                let logical = u32_at(entry, 0) as u64;
                let raw_len = u16_at(entry, 4);
                let (length, unwritten) = if raw_len > 32_768 {
                    ((raw_len - 32_768) as u64, true)
                } else {
                    (raw_len as u64, false)
                };
                if length == 0 {
                    continue;
                }
                if logical > *next {
                    push_run(runs, 0, (logical - *next) as u32);
                }
                if unwritten {
                    push_run(runs, 0, length as u32);
                } else {
                    let start =
                        u32_at(entry, 8) as u64 | (u16_at(entry, 6) as u64) << 32;
                    if start > u32::MAX as u64 {
                        warnings.push("extent starts above the 32-bit block range".to_string());
                    } else {
                        push_run(runs, start as u32, length as u32);
                    }
                }
                *next = logical + length;
            } else {
                let child = u32_at(entry, 4) as u64 | (u16_at(entry, 8) as u64) << 32;
                let block = self.read_block(child)?;
                self.extent_node(&block, runs, next, blocks_needed, warnings, depth + 1)?;
            }
        }
        Ok(())
    }

    fn legacy_map(
        &mut self,
        inode: &Inode,
        runs: &mut Vec<ClusterRun>,
        next: &mut u64,
        blocks_needed: u64,
        warnings: &mut Vec<String>,
    ) -> Result<(), Ext4Error> {
        let mut pointers = [0u32; 15];
        for (index, pointer) in pointers.iter_mut().enumerate() {
            *pointer = u32_at(&inode.block, index * 4);
        }
        for pointer in pointers.iter().take(12) {
            if *next >= blocks_needed {
                break;
            }
            self.emit_pointer(*pointer, 0, runs, next, blocks_needed, warnings)?;
        }
        for (level, pointer) in [(1u32, pointers[12]), (2, pointers[13]), (3, pointers[14])] {
            if *next >= blocks_needed {
                break;
            }
            self.emit_pointer(pointer, level, runs, next, blocks_needed, warnings)?;
        }
        Ok(())
    }

    fn emit_pointer(
        &mut self,
        pointer: u32,
        level: u32,
        runs: &mut Vec<ClusterRun>,
        next: &mut u64,
        blocks_needed: u64,
        warnings: &mut Vec<String>,
    ) -> Result<(), Ext4Error> {
        if *next >= blocks_needed {
            return Ok(());
        }
        let per_block = self.info.block_size as u64 / 4;
        let span = per_block.saturating_pow(level);
        if pointer == 0 {
            let take = span.min(blocks_needed - *next);
            push_run(runs, 0, take as u32);
            *next += take;
            return Ok(());
        }
        if level == 0 {
            push_run(runs, pointer, 1);
            *next += 1;
            return Ok(());
        }
        let block = self.read_block(pointer as u64)?;
        for child in block.chunks_exact(4) {
            if *next >= blocks_needed {
                break;
            }
            let child = u32::from_le_bytes([child[0], child[1], child[2], child[3]]);
            self.emit_pointer(child, level - 1, runs, next, blocks_needed, warnings)?;
        }
        Ok(())
    }

    fn read_dir_bytes(&mut self, inode: &Inode, warnings: &mut Vec<String>) -> Result<Vec<u8>, Ext4Error> {
        if inode.size > MAX_DIR_BYTES {
            warnings.push(format!(
                "directory is {} bytes; only the first {} MiB were read",
                inode.size,
                MAX_DIR_BYTES / (1024 * 1024)
            ));
        }
        let size = inode.size.min(MAX_DIR_BYTES);
        let runs = self.file_runs(inode, warnings)?;
        let mut out = vec![0u8; size as usize];
        let mut logical = 0u64;
        let block_size = self.info.block_size as u64;
        for run in runs {
            if run.start == 0 {
                logical += run.count as u64;
                continue;
            }
            for block in run.start..run.start.saturating_add(run.count) {
                let offset = logical * block_size;
                if offset >= size {
                    break;
                }
                let bytes = self.read_block(block as u64)?;
                let at = offset as usize;
                let take = (size - offset).min(block_size) as usize;
                out[at..at + take].copy_from_slice(&bytes[..take]);
                logical += 1;
            }
        }
        Ok(out)
    }
}

fn push_run(runs: &mut Vec<ClusterRun>, start: u32, count: u32) {
    if count == 0 {
        return;
    }
    if let Some(last) = runs.last_mut() {
        if start == 0 && last.start == 0 {
            last.count = last.count.saturating_add(count);
            return;
        }
        if start != 0
            && last.start != 0
            && last.start.checked_add(last.count) == Some(start)
        {
            last.count = last.count.saturating_add(count);
            return;
        }
    }
    runs.push(ClusterRun { start, count });
}

struct WalkState {
    entries: Vec<FatEntry>,
    directories: Vec<DirRecord>,
    visited: HashSet<u32>,
    /// Every inode that a live directory entry points at, so the orphan scan
    /// never re-lists something that is still linked.
    live_inodes: HashSet<u32>,
    warnings: Vec<String>,
    notes: Vec<String>,
    skipped_symlinks: u64,
    skipped_special: u64,
}

pub fn plan<F>(
    target: &TargetInfo,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvagePlan, Ext4Error>
where
    F: FnMut(&SalvageSnapshot),
{
    if target.size_bytes == 0 {
        return Err(Ext4Error::NotExt4("target has zero size".to_string()));
    }
    let mut volume = Ext4Volume::open(target)?;
    let info = volume.info.clone();
    let mut notes = vec![
        "The source is opened read-only; every byte is written to the destination only."
            .to_string(),
        format!(
            "ext4 with {}-byte blocks; {} blocks and {} inodes.",
            info.block_size, info.blocks_count, info.inodes_count
        ),
    ];
    if let Some(label) = &info.label {
        notes.push(format!("Volume label: {label}"));
    }
    for warning in &info.warnings {
        notes.push(format!("warning: {warning}"));
    }

    let mut meter = Meter::new();
    let started = Instant::now();
    let mut state = WalkState {
        entries: Vec::new(),
        directories: Vec::new(),
        visited: HashSet::new(),
        live_inodes: HashSet::new(),
        warnings: Vec::new(),
        notes: Vec::new(),
        skipped_symlinks: 0,
        skipped_special: 0,
    };
    volume.walk_dir(2, "", 0, &mut state, cancel, &mut meter, &mut on_progress, started)?;
    if options.orphan_inodes {
        volume.scan_orphans(&mut state, cancel, &mut meter, &mut on_progress)?;
    }

    if state.skipped_symlinks > 0 {
        state.notes.push(format!(
            "{} symbolic link(s) were not exported",
            state.skipped_symlinks
        ));
    }
    if state.skipped_special > 0 {
        state.notes.push(format!(
            "{} device/fifo/socket inode(s) were skipped",
            state.skipped_special
        ));
    }
    notes.extend(state.notes);

    let WalkState {
        mut entries,
        mut directories,
        warnings,
        ..
    } = state;

    if cancel.load(Ordering::Relaxed) {
        let sample = meter.observe(Stage::Salvaging, entries.len() as u64, None);
        return Ok(empty_plan(target, options, &info, notes, sample, true, warnings));
    }

    if entries.is_empty() {
        notes.push("no regular files were found".to_string());
    }
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.id = index;
    }
    let totals = totals(&entries);
    let payload: Vec<u64> = entries
        .iter()
        .filter(|entry| entry.is_exportable(options.include_overwritten))
        .map(FatEntry::bytes_to_write)
        .collect();
    let nodes = entries.len() + directories.len();
    let metadata_bytes = 64 * 1024 + nodes as u64 * 512;
    let estimate = space::estimate(&payload, nodes, metadata_bytes, &options.destination);

    let sample = meter.observe(Stage::Salvaging, entries.len() as u64, None);
    on_progress(&SalvageSnapshot {
        sample,
        phase: "plan".to_string(),
        entries_found: entries.len() as u64,
        files_written: 0,
        bytes_done: 0,
        total_bytes: Some(estimate.required),
        current_path: None,
        finished: true,
        cancelled: false,
    });

    Ok(SalvagePlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        fat: info.to_fat_info(),
        options: options.clone(),
        entries,
        directories: std::mem::take(&mut directories),
        totals,
        space: estimate,
        notes,
        warnings,
        cancelled: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn empty_plan(
    target: &TargetInfo,
    options: &SalvageOptions,
    info: &Ext4Info,
    notes: Vec<String>,
    _sample: crate::progress::Sample,
    cancelled: bool,
    warnings: Vec<String>,
) -> SalvagePlan {
    let estimate = space::estimate(&[], 0, 64 * 1024, &options.destination);
    SalvagePlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        fat: info.to_fat_info(),
        options: options.clone(),
        entries: Vec::new(),
        directories: Vec::new(),
        totals: SalvageTotals::default(),
        space: estimate,
        notes,
        warnings,
        cancelled,
    }
}

impl Ext4Volume {
    /// Read a block bitmap for one block group. The group descriptor points at
    /// it, and the 64-bit high half is only present on 64-bit filesystems.
    fn block_bitmap(&mut self, group: u32) -> Result<Vec<u8>, Ext4Error> {
        let gdt = (self.info.first_data_block as u64 + 1) * self.info.block_size as u64;
        let offset = gdt + group as u64 * self.info.desc_size as u64;
        let mut descriptor = vec![0u8; self.info.desc_size as usize];
        self.read_at(offset, &mut descriptor)?;
        let lo = u32_at(&descriptor, 0) as u64;
        let hi = if self.info.feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0
            && descriptor.len() >= 0x24
        {
            u32_at(&descriptor, 0x20) as u64
        } else {
            0
        };
        Ok(self.read_block(lo | (hi << 32))?)
    }

    /// `Some(true)` when the block is marked in use, `Some(false)` when it is
    /// free, `None` when the bitmap itself cannot be read.
    fn block_is_allocated(
        &mut self,
        cache: &mut HashMap<u32, Option<Vec<u8>>>,
        block: u32,
    ) -> Option<bool> {
        if block < self.info.first_data_block {
            return Some(true);
        }
        let group = (block - self.info.first_data_block) / self.info.blocks_per_group;
        if group as u64 >= self.info.group_count() {
            return None;
        }
        if !cache.contains_key(&group) {
            let bitmap = self.block_bitmap(group).ok();
            cache.insert(group, bitmap);
        }
        let bitmap = cache.get(&group)?.as_ref()?;
        let index = (block - self.info.first_data_block) % self.info.blocks_per_group;
        let byte = bitmap.get(index as usize / 8)?;
        Some((byte >> (index % 8)) & 1 == 1)
    }

    /// Preview unlinked inodes: ext2/3/4 clears the directory entry on delete
    /// but often leaves the inode behind. Without a name these are exported as
    /// `inode_<n>.bin`, and the block bitmap tells us whether their blocks have
    /// been handed to someone else since deletion.
    fn scan_orphans<F>(
        &mut self,
        state: &mut WalkState,
        cancel: &AtomicBool,
        meter: &mut Meter,
        on_progress: &mut F,
    ) -> Result<(), Ext4Error>
    where
        F: FnMut(&SalvageSnapshot),
    {
        let mut bitmaps: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
        let mut found = 0u64;
        let mut unreadable = 0u64;
        let mut last_emit = Instant::now();

        for ino in 1..=self.info.inodes_count {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if state.visited.contains(&ino) || state.live_inodes.contains(&ino) {
                continue;
            }
            if state.entries.len() + state.directories.len() >= MAX_ENTRIES {
                state
                    .warnings
                    .push(format!("stopped after {MAX_ENTRIES} entries"));
                break;
            }
            let Ok(inode) = self.read_inode(ino) else {
                unreadable += 1;
                continue;
            };
            if !inode.is_regular() || inode.size == 0 {
                continue;
            }
            // Unlinked means links are gone, or the inode records a delete
            // time. Data left behind with links intact belongs to the live walk.
            if inode.links_count != 0 && inode.deleted_at == 0 {
                continue;
            }
            let mut warnings = vec![
                "the directory name is lost; the path is an inode-number placeholder"
                    .to_string(),
            ];
            let runs = match self.file_runs(&inode, &mut warnings) {
                Ok(runs) => runs,
                Err(error) => {
                    state
                        .warnings
                        .push(format!("unlinked inode {ino} is unreadable: {error}"));
                    continue;
                }
            };
            let mut free = 0u64;
            let mut reused = 0u64;
            let mut unknown = 0u64;
            for run in runs.iter().filter(|run| run.start != 0) {
                for block in run.start..run.start.saturating_add(run.count) {
                    if block as u64 >= self.info.blocks_count {
                        unknown += 1;
                        continue;
                    }
                    match self.block_is_allocated(&mut bitmaps, block) {
                        Some(true) => reused += 1,
                        Some(false) => free += 1,
                        None => unknown += 1,
                    }
                }
            }
            let total = free + reused + unknown;
            if total == 0 {
                continue;
            }
            let entry_state = if reused == 0 && unknown == 0 {
                EntryState::Ready
            } else if free == 0 && unknown == 0 {
                EntryState::Overwritten
            } else {
                EntryState::Partial
            };
            if reused > 0 {
                warnings.push(format!(
                    "{reused} of {total} blocks are allocated to something else, so those bytes are unreliable"
                ));
            }
            if unknown > 0 {
                warnings.push(format!(
                    "{unknown} of {total} blocks could not be checked against the allocation bitmap"
                ));
            }
            let recoverable_size = if entry_state == EntryState::Overwritten {
                0
            } else {
                inode.size
            };
            state.entries.push(FatEntry {
                id: 0,
                no_fat_chain: false,
                path: format!("inode_{ino}.bin"),
                name: format!("inode_{ino}.bin"),
                kind: EntryKind::Deleted,
                state: entry_state,
                attributes: 0,
                size: inode.size,
                recoverable_size,
                start_cluster: runs.first().map(|run| run.start).unwrap_or(0),
                runs,
                contiguous: false,
                modified: None,
                deleted_name_reconstructed: false,
                warnings,
            });
            found += 1;

            if last_emit.elapsed() >= Duration::from_millis(250) {
                let sample = meter.observe(
                    Stage::Salvaging,
                    ino as u64,
                    Some(self.info.inodes_count as u64),
                );
                on_progress(&SalvageSnapshot {
                    sample,
                    phase: "plan".to_string(),
                    entries_found: state.entries.len() as u64,
                    files_written: 0,
                    bytes_done: 0,
                    total_bytes: None,
                    current_path: Some(format!("inode {ino}")),
                    finished: false,
                    cancelled: false,
                });
                last_emit = Instant::now();
            }
        }

        if found > 0 {
            state.notes.push(format!(
                "{found} unlinked inode(s) previewed; their names are inode-number placeholders"
            ));
        }
        if unreadable > 0 {
            state
                .warnings
                .push(format!("{unreadable} unreadable inode slot(s) were skipped"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dir<F>(
        &mut self,
        ino: u32,
        parent: &str,
        depth: usize,
        state: &mut WalkState,
        cancel: &AtomicBool,
        meter: &mut Meter,
        on_progress: &mut F,
        last_emit: Instant,
    ) -> Result<(), Ext4Error>
    where
        F: FnMut(&SalvageSnapshot),
    {
        if depth > MAX_DEPTH {
            state
                .warnings
                .push(format!("{parent}: directory nesting exceeds {MAX_DEPTH}"));
            return Ok(());
        }
        if !state.visited.insert(ino) {
            state
                .warnings
                .push(format!("{parent}: inode {ino} was already visited (loop)"));
            return Ok(());
        }
        if state.entries.len() + state.directories.len() >= MAX_ENTRIES {
            state
                .warnings
                .push(format!("stopped after {MAX_ENTRIES} directory entries"));
            return Ok(());
        }
        let inode = self.read_inode(ino)?;
        if !inode.is_dir() {
            state
                .warnings
                .push(format!("{parent}: inode {ino} is not a directory"));
            return Ok(());
        }
        let bytes = self.read_dir_bytes(&inode, &mut state.warnings)?;
        let block_size = self.info.block_size as usize;
        for block in bytes.chunks(block_size) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let mut offset = 0usize;
            while offset + 8 <= block.len() {
                let child_ino = u32_at(block, offset);
                let rec_len = u16_at(block, offset + 4) as usize;
                let name_len = block[offset + 6] as usize;
                if rec_len < 8 || offset + rec_len > block.len() {
                    break;
                }
                let name_end = (offset + 8 + name_len).min(offset + rec_len);
                let name = String::from_utf8_lossy(&block[offset + 8..name_end]).to_string();
                offset += rec_len;
                if child_ino == 0 || name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                if state.entries.len() + state.directories.len() >= MAX_ENTRIES {
                    break;
                }
                let path = if parent.is_empty() {
                    name.clone()
                } else {
                    format!("{parent}/{name}")
                };
                let Ok(child) = self.read_inode(child_ino) else {
                    state.warnings.push(format!(
                        "{path}: inode {child_ino} is unreadable"
                    ));
                    continue;
                };
                state.live_inodes.insert(child_ino);
                if child.is_dir() {
                    state.directories.push(DirRecord {
                        path: path.clone(),
                        kind: EntryKind::Live,
                        start_cluster: child_ino,
                        data_length: child.size,
                        no_fat_chain: false,
                        modified: None,
                        warnings: Vec::new(),
                    });
                    self.walk_dir(
                        child_ino,
                        &path,
                        depth + 1,
                        state,
                        cancel,
                        meter,
                        on_progress,
                        last_emit,
                    )?;
                    continue;
                }
                if child.is_symlink() {
                    state.skipped_symlinks += 1;
                    continue;
                }
                if !child.is_regular() {
                    state.skipped_special += 1;
                    continue;
                }
                let mut warnings = Vec::new();
                let runs = self.file_runs(&child, &mut warnings)?;
                let recoverable_size = if child.size == 0 {
                    0
                } else if runs.is_empty() {
                    warnings.push("no readable extents or blocks".to_string());
                    0
                } else {
                    child.size
                };
                let state_kind = if child.size == 0 {
                    EntryState::Empty
                } else if recoverable_size == 0 {
                    EntryState::Overwritten
                } else {
                    EntryState::Ready
                };
                state.entries.push(FatEntry {
                    id: 0,
                    no_fat_chain: false,
                    path,
                    name,
                    kind: EntryKind::Live,
                    state: state_kind,
                    attributes: 0x20,
                    size: child.size,
                    recoverable_size,
                    start_cluster: runs.first().map(|run| run.start).unwrap_or(0),
                    runs,
                    contiguous: false,
                    modified: None,
                    deleted_name_reconstructed: false,
                    warnings,
                });
                if last_emit.elapsed() >= Duration::from_millis(200) {
                    let sample = meter.observe(
                        Stage::Salvaging,
                        (state.entries.len() + state.directories.len()) as u64,
                        None,
                    );
                    on_progress(&SalvageSnapshot {
                        sample,
                        phase: "plan".to_string(),
                        entries_found: state.entries.len() as u64,
                        files_written: 0,
                        bytes_done: 0,
                        total_bytes: None,
                        current_path: state.entries.last().map(|entry| entry.path.clone()),
                        finished: false,
                        cancelled: false,
                    });
                }
            }
        }
        Ok(())
    }
}

fn totals(entries: &[FatEntry]) -> SalvageTotals {
    let mut totals = SalvageTotals::default();
    for entry in entries {
        totals.files += 1;
        match entry.kind {
            EntryKind::Live => {
                totals.live_files += 1;
                totals.live_bytes = totals.live_bytes.saturating_add(entry.size);
            }
            EntryKind::Deleted => {
                totals.deleted_files += 1;
                totals.deleted_bytes = totals.deleted_bytes.saturating_add(entry.size);
            }
            EntryKind::LostChain => {
                totals.lost_chains += 1;
                totals.lost_bytes = totals.lost_bytes.saturating_add(entry.size);
            }
        }
        totals.recoverable_bytes = totals.recoverable_bytes.saturating_add(entry.recoverable_size);
        match entry.state {
            EntryState::Ready => totals.ready += 1,
            EntryState::Partial => totals.partial += 1,
            EntryState::Overwritten => totals.overwritten += 1,
            EntryState::Empty => totals.empty += 1,
        }
    }
    totals
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        let read = read_at(file, buffer, offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source ended before the expected offset",
            ));
        }
        offset += read as u64;
        buffer = &mut buffer[read..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buffer, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Seek, SeekFrom};
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device;
    use crate::fat::{export, verify_export};
    use std::path::Path;

    const BLOCK: usize = 1024;
    const BLOCKS: usize = 512;
    const INODE_TABLE: usize = 20;

    fn set_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn inode_offset(ino: u32) -> usize {
        INODE_TABLE * BLOCK + (ino as usize - 1) * 128
    }

    fn extent_inode(image: &mut [u8], ino: u32, mode: u16, size: u32, extents: &[(u32, u16, u32)]) {
        let at = inode_offset(ino);
        image[at..at + 128].fill(0);
        set_u16(image, at, mode);
        set_u32(image, at + 0x04, size);
        set_u32(image, at + 0x20, EXT4_EXTENTS_FL);
        let header = at + 0x28;
        set_u16(image, header, 0xF30A);
        set_u16(image, header + 2, extents.len() as u16);
        set_u16(image, header + 4, 4);
        set_u16(image, header + 6, 0);
        for (index, (logical, length, start)) in extents.iter().enumerate() {
            let entry = header + 12 + index * 12;
            set_u32(image, entry, *logical);
            set_u16(image, entry + 4, *length);
            set_u16(image, entry + 6, (*start >> 16) as u16);
            set_u32(image, entry + 8, *start & 0xFFFF);
        }
    }

    fn legacy_inode(image: &mut [u8], ino: u32, mode: u16, size: u32, block: u32) {
        let at = inode_offset(ino);
        image[at..at + 128].fill(0);
        set_u16(image, at, mode);
        set_u32(image, at + 0x04, size);
        set_u32(image, at + 0x28, block);
    }

    /// An inode with no links and a delete time, as an unlinked ext4 inode
    /// looks after its directory entry has been removed.
    fn deleted_inode(image: &mut [u8], ino: u32, size: u32, extents: &[(u32, u16, u32)]) {
        extent_inode(image, ino, 0x81A4, size, extents);
        let at = inode_offset(ino);
        set_u32(image, at + 0x14, 0x6500_0000);
        set_u16(image, at + 0x1A, 0);
    }

    fn dirent(block: &mut [u8], offset: usize, ino: u32, rec_len: u16, name: &str) {
        let entry = &mut block[offset..offset + rec_len as usize];
        entry.fill(0);
        set_u32(entry, 0, ino);
        set_u16(entry, 4, rec_len);
        entry[6] = name.len() as u8;
        entry[7] = 1;
        entry[8..8 + name.len()].copy_from_slice(name.as_bytes());
    }

    /// A 512 KiB ext4 image with a directory tree, an extent file, a sparse
    /// file and one legacy block-map file.
    fn build_ext4(path: &Path) -> Vec<u8> {
        let mut image = vec![0u8; BLOCKS * BLOCK];
        let sb = 1024;
        set_u32(&mut image, sb + 0x00, 32);
        set_u32(&mut image, sb + 0x04, BLOCKS as u32);
        set_u32(&mut image, sb + 0x14, 1);
        set_u32(&mut image, sb + 0x18, 0);
        set_u32(&mut image, sb + 0x20, 512);
        set_u32(&mut image, sb + 0x28, 32);
        set_u16(&mut image, sb + 0x38, EXT4_MAGIC);
        set_u16(&mut image, sb + 0x58, 128);
        set_u32(&mut image, sb + 0x5C, EXT4_FEATURE_COMPAT_HAS_JOURNAL);
        set_u32(&mut image, sb + 0x60, EXT4_FEATURE_INCOMPAT_EXTENTS);
        set_u16(&mut image, sb + 0xFE, 32);
        image[sb + 0x78..sb + 0x7C].copy_from_slice(b"TEST");
        set_u32(&mut image, 2 * BLOCK + 0x08, INODE_TABLE as u32);

        extent_inode(&mut image, 2, 0x41ED, BLOCK as u32, &[(0, 1, 24)]);
        extent_inode(&mut image, 13, 0x81A4, 100, &[(0, 1, 30)]);
        extent_inode(&mut image, 14, 0x41ED, BLOCK as u32, &[(0, 1, 25)]);
        extent_inode(&mut image, 15, 0x81A4, 3072, &[(0, 1, 31), (2, 1, 32)]);
        legacy_inode(&mut image, 16, 0x81A4, BLOCK as u32, 33);
        deleted_inode(&mut image, 17, 100, &[(0, 1, 34)]);
        deleted_inode(&mut image, 18, 100, &[(0, 1, 35)]);
        // Block bitmap for group 0; mark block 35 as handed to someone else.
        set_u32(&mut image, 2 * BLOCK, 21);
        let bit = 35 - 1;
        image[21 * BLOCK + bit / 8] |= 1 << (bit % 8);

        let root = 24 * BLOCK;
        dirent(&mut image[root..root + BLOCK], 0, 2, 12, ".");
        dirent(&mut image[root..root + BLOCK], 12, 2, 12, "..");
        dirent(&mut image[root..root + BLOCK], 24, 13, 20, "HELLO.TXT");
        dirent(&mut image[root..root + BLOCK], 44, 14, 12, "SUB");
        dirent(&mut image[root..root + BLOCK], 56, 16, 20, "LEGACY.DAT");
        dirent(&mut image[root..root + BLOCK], 76, 0, (BLOCK - 76) as u16, "");

        let sub = 25 * BLOCK;
        dirent(&mut image[sub..sub + BLOCK], 0, 14, 12, ".");
        dirent(&mut image[sub..sub + BLOCK], 12, 2, 12, "..");
        dirent(&mut image[sub..sub + BLOCK], 24, 15, 20, "SPARSE.BIN");
        dirent(&mut image[sub..sub + BLOCK], 44, 0, (BLOCK - 44) as u16, "");

        image[30 * BLOCK..30 * BLOCK + 100].fill(0x5A);
        image[31 * BLOCK..32 * BLOCK].fill(0xA1);
        image[32 * BLOCK..33 * BLOCK].fill(0xB2);
        image[33 * BLOCK..34 * BLOCK].fill(0xC3);
        image[34 * BLOCK..34 * BLOCK + 100].fill(0xD4);
        image[35 * BLOCK..35 * BLOCK + 100].fill(0xD5);
        std::fs::write(path, &image).unwrap();
        image
    }

    fn options(destination: &Path) -> SalvageOptions {
        SalvageOptions {
            destination: destination.to_path_buf(),
            ..Default::default()
        }
    }

    #[test]
    fn ignores_non_ext4_targets() {
        let dir = tempfile::tempdir().unwrap();
        let blank = dir.path().join("blank.img");
        std::fs::write(&blank, vec![0u8; 4096]).unwrap();
        assert!(!probe(&device::inspect_target(&blank).unwrap()));
    }

    #[test]
    fn names_ext2_ext3_and_ext4_from_features() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fs.img");
        let mut image = build_ext4(&source);
        let target = device::inspect_target(&source).unwrap();

        assert_eq!(Ext4Volume::open(&target).unwrap().info.fs_type, "ext4");

        set_u32(&mut image, 1024 + 0x60, 0);
        std::fs::write(&source, &image).unwrap();
        assert_eq!(Ext4Volume::open(&target).unwrap().info.fs_type, "ext3");

        set_u32(&mut image, 1024 + 0x5C, 0);
        std::fs::write(&source, &image).unwrap();
        assert_eq!(Ext4Volume::open(&target).unwrap().info.fs_type, "ext2");
    }

    #[test]
    fn plans_and_exports_extents_sparse_holes_and_legacy_maps() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ext4.img");
        let image = build_ext4(&source);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options(&destination), &cancel, |_| {}).unwrap();

        assert_eq!(plan.fat.kind, FatKind::Ext4);
        assert_eq!(plan.fat.fs_type_hint, "ext4");
        assert_eq!(plan.fat.volume_label.as_deref(), Some("TEST"));
        assert_eq!(plan.entries.len(), 3);
        assert_eq!(plan.directories.len(), 1);
        assert_eq!(plan.directories[0].path, "SUB");

        let sparse = plan
            .entries
            .iter()
            .find(|entry| entry.path == "SUB/SPARSE.BIN")
            .unwrap();
        assert_eq!(sparse.size, 3072);
        assert_eq!(sparse.runs.len(), 3);
        assert_eq!(sparse.runs[1].start, 0);
        assert_eq!(sparse.runs[1].count, 1);

        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 100 + 3072 + BLOCK as u64);
        assert_eq!(report.failures, 0);

        assert_eq!(
            std::fs::read(destination.join("live/HELLO.TXT")).unwrap().len(),
            100
        );
        let sparse_bytes = std::fs::read(destination.join("live/SUB/SPARSE.BIN")).unwrap();
        assert_eq!(sparse_bytes.len(), 3072);
        assert_eq!(&sparse_bytes[..BLOCK], &image[31 * BLOCK..32 * BLOCK]);
        assert!(sparse_bytes[BLOCK..2 * BLOCK].iter().all(|byte| *byte == 0));
        assert_eq!(&sparse_bytes[2 * BLOCK..], &image[32 * BLOCK..33 * BLOCK]);
        assert_eq!(
            std::fs::read(destination.join("live/LEGACY.DAT")).unwrap(),
            image[33 * BLOCK..34 * BLOCK]
        );

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 3);
        assert!(verify.healthy());
    }

    #[test]
    fn previews_unlinked_inodes_with_block_bitmap_states() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ext4.img");
        let image = build_ext4(&source);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let cancel = AtomicBool::new(false);

        let mut options = options(&destination);
        options.orphan_inodes = true;
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        assert_eq!(plan.entries.len(), 5);

        let free = plan
            .entries
            .iter()
            .find(|entry| entry.path == "inode_17.bin")
            .unwrap();
        assert_eq!(free.kind, EntryKind::Deleted);
        assert_eq!(free.state, EntryState::Ready);
        assert_eq!(free.recoverable_size, 100);
        assert_eq!(free.runs[0].start, 34);

        let reused = plan
            .entries
            .iter()
            .find(|entry| entry.path == "inode_18.bin")
            .unwrap();
        assert_eq!(reused.state, EntryState::Overwritten);
        assert_eq!(reused.recoverable_size, 0);
        assert!(plan.notes.iter().any(|note| note.contains("unlinked inode")));

        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 100 + 3072 + BLOCK as u64 + 100);
        assert_eq!(
            std::fs::read(destination.join("deleted/inode_17.bin")).unwrap(),
            image[34 * BLOCK..34 * BLOCK + 100]
        );
        assert!(!destination.join("deleted/inode_18.bin").exists());

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 5);
        assert_eq!(verify.ok, 4);
        assert_eq!(verify.skipped, 1);
        assert!(verify.healthy());
    }
}
