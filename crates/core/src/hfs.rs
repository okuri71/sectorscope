//! Read-only HFS+ catalog preview and export.
//!
//! HFS+ is a B-tree filesystem: the volume header points at a catalog B-tree
//! whose keys are `(parentID, name)` and whose records are folders, files and
//! thread records. File records carry an 80-byte fork descriptor with up to
//! eight extents; further extents live in a second B-tree, the extent overflow
//! file. This module reads both trees, rebuilds the folder tree and hands the
//! resulting block runs to the shared export/verification pipeline.
//!
//! Scope is deliberately honest:
//!
//! * live files and folders come from the catalog B-tree, with full UTF-16
//!   names and paths rebuilt from the parent chain;
//! * extents beyond the eight inline descriptors are resolved through the
//!   extent overflow file;
//! * deleted entries are previewed from catalog nodes that are no longer part
//!   of the live leaf chain, because HFS+ removes the catalog record itself on
//!   delete;
//! * the allocation bitmap is used to tell intact deleted extents from ones
//!   that have been reallocated, so an export never claims a reused block;
//! * data forks are exported; a non-empty resource fork is reported, not
//!   guessed at.
//!
//! HFS+ is never written to. The source is opened read-only and every byte of
//! the export goes to a separate destination.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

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

const HFS_SIGNATURE: u16 = 0x482B;
const HFSX_SIGNATURE: u16 = 0x4858;
const VOLUME_HEADER_OFFSET: u64 = 1024;
const CATALOG_FILE_ID: u32 = 4;
const EXTENTS_FILE_ID: u32 = 3;
const ALLOCATION_FILE_ID: u32 = 6;
const ROOT_FOLDER_ID: u32 = 2;
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 2_000_000;
const MAX_BTREE_NODES: usize = 1_000_000;
const MAX_NODE_SIZE: u16 = 32 * 1024;
const MAX_STALE_NODES: u32 = 16_384;
const MAX_BITMAP_BYTES: u64 = 512 * 1024 * 1024;
/// Seconds between the HFS+ epoch (1904-01-01) and the Unix epoch.
const HFS_EPOCH_OFFSET: i64 = 2_082_844_800;

#[derive(Debug, Error)]
pub enum HfsError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not an HFS+ filesystem: {0}")]
    NotHfs(String),
    #[error("invalid HFS+ geometry: {0}")]
    Geometry(String),
    #[error("no salvageable entries")]
    Empty,
}

/// An 80-byte HFS+ fork descriptor: logical size plus up to eight extents.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HfsFork {
    logical_size: u64,
    extents: Vec<(u32, u32)>,
}

#[derive(Debug, Clone)]
struct HfsInfo {
    signature: u16,
    version: u16,
    block_size: u32,
    total_blocks: u64,
    free_blocks: u64,
    file_count: u32,
    folder_count: u32,
    created: Option<String>,
    modified: Option<String>,
    journaled: bool,
    catalog_fork: HfsFork,
    extents_fork: HfsFork,
    allocation_fork: HfsFork,
    warnings: Vec<String>,
}

impl HfsInfo {
    fn fs_name(&self) -> &'static str {
        if self.signature == HFSX_SIGNATURE {
            "HFSX"
        } else {
            "HFS+"
        }
    }

    fn to_fat_info(&self, label: Option<String>) -> FatInfo {
        FatInfo {
            kind: FatKind::HfsPlus,
            bytes_per_sector: self.block_size,
            sectors_per_cluster: 1,
            cluster_size: self.block_size,
            reserved_sectors: 0,
            num_fats: 0,
            fat_size_sectors: 0,
            root_entries: 0,
            total_sectors: self.total_blocks,
            root_cluster: ROOT_FOLDER_ID,
            first_data_sector: 0,
            cluster_count: self.total_blocks.min(u32::MAX as u64) as u32,
            media: 0xF8,
            volume_id: 0,
            volume_label: label,
            oem: self.fs_name().to_string(),
            fs_type_hint: self.fs_name().to_string(),
            hidden_sectors: 0,
            boot_signature: true,
            warnings: self.warnings.clone(),
        }
    }
}

/// One catalog record, already decoded far enough to plan the export.
#[derive(Debug, Clone)]
struct CatalogItem {
    parent_id: u32,
    name: String,
    file_id: u32,
    data_fork: HfsFork,
    resource_size: u64,
    modified: Option<String>,
}

struct HfsVolume {
    file: File,
    info: HfsInfo,
    bitmap: Option<Vec<u8>>,
    overflow: HashMap<(u16, u32, u32), (u32, u32)>,
    overflow_ready: bool,
}

/// Cheap signature check used to route a target to the HFS+ planner.
pub fn probe(target: &TargetInfo) -> bool {
    let Ok(file) = target.open() else {
        return false;
    };
    let mut volume_header = [0u8; 512];
    if read_at(&file, &mut volume_header, VOLUME_HEADER_OFFSET).is_err() {
        return false;
    }
    let signature = be16(&volume_header, 0);
    signature == HFS_SIGNATURE || signature == HFSX_SIGNATURE
}

impl HfsVolume {
    fn open(target: &TargetInfo) -> Result<Self, HfsError> {
        let mut file = target.open()?;
        let mut header = vec![0u8; VOLUME_HEADER_OFFSET as usize + 512];
        file.read_exact(&mut header)
            .map_err(|error| HfsError::NotHfs(format!("cannot read the volume header: {error}")))?;
        let info = parse_volume_header(&header[VOLUME_HEADER_OFFSET as usize..])?;
        Ok(Self {
            file,
            info,
            bitmap: None,
            overflow: HashMap::new(),
            overflow_ready: false,
        })
    }

    /// Read a number of bytes from a logical block offset across a run list.
    fn read_runs_at(
        &mut self,
        runs: &[ClusterRun],
        offset: u64,
        buffer: &mut [u8],
    ) -> io::Result<()> {
        let block_size = self.info.block_size as u64;
        let mut done = 0usize;
        let mut skip = offset;
        for run in runs {
            let run_bytes = run.count as u64 * block_size;
            if skip >= run_bytes {
                skip -= run_bytes;
                continue;
            }
            let mut within = skip;
            skip = 0;
            while done < buffer.len() && within < run_bytes {
                let block = run.start as u64 + within / block_size;
                let in_block = within % block_size;
                let take = (block_size - in_block).min((buffer.len() - done) as u64) as usize;
                if run.start == 0 {
                    buffer[done..done + take].fill(0);
                } else {
                    read_exact_at(
                        &self.file,
                        &mut buffer[done..done + take],
                        block * block_size + in_block,
                    )?;
                }
                done += take;
                within += take as u64;
            }
            if done == buffer.len() {
                return Ok(());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the block run list ended before the requested length",
        ))
    }

    fn read_node(
        &mut self,
        runs: &[ClusterRun],
        node_size: u16,
        index: u32,
    ) -> io::Result<Vec<u8>> {
        let mut node = vec![0u8; node_size as usize];
        self.read_runs_at(runs, index as u64 * node_size as u64, &mut node)?;
        Ok(node)
    }

    /// Append one extent, clamped to the volume and merged with its
    /// predecessor when the blocks are physically contiguous.
    fn append_extent(
        &self,
        runs: &mut Vec<ClusterRun>,
        start: u32,
        count: u32,
        warnings: &mut Vec<String>,
    ) {
        if count == 0 {
            return;
        }
        if start == 0 {
            warnings.push("an extent starts at block 0; it was ignored".to_string());
            return;
        }
        if start as u64 >= self.info.total_blocks {
            warnings.push(format!(
                "an extent starts at block {start}, past the {} block volume; it was ignored",
                self.info.total_blocks
            ));
            return;
        }
        let available = self.info.total_blocks - start as u64;
        let count = (count as u64).min(available) as u32;
        if count == 0 {
            return;
        }
        if let Some(last) = runs.last_mut() {
            if last.start.checked_add(last.count) == Some(start) {
                last.count = last.count.saturating_add(count);
                return;
            }
        }
        runs.push(ClusterRun { start, count });
    }

    fn inline_runs(&self, fork: &HfsFork, warnings: &mut Vec<String>) -> Vec<ClusterRun> {
        let mut runs = Vec::new();
        for (start, count) in &fork.extents {
            self.append_extent(&mut runs, *start, *count, warnings);
        }
        runs
    }

    /// Build the extent-overflow map once. Records are keyed by the logical
    /// block where their first extent starts, so a fork can be continued from
    /// exactly where its inline extents ended.
    fn load_overflow(&mut self, warnings: &mut Vec<String>) {
        if self.overflow_ready {
            return;
        }
        self.overflow_ready = true;
        let fork = self.info.extents_fork.clone();
        if fork.logical_size == 0 {
            return;
        }
        let runs = self.inline_runs(&fork, warnings);
        let header = match read_btree_header(self, &runs, "extents overflow") {
            Ok(header) => header,
            Err(error) => {
                warnings.push(format!(
                    "the extent overflow B-tree could not be read ({error}); fragmented forks stop at their inline extents"
                ));
                return;
            }
        };
        if header.first_leaf == 0 {
            return;
        }
        let leaves = match read_leaf_nodes(self, &runs, &header, warnings) {
            Ok(leaves) => leaves,
            Err(error) => {
                warnings.push(format!(
                    "the extent overflow leaf chain could not be read ({error})"
                ));
                return;
            }
        };
        for (_, node) in leaves {
            for (start, end) in node_records(&node) {
                let record = &node[start..end];
                let Some(key_len) = key_length(record) else {
                    continue;
                };
                if key_len < 12 {
                    continue;
                }
                let data_start = (2 + key_len + 1) & !1;
                if data_start + 8 > record.len() {
                    continue;
                }
                let fork_type = be16(record, 2);
                let file_id = be32(record, 6);
                let mut logical = be32(record, 10);
                for extent in 0..8 {
                    let at = data_start + extent * 8;
                    if at + 8 > record.len() {
                        break;
                    }
                    let start = be32(record, at);
                    let count = be32(record, at + 4);
                    if count == 0 {
                        break;
                    }
                    self.overflow
                        .entry((fork_type, file_id, logical))
                        .or_insert((start, count));
                    logical = logical.saturating_add(count);
                }
            }
        }
    }

    /// Resolve a fork's extents, following the extent overflow file when the
    /// eight inline descriptors do not cover the declared length.
    fn resolve_fork(
        &mut self,
        fork: &HfsFork,
        fork_type: u16,
        file_id: u32,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<ClusterRun>, HfsError> {
        let block_size = self.info.block_size as u64;
        let mut runs = Vec::new();
        let mut covered = 0u64;
        for (start, count) in &fork.extents {
            self.append_extent(&mut runs, *start, *count, warnings);
            covered += *count as u64 * block_size;
        }
        if covered >= fork.logical_size || fork.logical_size == 0 {
            return Ok(runs);
        }
        if fork_type == 0 && file_id == EXTENTS_FILE_ID {
            warnings.push(
                "the extent overflow file is itself fragmented beyond its inline extents; later records were not followed"
                    .to_string(),
            );
            return Ok(runs);
        }
        self.load_overflow(warnings);
        while covered < fork.logical_size {
            let logical = (covered / block_size).min(u32::MAX as u64) as u32;
            match self.overflow.get(&(fork_type, file_id, logical)).copied() {
                Some((start, count)) => {
                    self.append_extent(&mut runs, start, count, warnings);
                    covered = covered.saturating_add(count as u64 * block_size);
                }
                None => {
                    warnings.push(format!(
                        "fork {file_id}: no extent-overflow record for logical block {logical}; the fork is truncated"
                    ));
                    break;
                }
            }
        }
        Ok(runs)
    }

    fn load_bitmap(&mut self, fork: &HfsFork, warnings: &mut Vec<String>) -> Result<bool, HfsError> {
        if fork.logical_size == 0 {
            warnings.push("the allocation file is empty; deleted extents cannot be checked".to_string());
            return Ok(false);
        }
        if fork.logical_size > MAX_BITMAP_BYTES {
            warnings.push(format!(
                "the allocation bitmap is {} bytes; refusing to load more than {} MiB",
                fork.logical_size,
                MAX_BITMAP_BYTES / (1024 * 1024)
            ));
            return Ok(false);
        }
        let runs = self.resolve_fork(fork, 0, ALLOCATION_FILE_ID, warnings)?;
        let mut bytes = vec![0u8; fork.logical_size as usize];
        self.read_runs_at(&runs, 0, &mut bytes)?;
        self.bitmap = Some(bytes);
        Ok(true)
    }

    fn block_allocated(&self, block: u32) -> Option<bool> {
        let bytes = self.bitmap.as_ref()?;
        let byte = *bytes.get(block as usize / 8)?;
        Some((byte >> (7 - (block % 8))) & 1 == 1)
    }

    /// Preview file records left in catalog nodes that the live leaf chain no
    /// longer reaches. HFS+ deletes the catalog record on removal, so these
    /// stale nodes are the only offline trace of a deleted file.
    #[allow(clippy::too_many_arguments)]
    fn scan_stale_catalog(
        &mut self,
        runs: &[ClusterRun],
        header: &BTreeHeader,
        visited: &HashSet<u32>,
        live_ids: &HashSet<u32>,
        limit: u32,
        cancel: &AtomicBool,
        notes: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<CatalogItem>, HfsError> {
        let mut items = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut unreadable = 0u64;
        let scan = limit.min(header.total_nodes);
        for index in 0..scan {
            if index % 256 == 0 && cancel.load(Ordering::Relaxed) {
                break;
            }
            if visited.contains(&index) {
                continue;
            }
            let node = match self.read_node(runs, header.node_size, index) {
                Ok(node) => node,
                Err(_) => {
                    unreadable += 1;
                    if unreadable > 64 {
                        warnings.push(
                            "stopped the deleted preview after 64 unreadable catalog nodes"
                                .to_string(),
                        );
                        break;
                    }
                    continue;
                }
            };
            if (node[8] as i8) != -1 {
                continue;
            }
            for (start, end) in node_records(&node) {
                if items.len() + seen_ids.len() >= MAX_ENTRIES {
                    break;
                }
                let Some(item) = parse_file_item(&node[start..end]) else {
                    continue;
                };
                if live_ids.contains(&item.file_id) || !seen_ids.insert(item.file_id) {
                    continue;
                }
                items.push(item);
            }
        }
        if unreadable > 0 && unreadable <= 64 {
            warnings.push(format!(
                "{unreadable} catalog node(s) could not be read during the deleted preview"
            ));
        }
        if header.total_nodes > scan {
            notes.push(format!(
                "the deleted preview scanned the first {scan} of {} catalog nodes; older records may be missed",
                header.total_nodes
            ));
        }
        Ok(items)
    }

    /// Decide how much of a deleted file survives, using the allocation
    /// bitmap. Recovery stops before the first reallocated block.
    fn evaluate_deleted(
        &mut self,
        item: &CatalogItem,
        warnings: &mut Vec<String>,
    ) -> (EntryState, u64, Vec<ClusterRun>, Vec<String>) {
        let mut entry_warnings =
            vec!["the catalog record is gone; the parent path is unknown".to_string()];
        let size = item.data_fork.logical_size;
        if size == 0 {
            return (EntryState::Empty, 0, Vec::new(), entry_warnings);
        }
        let runs = match self.resolve_fork(&item.data_fork, 0, item.file_id, warnings) {
            Ok(runs) => runs,
            Err(error) => {
                entry_warnings.push(format!("the fork could not be read: {error}"));
                return (EntryState::Overwritten, 0, Vec::new(), entry_warnings);
            }
        };
        if runs.is_empty() {
            entry_warnings.push("no readable extents remain".to_string());
            return (EntryState::Overwritten, 0, Vec::new(), entry_warnings);
        }
        let block_size = self.info.block_size as u64;
        let mut free_bytes = 0u64;
        let mut reused = 0u64;
        let mut unknown = 0u64;
        'outer: for run in &runs {
            for block in run.start..run.start.saturating_add(run.count) {
                match self.block_allocated(block) {
                    Some(false) => free_bytes = free_bytes.saturating_add(block_size),
                    Some(true) => {
                        reused += 1;
                        break 'outer;
                    }
                    None => {
                        unknown += 1;
                        break 'outer;
                    }
                }
            }
        }
        let recoverable = free_bytes.min(size);
        if reused > 0 {
            entry_warnings.push(format!(
                "block {} is allocated to something else; recovery stops before it",
                runs.first().map(|run| run.start).unwrap_or(0)
            ));
        }
        if unknown > 0 {
            entry_warnings.push("the allocation bitmap does not cover this extent".to_string());
        }
        let state = if reused == 0 && unknown == 0 && recoverable >= size {
            EntryState::Ready
        } else if recoverable > 0 {
            EntryState::Partial
        } else {
            EntryState::Overwritten
        };
        (state, recoverable, runs, entry_warnings)
    }
}

#[derive(Debug, Clone, Copy)]
struct BTreeHeader {
    node_size: u16,
    first_leaf: u32,
    total_nodes: u32,
    leaf_records: u32,
}

fn parse_volume_header(header: &[u8]) -> Result<HfsInfo, HfsError> {
    if header.len() < 512 {
        return Err(HfsError::NotHfs(
            "the volume header is shorter than 512 bytes".to_string(),
        ));
    }
    let signature = be16(header, 0);
    if signature != HFS_SIGNATURE && signature != HFSX_SIGNATURE {
        return Err(HfsError::NotHfs(format!(
            "volume signature 0x{signature:04X} is not HFS+ (`H+`) or HFSX (`HX`)"
        )));
    }
    let version = be16(header, 2);
    let block_size = be32(header, 40);
    if block_size < 512 || block_size > 1024 * 1024 || !block_size.is_power_of_two() {
        return Err(HfsError::Geometry(format!(
            "implausible allocation block size {block_size}"
        )));
    }
    let total_blocks = be32(header, 44) as u64;
    if total_blocks == 0 {
        return Err(HfsError::Geometry(
            "the volume declares zero allocation blocks".to_string(),
        ));
    }
    let free_blocks = be32(header, 48) as u64;
    let file_count = be32(header, 32);
    let folder_count = be32(header, 36);
    let attributes = be32(header, 4);
    let catalog_fork = parse_fork(&header[272..352]);
    if catalog_fork.logical_size == 0 || catalog_fork.extents.is_empty() {
        return Err(HfsError::Geometry(
            "the catalog file has no extents".to_string(),
        ));
    }

    let mut warnings = Vec::new();
    if free_blocks > total_blocks {
        warnings.push(format!(
            "the header claims {free_blocks} free blocks of {total_blocks}"
        ));
    }
    if signature == HFSX_SIGNATURE {
        if version != 5 {
            warnings.push(format!("HFSX volume declares version {version}, not 5"));
        }
    } else if version != 4 {
        warnings.push(format!("HFS+ volume declares version {version}, not 4"));
    }
    Ok(HfsInfo {
        signature,
        version,
        block_size,
        total_blocks,
        free_blocks,
        file_count,
        folder_count,
        created: hfs_timestamp(be32(header, 16)),
        modified: hfs_timestamp(be32(header, 20)),
        journaled: attributes & 0x2000 != 0,
        catalog_fork,
        extents_fork: parse_fork(&header[192..272]),
        allocation_fork: parse_fork(&header[112..192]),
        warnings,
    })
}

fn parse_fork(bytes: &[u8]) -> HfsFork {
    if bytes.len() < 80 {
        return HfsFork::default();
    }
    let mut extents = Vec::new();
    for index in 0..8 {
        let at = 16 + index * 8;
        let start = be32(bytes, at);
        let count = be32(bytes, at + 4);
        if count != 0 {
            extents.push((start, count));
        }
    }
    HfsFork {
        logical_size: be64(bytes, 0),
        extents,
    }
}

fn read_btree_header(
    volume: &mut HfsVolume,
    runs: &[ClusterRun],
    label: &str,
) -> Result<BTreeHeader, HfsError> {
    let mut node = vec![0u8; 512];
    volume.read_runs_at(runs, 0, &mut node)?;
    if node[8] != 1 {
        return Err(HfsError::Geometry(format!(
            "the {label} B-tree node 0 is not a header node (kind {})",
            node[8] as i8
        )));
    }
    let node_size = be16(&node, 14 + 18);
    if node_size < 512 || node_size > MAX_NODE_SIZE || !node_size.is_power_of_two() {
        return Err(HfsError::Geometry(format!(
            "implausible {label} B-tree node size {node_size}"
        )));
    }
    Ok(BTreeHeader {
        node_size,
        first_leaf: be32(&node, 14 + 10),
        total_nodes: be32(&node, 14 + 22),
        leaf_records: be32(&node, 14 + 6),
    })
}

fn read_leaf_nodes(
    volume: &mut HfsVolume,
    runs: &[ClusterRun],
    header: &BTreeHeader,
    warnings: &mut Vec<String>,
) -> Result<Vec<(u32, Vec<u8>)>, HfsError> {
    let mut nodes = Vec::new();
    let mut index = header.first_leaf;
    let mut seen = HashSet::new();
    let mut looped = false;
    while index != 0 && (index as u64) < header.total_nodes as u64 {
        if !seen.insert(index) {
            looped = true;
            break;
        }
        if nodes.len() >= MAX_BTREE_NODES {
            warnings.push(format!(
                "stopped after {MAX_BTREE_NODES} catalog leaf nodes"
            ));
            break;
        }
        let node = volume.read_node(runs, header.node_size, index)?;
        if (node[8] as i8) != -1 {
            warnings.push(format!(
                "the catalog leaf chain points at node {index}, which is not a leaf"
            ));
            break;
        }
        let next = be32(&node, 0);
        nodes.push((index, node));
        index = next;
    }
    if looped {
        warnings.push("the catalog leaf chain loops back on itself".to_string());
    }
    Ok(nodes)
}

/// Record boundaries within a B-tree node, derived by sorting the offset
/// table so it does not matter whether the table was written forwards or
/// backwards.
fn node_records(node: &[u8]) -> Vec<(usize, usize)> {
    if node.len() < 16 {
        return Vec::new();
    }
    let count = be16(node, 12) as usize;
    if count == 0 || node.len() < 14 + (count + 1) * 2 {
        return Vec::new();
    }
    let table = node.len() - (count + 1) * 2;
    let mut offsets = Vec::with_capacity(count + 1);
    for index in 0..=count {
        offsets.push(be16(node, table + index * 2) as usize);
    }
    offsets.sort_unstable();
    offsets.dedup();
    let mut records = Vec::new();
    for pair in offsets.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= 14 && start < end && end <= node.len() {
            records.push((start, end));
        }
    }
    records
}

fn key_length(record: &[u8]) -> Option<usize> {
    if record.len() < 2 {
        return None;
    }
    let length = be16(record, 0) as usize;
    if 2 + length > record.len() {
        return None;
    }
    Some(length)
}

/// Decode a catalog key: `(parentID, name)` plus the offset where the record
/// data starts (keys are padded to an even length).
fn parse_catalog_key(record: &[u8]) -> Option<(u32, String, usize)> {
    let key_len = key_length(record)?;
    if key_len < 6 {
        return None;
    }
    let parent_id = be32(record, 2);
    let name_length = (be16(record, 6) as usize).min(255);
    let name_end = 8 + name_length * 2;
    if name_end > record.len() {
        return None;
    }
    let name = utf16be(&record[8..name_end]);
    let data_start = (2 + key_len + 1) & !1;
    if data_start + 2 > record.len() {
        return None;
    }
    Some((parent_id, name, data_start))
}

fn parse_file_item(record: &[u8]) -> Option<CatalogItem> {
    let (parent_id, name, data_start) = parse_catalog_key(record)?;
    if be16(record, data_start) != 2 || data_start + 264 > record.len() {
        return None;
    }
    Some(CatalogItem {
        parent_id,
        name,
        file_id: be32(record, data_start + 8),
        modified: hfs_timestamp(be32(record, data_start + 16)),
        data_fork: parse_fork(&record[data_start + 104..data_start + 184]),
        resource_size: be64(record, data_start + 184),
    })
}

fn parse_thread_name(record: &[u8], data_start: usize) -> Option<String> {
    if data_start + 10 > record.len() {
        return None;
    }
    let length = (be16(record, data_start + 8) as usize).min(255);
    let end = data_start + 10 + length * 2;
    if end > record.len() {
        return None;
    }
    Some(utf16be(&record[data_start + 10..end]))
}

fn folder_paths(folders: &HashMap<u32, (u32, String)>) -> HashMap<u32, String> {
    let mut paths = HashMap::new();
    paths.insert(ROOT_FOLDER_ID, String::new());
    for &id in folders.keys() {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current = id;
        let mut prefix = None;
        loop {
            if let Some(path) = paths.get(&current) {
                prefix = Some(path.clone());
                break;
            }
            if !seen.insert(current) || chain.len() > MAX_DEPTH {
                break;
            }
            let Some((parent, _)) = folders.get(&current) else {
                break;
            };
            chain.push(current);
            if *parent == current || *parent == 1 {
                break;
            }
            current = *parent;
        }
        let mut path = prefix.unwrap_or_default();
        for &folder in chain.iter().rev() {
            if let Some((_, name)) = folders.get(&folder) {
                if !name.is_empty() {
                    path = if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    };
                }
            }
            paths.insert(folder, path.clone());
        }
    }
    paths
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        parent.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

pub fn plan<F>(
    target: &TargetInfo,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvagePlan, HfsError>
where
    F: FnMut(&SalvageSnapshot),
{
    if target.size_bytes == 0 {
        return Err(HfsError::NotHfs("target has zero size".to_string()));
    }
    let mut volume = HfsVolume::open(target)?;
    let info = volume.info.clone();
    let mut notes = vec![
        "The source is opened read-only; every byte is written to the destination only."
            .to_string(),
        format!(
            "{} version {} with {}-byte allocation blocks; {} blocks, {} files, {} folders.",
            info.fs_name(),
            info.version,
            info.block_size,
            info.total_blocks,
            info.file_count,
            info.folder_count
        ),
        format!(
            "{} of {} allocation blocks are free according to the volume header.",
            info.free_blocks, info.total_blocks
        ),
    ];
    if info.journaled {
        notes.push(
            "The volume is journaled; the journal was not replayed, so the catalog may be one transaction behind."
                .to_string(),
        );
    }
    if let Some(created) = &info.created {
        notes.push(format!("Volume created {created}."));
    }
    if let Some(modified) = &info.modified {
        notes.push(format!("Volume last modified {modified}."));
    }
    for warning in &info.warnings {
        notes.push(format!("warning: {warning}"));
    }

    let mut warnings = Vec::new();
    let catalog_runs =
        volume.resolve_fork(&info.catalog_fork, 0, CATALOG_FILE_ID, &mut warnings)?;
    let header = read_btree_header(&mut volume, &catalog_runs, "catalog")?;
    if header.first_leaf == 0 || header.leaf_records == 0 {
        return Err(HfsError::Geometry(
            "the catalog B-tree has no leaf records".to_string(),
        ));
    }
    let leaves = read_leaf_nodes(&mut volume, &catalog_runs, &header, &mut warnings)?;
    if leaves.is_empty() {
        return Err(HfsError::Geometry(
            "the catalog leaf chain is empty".to_string(),
        ));
    }

    let mut folders: HashMap<u32, (u32, String)> = HashMap::new();
    let mut live: Vec<CatalogItem> = Vec::new();
    let mut live_ids = HashSet::new();
    let mut visited = HashSet::new();
    let mut label = None;
    for (index, node) in &leaves {
        visited.insert(*index);
        for (start, end) in node_records(node) {
            let record = &node[start..end];
            let Some((parent_id, name, data_start)) = parse_catalog_key(record) else {
                continue;
            };
            match be16(record, data_start) {
                1 => {
                    if data_start + 104 <= record.len() {
                        let folder_id = be32(record, data_start + 8);
                        folders.insert(folder_id, (parent_id, name));
                    }
                }
                2 => {
                    if let Some(item) = parse_file_item(record) {
                        live_ids.insert(item.file_id);
                        live.push(item);
                    }
                }
                3 => {
                    if parent_id == ROOT_FOLDER_ID {
                        if let Some(name) = parse_thread_name(record, data_start) {
                            if !name.is_empty() {
                                label = Some(name);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !folders.contains_key(&ROOT_FOLDER_ID) {
        folders.insert(ROOT_FOLDER_ID, (1, String::new()));
        warnings.push("the root folder record is missing; paths are anchored at the volume".to_string());
    }
    if let Some(label) = &label {
        notes.push(format!("Volume label: {label}"));
    }

    let virtual_paths = folder_paths(&folders);
    let mut entries = Vec::new();
    let mut directories = Vec::new();
    for (folder_id, (_, name)) in &folders {
        if *folder_id == ROOT_FOLDER_ID || name.is_empty() {
            continue;
        }
        directories.push(DirRecord {
            path: virtual_paths
                .get(folder_id)
                .cloned()
                .unwrap_or_else(|| name.clone()),
            kind: EntryKind::Live,
            start_cluster: *folder_id,
            data_length: 0,
            no_fat_chain: true,
            modified: None,
            warnings: Vec::new(),
        });
    }

    let mut meter = Meter::new();
    let mut last_emit = Instant::now();
    for item in &live {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if entries.len() + directories.len() >= MAX_ENTRIES {
            warnings.push(format!("stopped after {MAX_ENTRIES} entries"));
            break;
        }
        let parent_path = virtual_paths
            .get(&item.parent_id)
            .cloned()
            .unwrap_or_default();
        let path = join_path(&parent_path, &item.name);
        let mut entry_warnings = Vec::new();
        if item.resource_size > 0 {
            entry_warnings.push(format!(
                "the resource fork ({} bytes) is not exported; only the data fork is",
                item.resource_size
            ));
        }
        let runs = match volume.resolve_fork(&item.data_fork, 0, item.file_id, &mut warnings) {
            Ok(runs) => runs,
            Err(error) => {
                entry_warnings.push(format!("the data fork could not be read: {error}"));
                Vec::new()
            }
        };
        let capacity: u64 = runs
            .iter()
            .map(|run| run.count as u64 * info.block_size as u64)
            .sum();
        let size = item.data_fork.logical_size;
        let state = if size == 0 {
            EntryState::Empty
        } else if runs.is_empty() {
            EntryState::Overwritten
        } else if capacity < size {
            entry_warnings.push(format!(
                "the extents cover {capacity} of {size} bytes; the rest is missing"
            ));
            EntryState::Partial
        } else {
            EntryState::Ready
        };
        entries.push(FatEntry {
            id: 0,
            no_fat_chain: true,
            path,
            name: item.name.clone(),
            kind: EntryKind::Live,
            state,
            attributes: 0x20,
            size,
            recoverable_size: capacity.min(size),
            start_cluster: runs.first().map(|run| run.start).unwrap_or(0),
            contiguous: runs.len() <= 1,
            runs,
            modified: item.modified.clone(),
            deleted_name_reconstructed: false,
            warnings: entry_warnings,
        });
        if last_emit.elapsed().as_millis() >= 200 {
            let sample = meter.observe(
                Stage::Salvaging,
                (entries.len() + directories.len()) as u64,
                None,
            );
            on_progress(&SalvageSnapshot {
                sample,
                phase: "plan".to_string(),
                entries_found: entries.len() as u64,
                files_written: 0,
                bytes_done: 0,
                total_bytes: None,
                current_path: entries.last().map(|entry| entry.path.clone()),
                finished: false,
                cancelled: false,
            });
            last_emit = Instant::now();
        }
    }

    if options.include_deleted && !cancel.load(Ordering::Relaxed) {
        match volume.load_bitmap(&info.allocation_fork, &mut warnings) {
            Ok(true) => {
                let stale = volume.scan_stale_catalog(
                    &catalog_runs,
                    &header,
                    &visited,
                    &live_ids,
                    MAX_STALE_NODES,
                    cancel,
                    &mut notes,
                    &mut warnings,
                )?;
                if stale.is_empty() {
                    notes.push(
                        "no stale catalog records were found; HFS+ removes the record on delete, so there is nothing older to preview"
                            .to_string(),
                    );
                } else {
                    notes.push(format!(
                        "{} deleted catalog record(s) previewed from stale B-tree nodes; parent paths are unknown",
                        stale.len()
                    ));
                }
                for item in stale {
                    let (state, recoverable, runs, entry_warnings) =
                        volume.evaluate_deleted(&item, &mut warnings);
                    entries.push(FatEntry {
                        id: 0,
                        no_fat_chain: true,
                        path: item.name.clone(),
                        name: item.name,
                        kind: EntryKind::Deleted,
                        state,
                        attributes: 0x20,
                        size: item.data_fork.logical_size,
                        recoverable_size: recoverable,
                        start_cluster: item
                            .data_fork
                            .extents
                            .first()
                            .map(|extent| extent.0)
                            .unwrap_or(0),
                        contiguous: runs.len() <= 1,
                        runs,
                        modified: item.modified,
                        deleted_name_reconstructed: false,
                        warnings: entry_warnings,
                    });
                }
            }
            Ok(false) => notes.push(
                "deleted preview skipped: the allocation bitmap is unavailable".to_string(),
            ),
            Err(error) => warnings.push(format!(
                "the allocation bitmap could not be read ({error}); deleted preview skipped"
            )),
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _sample = meter.observe(Stage::Salvaging, entries.len() as u64, None);
        return Ok(empty_plan(target, options, &info, label, notes, true, warnings));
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
        fat: info.to_fat_info(label),
        options: options.clone(),
        entries,
        directories,
        totals,
        space: estimate,
        notes,
        warnings,
        cancelled: false,
    })
}

fn empty_plan(
    target: &TargetInfo,
    options: &SalvageOptions,
    info: &HfsInfo,
    label: Option<String>,
    notes: Vec<String>,
    cancelled: bool,
    warnings: Vec<String>,
) -> SalvagePlan {
    let estimate = space::estimate(&[], 0, 64 * 1024, &options.destination);
    SalvagePlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        fat: info.to_fat_info(label),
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
        totals.recoverable_bytes = totals
            .recoverable_bytes
            .saturating_add(entry.recoverable_size);
        match entry.state {
            EntryState::Ready => totals.ready += 1,
            EntryState::Partial => totals.partial += 1,
            EntryState::Overwritten => totals.overwritten += 1,
            EntryState::Empty => totals.empty += 1,
        }
    }
    totals
}

/// Convert an HFS+ timestamp (seconds since 1904-01-01) to RFC 3339.
fn hfs_timestamp(stamp: u32) -> Option<String> {
    if stamp == 0 {
        return None;
    }
    let seconds = stamp as i64 - HFS_EPOCH_OFFSET;
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        remainder / 3600,
        (remainder % 3600) / 60,
        remainder % 60
    ))
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn utf16be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn be16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn be64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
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
    const TOTAL_BLOCKS: usize = 1024;
    const BITMAP_BLOCK: u32 = 4;
    const EXTENTS_BLOCK: u32 = 5;
    const CATALOG_BLOCK: u32 = 8;
    const HELLO_BLOCK: u32 = 100;
    const GONE_BLOCK: u32 = 102;
    const NESTED_BLOCK: u32 = 103;
    const NODE_SIZE: usize = 1024;

    fn set_be16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
    }

    fn set_be32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn set_be64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
    }

    fn fork_bytes(logical_size: u64, extents: &[(u32, u32)]) -> Vec<u8> {
        let mut bytes = vec![0u8; 80];
        set_be64(&mut bytes, 0, logical_size);
        set_be32(&mut bytes, 8, 4096);
        let total: u32 = extents.iter().map(|(_, count)| *count).sum();
        set_be32(&mut bytes, 12, total);
        for (index, (start, count)) in extents.iter().enumerate() {
            set_be32(&mut bytes, 16 + index * 8, *start);
            set_be32(&mut bytes, 20 + index * 8, *count);
        }
        bytes
    }

    fn btree_header_node(first_leaf: u32, total_nodes: u32, leaf_records: u32) -> Vec<u8> {
        let mut node = vec![0u8; NODE_SIZE];
        node[8] = 1;
        set_be16(&mut node, 12, 3);
        let record = 14;
        set_be32(&mut node, record + 10, first_leaf);
        set_be32(&mut node, record + 14, first_leaf);
        set_be16(&mut node, record + 18, NODE_SIZE as u16);
        set_be16(&mut node, record + 20, 516);
        set_be32(&mut node, record + 22, total_nodes);
        set_be32(&mut node, record + 6, leaf_records);
        node
    }

    fn leaf_node(records: &[Vec<u8>]) -> Vec<u8> {
        let mut node = vec![0u8; NODE_SIZE];
        node[8] = 0xFF;
        node[9] = 1;
        set_be16(&mut node, 12, records.len() as u16);
        let mut position = 14usize;
        let mut offsets = Vec::new();
        for record in records {
            offsets.push(position);
            node[position..position + record.len()].copy_from_slice(record);
            position += record.len();
        }
        offsets.push(position);
        offsets.sort_unstable();
        let table = NODE_SIZE - (records.len() + 1) * 2;
        for (index, offset) in offsets.iter().enumerate() {
            set_be16(&mut node, table + index * 2, *offset as u16);
        }
        node
    }

    fn catalog_key(parent: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let key_len = 6 + units.len() * 2;
        let mut key = vec![0u8; 2 + key_len];
        set_be16(&mut key, 0, key_len as u16);
        set_be32(&mut key, 2, parent);
        set_be16(&mut key, 6, units.len() as u16);
        for (index, unit) in units.iter().enumerate() {
            set_be16(&mut key, 8 + index * 2, *unit);
        }
        key
    }

    fn folder_record(parent: u32, name: &str, folder_id: u32) -> Vec<u8> {
        let mut record = catalog_key(parent, name);
        record.extend(vec![0u8; 104]);
        let start = record.len() - 104;
        set_be16(&mut record, start, 1);
        set_be32(&mut record, start + 8, folder_id);
        record
    }

    fn folder_thread(folder_id: u32, parent: u32, name: &str) -> Vec<u8> {
        let mut record = catalog_key(folder_id, "");
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut data = vec![0u8; 10 + units.len() * 2];
        set_be16(&mut data, 0, 3);
        set_be32(&mut data, 4, parent);
        set_be16(&mut data, 8, units.len() as u16);
        for (index, unit) in units.iter().enumerate() {
            set_be16(&mut data, 10 + index * 2, *unit);
        }
        record.extend(data);
        record
    }

    fn file_record(
        parent: u32,
        name: &str,
        file_id: u32,
        size: u64,
        extents: &[(u32, u32)],
        modified: u32,
    ) -> Vec<u8> {
        let mut record = catalog_key(parent, name);
        let mut data = vec![0u8; 264];
        set_be16(&mut data, 0, 2);
        set_be32(&mut data, 8, file_id);
        set_be32(&mut data, 16, modified);
        data[104..184].copy_from_slice(&fork_bytes(size, extents));
        record.extend(data);
        record
    }

    fn overflow_record(fork_type: u16, file_id: u32, start_block: u32, extents: &[(u32, u32)]) -> Vec<u8> {
        let mut record = vec![0u8; 2 + 12];
        set_be16(&mut record, 0, 12);
        set_be16(&mut record, 2, fork_type);
        set_be32(&mut record, 6, file_id);
        set_be32(&mut record, 10, start_block);
        for (index, (start, count)) in extents.iter().enumerate() {
            let at = 14 + index * 8;
            record.resize(at + 8, 0);
            set_be32(&mut record, at, *start);
            set_be32(&mut record, at + 4, *count);
        }
        record
    }

    fn set_bitmap(bitmap: &mut [u8], block: u32) {
        bitmap[block as usize / 8] |= 1 << (7 - (block % 8));
    }

    /// Build a small HFS+ image whose catalog fork deliberately continues in
    /// the extent overflow file, with a live file, a nested file and a deleted
    /// file left in an unlinked catalog node.
    fn build_hfs(path: &Path, gone_allocated: bool) -> Vec<u8> {
        let mut image = vec![0u8; TOTAL_BLOCKS * BLOCK];
        let header = 1024;
        set_be16(&mut image, header, HFS_SIGNATURE);
        set_be16(&mut image, header + 2, 4);
        set_be32(&mut image, header + 16, 3_800_000_000);
        set_be32(&mut image, header + 20, 3_800_100_000);
        set_be32(&mut image, header + 32, 3);
        set_be32(&mut image, header + 36, 2);
        set_be32(&mut image, header + 40, BLOCK as u32);
        set_be32(&mut image, header + 44, TOTAL_BLOCKS as u32);
        set_be32(&mut image, header + 48, 1900);
        image[header + 112..header + 192]
            .copy_from_slice(&fork_bytes(TOTAL_BLOCKS as u64 / 8, &[(BITMAP_BLOCK, 1)]));
        image[header + 192..header + 272]
            .copy_from_slice(&fork_bytes((NODE_SIZE * 2) as u64, &[(EXTENTS_BLOCK, 2)]));
        image[header + 272..header + 352]
            .copy_from_slice(&fork_bytes((NODE_SIZE * 3) as u64, &[(CATALOG_BLOCK, 1)]));

        let mut bitmap = vec![0u8; TOTAL_BLOCKS / 8];
        for block in [
            0,
            1,
            BITMAP_BLOCK,
            EXTENTS_BLOCK,
            EXTENTS_BLOCK + 1,
            CATALOG_BLOCK,
            CATALOG_BLOCK + 1,
            CATALOG_BLOCK + 2,
            HELLO_BLOCK,
            NESTED_BLOCK,
        ] {
            set_bitmap(&mut bitmap, block);
        }
        if gone_allocated {
            set_bitmap(&mut bitmap, GONE_BLOCK);
        }
        let bitmap_offset = BITMAP_BLOCK as usize * BLOCK;
        image[bitmap_offset..bitmap_offset + bitmap.len()].copy_from_slice(&bitmap);

        let extents_header = btree_header_node(1, 2, 1);
        let extents_leaf = leaf_node(&[overflow_record(0, CATALOG_FILE_ID, 1, &[(9, 2)])]);
        let extents_offset = EXTENTS_BLOCK as usize * BLOCK;
        image[extents_offset..extents_offset + NODE_SIZE].copy_from_slice(&extents_header);
        image[extents_offset + NODE_SIZE..extents_offset + NODE_SIZE * 2]
            .copy_from_slice(&extents_leaf);

        let catalog_header = btree_header_node(1, 3, 5);
        let live_leaf = leaf_node(&[
            folder_record(1, "", ROOT_FOLDER_ID),
            folder_thread(ROOT_FOLDER_ID, 1, "TESTVOL"),
            folder_record(ROOT_FOLDER_ID, "sub", 18),
            file_record(ROOT_FOLDER_ID, "hello.txt", 16, 400, &[(HELLO_BLOCK, 1)], 3_800_200_000),
            file_record(18, "nested.bin", 19, 100, &[(NESTED_BLOCK, 1)], 3_800_200_000),
        ]);
        let stale_leaf = leaf_node(&[file_record(
            ROOT_FOLDER_ID,
            "gone.txt",
            17,
            300,
            &[(GONE_BLOCK, 1)],
            3_800_200_000,
        )]);
        let catalog_offset = CATALOG_BLOCK as usize * BLOCK;
        image[catalog_offset..catalog_offset + NODE_SIZE].copy_from_slice(&catalog_header);
        image[catalog_offset + NODE_SIZE..catalog_offset + NODE_SIZE * 2]
            .copy_from_slice(&live_leaf);
        image[catalog_offset + NODE_SIZE * 2..catalog_offset + NODE_SIZE * 3]
            .copy_from_slice(&stale_leaf);

        image[HELLO_BLOCK as usize * BLOCK..][..400].fill(0xA1);
        image[GONE_BLOCK as usize * BLOCK..][..300].fill(0xB2);
        image[NESTED_BLOCK as usize * BLOCK..][..100].fill(0xC3);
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
    fn parses_the_hfs_volume_header() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hfs.img");
        build_hfs(&source, false);
        let target = device::inspect_target(&source).unwrap();
        assert!(probe(&target));
        let volume = HfsVolume::open(&target).unwrap();
        assert_eq!(volume.info.block_size, BLOCK as u32);
        assert_eq!(volume.info.total_blocks, TOTAL_BLOCKS as u64);
        assert_eq!(volume.info.version, 4);
        assert_eq!(volume.info.file_count, 3);
        assert_eq!(volume.info.fs_name(), "HFS+");
        assert_eq!(volume.info.catalog_fork.logical_size, (NODE_SIZE * 3) as u64);
        assert_eq!(volume.info.catalog_fork.extents, vec![(CATALOG_BLOCK, 1)]);
        assert_eq!(
            volume.info.created.as_deref(),
            Some("2024-05-31T11:33:20")
        );
    }

    #[test]
    fn rejects_a_non_hfs_image() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("plain.img");
        std::fs::write(&source, vec![0u8; 4096]).unwrap();
        let target = device::inspect_target(&source).unwrap();
        assert!(!probe(&target));
        assert!(matches!(HfsVolume::open(&target), Err(HfsError::NotHfs(_))));
    }

    #[test]
    fn plans_paths_through_the_extent_overflow_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hfs.img");
        let image = build_hfs(&source, false);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let cancel = AtomicBool::new(false);

        let plan = plan(&target, &options(&destination), &cancel, |_| {}).unwrap();
        assert_eq!(plan.fat.kind, FatKind::HfsPlus);
        // The shared dispatcher must route `H+` images here, not to FAT.
        let routed = crate::salvage::plan(&target, &options(&destination), &cancel, |_| {}).unwrap();
        assert_eq!(routed.fat.kind, FatKind::HfsPlus);
        assert_eq!(routed.entries.len(), plan.entries.len());
        assert_eq!(plan.fat.volume_label.as_deref(), Some("TESTVOL"));
        assert_eq!(plan.fat.cluster_size, BLOCK as u32);
        assert_eq!(plan.fat.cluster_count, TOTAL_BLOCKS as u32);

        assert!(plan
            .directories
            .iter()
            .any(|dir| dir.path == "sub" && dir.kind == EntryKind::Live));

        let hello = plan
            .entries
            .iter()
            .find(|entry| entry.path == "hello.txt")
            .unwrap();
        assert_eq!(hello.state, EntryState::Ready);
        assert_eq!(hello.size, 400);
        assert_eq!(hello.runs.len(), 1);
        assert_eq!((hello.runs[0].start, hello.runs[0].count), (HELLO_BLOCK, 1));

        let nested = plan
            .entries
            .iter()
            .find(|entry| entry.path == "sub/nested.bin")
            .unwrap();
        assert_eq!(nested.state, EntryState::Ready);
        assert_eq!(nested.start_cluster, NESTED_BLOCK);

        let gone = plan
            .entries
            .iter()
            .find(|entry| entry.path == "gone.txt")
            .unwrap();
        assert_eq!(gone.kind, EntryKind::Deleted);
        assert_eq!(gone.state, EntryState::Ready);
        assert_eq!(gone.recoverable_size, 300);

        // The catalog fork's inline extent covers one block; the other two
        // nodes arrived through the extent overflow record.
        assert_eq!(plan.fat.root_cluster, ROOT_FOLDER_ID);

        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 800);
        assert_eq!(
            std::fs::read(destination.join("live/hello.txt")).unwrap(),
            image[HELLO_BLOCK as usize * BLOCK..][..400]
        );
        assert_eq!(
            std::fs::read(destination.join("live/sub/nested.bin")).unwrap(),
            image[NESTED_BLOCK as usize * BLOCK..][..100]
        );
        assert_eq!(
            std::fs::read(destination.join("deleted/gone.txt")).unwrap(),
            image[GONE_BLOCK as usize * BLOCK..][..300]
        );

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 3);
        assert_eq!(verify.skipped, 0);
        assert!(verify.healthy());
    }

    #[test]
    fn deleted_file_with_a_reallocated_block_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hfs.img");
        build_hfs(&source, true);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let cancel = AtomicBool::new(false);

        let plan = plan(&target, &options(&destination), &cancel, |_| {}).unwrap();
        let gone = plan
            .entries
            .iter()
            .find(|entry| entry.path == "gone.txt")
            .unwrap();
        assert_eq!(gone.kind, EntryKind::Deleted);
        assert_eq!(gone.state, EntryState::Overwritten);
        assert_eq!(gone.recoverable_size, 0);
        assert!(!gone.is_exportable(false));

        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 500);
        assert_eq!(report.skipped, 1);
        assert!(!destination.join("deleted/gone.txt").exists());
        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 2);
        assert_eq!(verify.skipped, 1);
        assert!(verify.healthy());
    }
}
