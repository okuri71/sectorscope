//! Gated in-place re-link for FAT12/16/32 and exFAT, with an undo journal.
//!
//! The default repair path remains *export first, restore to a different
//! disk*. This module adds the opt-in alternative: take a deleted entry from a
//! verified export, rebuild its chain/allocation metadata if the clusters are
//! still free, and write a fresh root-directory entry (or exFAT entry set)
//! pointing at the recovered data.
//!
//! Nothing here runs by accident:
//!
//! * the manifest must verify as healthy;
//! * the plan is built first and is the default output (dry run);
//! * applying requires an unmounted target, a backup acknowledgement, root for
//!   a block device, and the exact `REPAIR <device>` confirmation;
//! * every sector that will change is copied into a journal before the first
//!   write, and `undo` restores those before-images byte for byte.
//!
//! exFAT writes the allocation bitmap, a checksummed `0x85`/`0xC0`/`0xC1`
//! entry set, and FAT links only for fragmented runs. Other filesystems are
//! reported as unsupported rather than guessed.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::TargetInfo;
use crate::fat::{
    self, ClusterRun, EntryState, FatInfo, FatKind, SalvagePlan, SalvageReport,
};
use crate::partition::crc32;
use crate::report;
use crate::safety::{self, SafetyError};
use crate::util;
use crate::REPORT_SCHEMA;

const MAX_FAT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHAIN: usize = 1_000_000;
const DEFAULT_TIME: u16 = 0x6000;
const DEFAULT_DATE: u16 = 0x5A21;
const JOURNAL_NAME: &str = "sectorscope-relink-journal.json";

#[derive(Debug, Error)]
pub enum RelinkError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error(transparent)]
    Safety(#[from] SafetyError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedWrite {
    pub offset: u64,
    pub length: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelinkEntry {
    pub id: usize,
    pub original_path: String,
    pub new_name: String,
    pub size: u64,
    pub state: EntryState,
    pub runs: Vec<ClusterRun>,
    pub directory_offset: u64,
    pub fat_links: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelinkPlan {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub target: TargetInfo,
    pub source_size: u64,
    pub manifest_path: PathBuf,
    pub tree_path: PathBuf,
    pub journal_path: PathBuf,
    pub filesystem: FatInfo,
    pub entries: Vec<RelinkEntry>,
    pub writes: Vec<PlannedWrite>,
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WriteOp {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct RelinkPrepared {
    pub plan: RelinkPlan,
    pub writes: Vec<WriteOp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoEntry {
    pub offset: u64,
    pub length: u64,
    pub crc32: u32,
    pub original_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoJournal {
    pub schema: u32,
    pub tool_version: String,
    pub created_at: String,
    pub target: TargetInfo,
    pub device_size: u64,
    pub manifest_path: PathBuf,
    pub entries: Vec<UndoEntry>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub backup_ack: bool,
    pub confirmation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelinkReport {
    pub schema: u32,
    pub tool_version: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub journal_path: PathBuf,
    pub files_relinked: u64,
    pub bytes_written: u64,
    pub writes: u64,
    pub verified_writes: u64,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoReport {
    pub schema: u32,
    pub tool_version: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub journal_path: PathBuf,
    pub sectors: u64,
    pub bytes_written: u64,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
struct FatTable {
    kind: FatKind,
    bytes: Vec<u8>,
}

impl FatTable {
    fn get(&self, cluster: u32) -> u32 {
        match self.kind {
            FatKind::Fat12 => {
                let index = cluster as usize + cluster as usize / 2;
                if index + 1 >= self.bytes.len() {
                    return 0;
                }
                let word = u16::from_le_bytes([self.bytes[index], self.bytes[index + 1]]) as u32;
                if cluster & 1 == 0 {
                    word & 0x0FFF
                } else {
                    (word >> 4) & 0x0FFF
                }
            }
            FatKind::Fat16 => {
                let index = cluster as usize * 2;
                if index + 1 >= self.bytes.len() {
                    return 0;
                }
                u16::from_le_bytes([self.bytes[index], self.bytes[index + 1]]) as u32
            }
            FatKind::Fat32 => {
                let index = cluster as usize * 4;
                if index + 3 >= self.bytes.len() {
                    return 0;
                }
                u32::from_le_bytes([
                    self.bytes[index],
                    self.bytes[index + 1],
                    self.bytes[index + 2],
                    self.bytes[index + 3],
                ]) & 0x0FFF_FFFF
            }
            FatKind::Exfat => {
                let index = cluster as usize * 4;
                if index + 3 >= self.bytes.len() {
                    return 0;
                }
                u32::from_le_bytes([
                    self.bytes[index],
                    self.bytes[index + 1],
                    self.bytes[index + 2],
                    self.bytes[index + 3],
                ])
            }
            _ => 0,
        }
    }

    fn set(&mut self, cluster: u32, value: u32) -> bool {
        match self.kind {
            FatKind::Fat12 => {
                let index = cluster as usize + cluster as usize / 2;
                if index + 1 >= self.bytes.len() {
                    return false;
                }
                let mut word =
                    u16::from_le_bytes([self.bytes[index], self.bytes[index + 1]]) as u32;
                if cluster & 1 == 0 {
                    word = (word & 0xF000) | (value & 0x0FFF);
                } else {
                    word = (word & 0x000F) | ((value & 0x0FFF) << 4);
                }
                self.bytes[index..index + 2].copy_from_slice(&(word as u16).to_le_bytes());
                true
            }
            FatKind::Fat16 => {
                let index = cluster as usize * 2;
                if index + 1 >= self.bytes.len() {
                    return false;
                }
                self.bytes[index..index + 2].copy_from_slice(&(value as u16).to_le_bytes());
                true
            }
            FatKind::Fat32 => {
                let index = cluster as usize * 4;
                if index + 3 >= self.bytes.len() {
                    return false;
                }
                let current = u32::from_le_bytes([
                    self.bytes[index],
                    self.bytes[index + 1],
                    self.bytes[index + 2],
                    self.bytes[index + 3],
                ]);
                let merged = (current & 0xF000_0000) | (value & 0x0FFF_FFFF);
                self.bytes[index..index + 4].copy_from_slice(&merged.to_le_bytes());
                true
            }
            FatKind::Exfat => {
                let index = cluster as usize * 4;
                if index + 3 >= self.bytes.len() {
                    return false;
                }
                self.bytes[index..index + 4].copy_from_slice(&value.to_le_bytes());
                true
            }
            _ => false,
        }
    }

    fn eoc(&self) -> u32 {
        match self.kind {
            FatKind::Fat12 => 0x0FFF,
            FatKind::Fat16 => 0xFFFF,
            FatKind::Fat32 => 0x0FFF_FFFF,
            FatKind::Exfat => 0xFFFF_FFFF,
            _ => 0,
        }
    }
}

/// Build the dry-run plan and the exact byte writes it would perform.
pub fn prepare(
    target: &TargetInfo,
    manifest_path: &Path,
    journal_path: Option<&Path>,
) -> Result<RelinkPrepared, RelinkError> {
    let report_manifest: SalvageReport = report::load_json(manifest_path)
        .map_err(|error| RelinkError::Invalid(format!("reading manifest: {error}")))?;
    let tree_path = if report_manifest.tree_path.exists() {
        report_manifest.tree_path.clone()
    } else {
        manifest_path.with_file_name("sectorscope-fat-tree.json")
    };
    let plan: SalvagePlan = report::load_json(&tree_path)
        .map_err(|error| RelinkError::Invalid(format!("reading the salvage plan: {error}")))?;
    if plan.target.size_bytes != target.size_bytes {
        return Err(RelinkError::Invalid(format!(
            "the manifest describes a {}-byte source but the target is {} bytes",
            plan.target.size_bytes, target.size_bytes
        )));
    }
    if !matches!(
        plan.fat.kind,
        FatKind::Fat12 | FatKind::Fat16 | FatKind::Fat32 | FatKind::Exfat
    ) {
        return Err(RelinkError::Unsupported(format!(
            "{} re-link is not implemented; restore to a fresh filesystem instead",
            plan.fat.kind.label()
        )));
    }
    let verify = fat::verify_export(manifest_path)?;
    if !verify.healthy() {
        return Err(RelinkError::Invalid(
            "the export does not verify; run `verify` and re-export before re-linking".to_string(),
        ));
    }
    let mut verified_paths: HashSet<PathBuf> = HashSet::new();
    for file in &verify.files {
        if file.status == fat::VerifyStatus::Ok {
            verified_paths.insert(file.export_path.clone());
        }
    }

    if plan.fat.kind == FatKind::Exfat {
        return prepare_exfat(
            target,
            &plan,
            &report_manifest,
            manifest_path,
            journal_path,
            &tree_path,
            &verified_paths,
        );
    }

    let info = plan.fat.clone();
    let bps = info.bytes_per_sector as u64;
    if bps == 0 || info.fat_size_sectors == 0 {
        return Err(RelinkError::Invalid(
            "the plan has no usable FAT geometry".to_string(),
        ));
    }
    let fat_offset = info.reserved_sectors as u64 * bps;
    let fat_len = info.fat_size_sectors as u64 * bps;
    if fat_len > MAX_FAT_BYTES {
        return Err(RelinkError::Invalid(format!(
            "the FAT is {} bytes; refusing to load more than {} MiB",
            fat_len,
            MAX_FAT_BYTES / (1024 * 1024)
        )));
    }

    let mut file = target.open()?;
    let mut fat_bytes = vec![0u8; fat_len as usize];
    read_exact_at(&mut file, &mut fat_bytes, fat_offset)?;
    let original_fat = fat_bytes.clone();
    let mut table = FatTable {
        kind: info.kind,
        bytes: fat_bytes,
    };

    let (slots, mut used_names) = scan_root(&mut file, &info, &table)?;
    let mut slot_cursor = 0usize;

    let mut entries = Vec::new();
    let mut dir_writes: Vec<WriteOp> = Vec::new();
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    let mut notes = Vec::new();

    for entry in plan.entries.iter() {
        if entry.kind != fat::EntryKind::Deleted {
            continue;
        }
        if !matches!(entry.state, EntryState::Ready | EntryState::Partial) {
            continue;
        }
        if entry.recoverable_size == 0 || entry.runs.is_empty() {
            continue;
        }
        let Some(report_file) = report_manifest.files.iter().find(|file| file.id == entry.id) else {
            blockers.push(format!(
                "{}: the manifest has no exported copy for this entry",
                entry.path
            ));
            continue;
        };
        if !verified_paths.contains(&report_file.export_path) {
            blockers.push(format!(
                "{}: the exported copy did not verify, so it cannot be re-linked",
                entry.path
            ));
            continue;
        }
        if entry.recoverable_size > u32::MAX as u64 {
            blockers.push(format!(
                "{}: {} bytes exceeds the 4 GiB FAT directory limit",
                entry.path, entry.recoverable_size
            ));
            continue;
        }
        let size = entry.recoverable_size as u32;
        let capacity: u64 = entry
            .runs
            .iter()
            .map(|run| run.count as u64 * info.cluster_size as u64)
            .sum();
        if capacity < entry.recoverable_size {
            blockers.push(format!(
                "{}: the recorded runs hold {} bytes but the file needs {}",
                entry.path, capacity, entry.recoverable_size
            ));
            continue;
        }
        let sequence = expand_runs(&entry.runs);
        if sequence.len() > MAX_CHAIN {
            blockers.push(format!(
                "{}: the recorded chain is longer than {MAX_CHAIN} clusters",
                entry.path
            ));
            continue;
        }

        // Validate and, where needed, rebuild the chain. Work on a copy so a
        // rejected entry cannot leave half-written links behind.
        let before = table.bytes.clone();
        let mut links = 0u64;
        let mut ok = true;
        for (index, cluster) in sequence.iter().enumerate() {
            if *cluster < 2 || *cluster as u64 >= info.cluster_count as u64 + 2 {
                blockers.push(format!(
                    "{}: cluster {cluster} is outside the data region",
                    entry.path
                ));
                ok = false;
                break;
            }
            let expected = sequence.get(index + 1).copied().unwrap_or(table.eoc());
            let current = table.get(*cluster);
            if current == 0 {
                if !table.set(*cluster, expected) {
                    blockers.push(format!("{}: cannot write FAT entry {cluster}", entry.path));
                    ok = false;
                    break;
                }
                links += 1;
            } else if current != expected && !(current == table.eoc() && index + 1 == sequence.len())
            {
                blockers.push(format!(
                    "{}: cluster {cluster} belongs to another chain (FAT value {current:#x})",
                    entry.path
                ));
                ok = false;
                break;
            }
        }
        if !ok {
            table.bytes = before;
            continue;
        }

        let Some(slot) = slots.get(slot_cursor).copied() else {
            table.bytes = before;
            blockers.push(format!(
                "{}: the root directory has no free entry",
                entry.path
            ));
            continue;
        };
        slot_cursor += 1;

        let original_name = if entry.name.is_empty() {
            entry
                .path
                .rsplit('/')
                .next()
                .unwrap_or("RECOVERED.BIN")
                .to_string()
        } else {
            entry.name.clone()
        };
        let Some((short, display_name)) = short_name(&original_name, &mut used_names) else {
            table.bytes = before;
            slot_cursor -= 1;
            blockers.push(format!(
                "{}: could not build a unique 8.3 name",
                entry.path
            ));
            continue;
        };
        let start = sequence.first().copied().unwrap_or(0);
        let directory = build_dirent(&short, start, size);
        dir_writes.push(WriteOp {
            offset: slot,
            bytes: directory.to_vec(),
            reason: format!("{display_name}: new root directory entry"),
        });
        entries.push(RelinkEntry {
            id: entry.id,
            original_path: entry.path.clone(),
            new_name: display_name,
            size: entry.recoverable_size,
            state: entry.state,
            runs: entry.runs.clone(),
            directory_offset: slot,
            fat_links: links,
        });
        if entry.state == EntryState::Partial {
            warnings.push(format!(
                "{}: only the recoverable prefix is re-linked; the file will be truncated",
                entry.path
            ));
        }
    }

    if entries.is_empty() {
        blockers.push("no deleted FAT entries can be re-linked".to_string());
    }

    // FAT sector writes come from the diff between the original and the final
    // table, so shared 12-bit entries and untouched sectors stay byte-stable.
    let mut writes: Vec<WriteOp> = Vec::new();
    for (sector, chunk) in table.bytes.chunks(bps as usize).enumerate() {
        let start = sector * bps as usize;
        let end = start + chunk.len();
        if original_fat.get(start..end) != Some(chunk) {
            writes.push(WriteOp {
                offset: fat_offset + start as u64,
                bytes: chunk.to_vec(),
                reason: "FAT chain update".to_string(),
            });
        }
    }
    writes.extend(dir_writes);

    notes.push(
        "Only a new root-directory entry and (when needed) the FAT chain are written; file data is never touched."
            .to_string(),
    );
    notes.push(
        "Names are restored as short 8.3 names; the verified export keeps the original long name."
            .to_string(),
    );
    if plan.target.path != target.path {
        notes.push(format!(
            "The plan was built from {}; the target geometry ({} bytes) matches this device.",
            plan.target.path.display(),
            target.size_bytes
        ));
    }

    let journal_path = journal_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            manifest_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(JOURNAL_NAME)
        });

    let planned_writes = writes
        .iter()
        .map(|write| PlannedWrite {
            offset: write.offset,
            length: write.bytes.len() as u64,
            reason: write.reason.clone(),
        })
        .collect();

    let plan_out = RelinkPlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        source_size: plan.target.size_bytes,
        manifest_path: manifest_path.to_path_buf(),
        tree_path,
        journal_path,
        filesystem: info,
        entries,
        writes: planned_writes,
        blockers,
        warnings,
        notes,
    };
    Ok(RelinkPrepared {
        plan: plan_out,
        writes,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_exfat(
    target: &TargetInfo,
    plan: &SalvagePlan,
    report_manifest: &SalvageReport,
    manifest_path: &Path,
    journal_path: Option<&Path>,
    tree_path: &Path,
    verified_paths: &HashSet<PathBuf>,
) -> Result<RelinkPrepared, RelinkError> {
    let info = plan.fat.clone();
    let bps = info.bytes_per_sector as u64;
    if bps == 0 || info.fat_size_sectors == 0 {
        return Err(RelinkError::Invalid(
            "the plan has no usable exFAT geometry".to_string(),
        ));
    }
    let fat_offset = info.reserved_sectors as u64 * bps;
    let fat_len = info.fat_size_sectors as u64 * bps;
    if fat_len > MAX_FAT_BYTES {
        return Err(RelinkError::Invalid(format!(
            "the FAT is {} bytes; refusing to load more than {} MiB",
            fat_len,
            MAX_FAT_BYTES / (1024 * 1024)
        )));
    }

    let mut file = target.open()?;
    let mut fat_bytes = vec![0u8; fat_len as usize];
    read_exact_at(&mut file, &mut fat_bytes, fat_offset)?;
    let original_fat = fat_bytes.clone();
    let mut table = FatTable {
        kind: FatKind::Exfat,
        bytes: fat_bytes,
    };
    let (mut root_bytes, root_clusters) = read_exfat_chain(&mut file, &info, &table, info.root_cluster)?;
    let systems = exfat_system_entries(&root_bytes);
    let bitmap_entry = systems
        .iter()
        .find(|entry| entry.0 == 1)
        .ok_or_else(|| RelinkError::Invalid("the exFAT root has no allocation bitmap".to_string()))?;
    if bitmap_entry.1 < 2 || bitmap_entry.2 == 0 {
        return Err(RelinkError::Invalid(
            "the exFAT allocation bitmap is empty".to_string(),
        ));
    }
    let (bitmap_bytes, bitmap_clusters) =
        read_exfat_stream(&mut file, &info, &table, bitmap_entry.1, bitmap_entry.2)?;
    let bitmap_contiguous = clusters_contiguous(&bitmap_clusters);
    if !bitmap_contiguous && bitmap_bytes.len() > info.cluster_size as usize {
        return Err(RelinkError::Invalid(
            "the exFAT allocation bitmap is fragmented; re-link is not supported on this volume"
                .to_string(),
        ));
    }
    let bitmap_needed = (info.cluster_count as usize + 7) / 8;
    if bitmap_bytes.len() < bitmap_needed {
        return Err(RelinkError::Invalid(format!(
            "the allocation bitmap is {} bytes but {} clusters need {} bytes",
            bitmap_bytes.len(),
            info.cluster_count,
            bitmap_needed
        )));
    }
    let upcase: Vec<u16> = match systems.iter().find(|entry| entry.0 == 2) {
        Some((_, start, length)) if *start >= 2 && *length > 0 => {
            let (bytes, _) =
                read_exfat_stream(&mut file, &info, &table, *start, (*length).min(256 * 1024))?;
            bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect()
        }
        _ => Vec::new(),
    };
    let mut used_names = exfat_dir_names(&root_bytes);

    let mut bitmap = bitmap_bytes.clone();
    let mut entries = Vec::new();
    let mut dir_writes: Vec<WriteOp> = Vec::new();
    let mut warnings = Vec::new();
    let mut blockers = Vec::new();
    let mut notes = vec![
        "Only the exFAT allocation bitmap, the entry set and (when fragmented) the FAT chain are written; file data is never touched."
            .to_string(),
        "exFAT keeps the original UTF-16 name, unlike the FAT 8.3 fallback.".to_string(),
    ];
    if upcase.is_empty() {
        warnings.push(
            "the up-case table is missing; the name hash assumes ASCII case folding".to_string(),
        );
    }

    for entry in plan.entries.iter() {
        if entry.kind != fat::EntryKind::Deleted {
            continue;
        }
        if !matches!(entry.state, EntryState::Ready | EntryState::Partial) {
            continue;
        }
        if entry.recoverable_size == 0 || entry.runs.is_empty() {
            continue;
        }
        let Some(report_file) = report_manifest.files.iter().find(|file| file.id == entry.id) else {
            blockers.push(format!(
                "{}: the manifest has no exported copy for this entry",
                entry.path
            ));
            continue;
        };
        if !verified_paths.contains(&report_file.export_path) {
            blockers.push(format!(
                "{}: the exported copy did not verify, so it cannot be re-linked",
                entry.path
            ));
            continue;
        }
        if entry.recoverable_size > u64::MAX / 2 {
            blockers.push(format!("{}: implausible file size", entry.path));
            continue;
        }
        let size = entry.recoverable_size;
        let capacity: u64 = entry
            .runs
            .iter()
            .map(|run| run.count as u64 * info.cluster_size as u64)
            .sum();
        if capacity < size {
            blockers.push(format!(
                "{}: the recorded runs hold {} bytes but the file needs {}",
                entry.path, capacity, size
            ));
            continue;
        }
        let sequence = expand_runs(&entry.runs);
        if sequence.len() > MAX_CHAIN {
            blockers.push(format!(
                "{}: the recorded chain is longer than {MAX_CHAIN} clusters",
                entry.path
            ));
            continue;
        }
        let mut ok = true;
        for cluster in &sequence {
            if *cluster < 2 || *cluster as u64 >= info.cluster_count as u64 + 2 {
                blockers.push(format!(
                    "{}: cluster {cluster} is outside the data region",
                    entry.path
                ));
                ok = false;
                break;
            }
            let index = (*cluster - 2) as usize;
            let allocated = bitmap
                .get(index / 8)
                .map(|byte| byte & (1 << (index % 8)) != 0)
                .unwrap_or(false);
            // A deleted entry may still have its allocation marked when the
            // deletion only removed the directory set. `ready` already proves
            // that no live file claims these clusters; `partial` must be free.
            if allocated && entry.state != EntryState::Ready {
                blockers.push(format!(
                    "{}: cluster {cluster} is still marked allocated",
                    entry.path
                ));
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }

        let name = unique_exfat_name(&entry.name, &mut used_names);
        let units: Vec<u16> = name.encode_utf16().collect();
        let needed = 2 + units.len().div_ceil(15).max(1);
        let Some(slots) = find_exfat_slots(&root_bytes, &root_clusters, &info, needed) else {
            blockers.push(format!(
                "{}: the root directory has no {}-slot free run",
                entry.path, needed
            ));
            continue;
        };
        occupy_exfat_slots(&mut root_bytes, &root_clusters, &info, &slots);
        let no_fat_chain = sequence.windows(2).all(|pair| pair[1] == pair[0] + 1);
        let set = build_exfat_set(&units, sequence[0], size, no_fat_chain, &upcase);
        for cluster in &sequence {
            let index = (*cluster - 2) as usize;
            if let Some(byte) = bitmap.get_mut(index / 8) {
                *byte |= 1 << (index % 8);
            }
        }
        if !no_fat_chain {
            let mut valid = true;
            for (index, cluster) in sequence.iter().enumerate() {
                let expected = sequence.get(index + 1).copied().unwrap_or(table.eoc());
                if !table.set(*cluster, expected) {
                    valid = false;
                    break;
                }
            }
            if !valid {
                blockers.push(format!("{}: cannot write the exFAT chain", entry.path));
                continue;
            }
        }
        dir_writes.push(WriteOp {
            offset: slots[0],
            bytes: set,
            reason: format!("{name}: new exFAT directory entry set"),
        });
        entries.push(RelinkEntry {
            id: entry.id,
            original_path: entry.path.clone(),
            new_name: name,
            size,
            state: entry.state,
            runs: entry.runs.clone(),
            directory_offset: slots[0],
            fat_links: if no_fat_chain {
                0
            } else {
                sequence.len() as u64
            },
        });
        if entry.state == EntryState::Partial {
            warnings.push(format!(
                "{}: only the recoverable prefix is re-linked; the file will be truncated",
                entry.path
            ));
        }
    }

    if entries.is_empty() {
        blockers.push("no deleted exFAT entries can be re-linked".to_string());
    }

    let mut writes: Vec<WriteOp> = Vec::new();
    let bitmap_base = info.cluster_offset(bitmap_entry.1).ok_or_else(|| {
        RelinkError::Invalid("the allocation bitmap cluster is out of range".to_string())
    })?;
    for (sector, chunk) in bitmap.chunks(bps as usize).enumerate() {
        let start = sector * bps as usize;
        let end = start + chunk.len();
        if bitmap_bytes.get(start..end) != Some(chunk) {
            writes.push(WriteOp {
                offset: bitmap_base + start as u64,
                bytes: chunk.to_vec(),
                reason: "exFAT allocation bitmap update".to_string(),
            });
        }
    }
    for (sector, chunk) in table.bytes.chunks(bps as usize).enumerate() {
        let start = sector * bps as usize;
        let end = start + chunk.len();
        if original_fat.get(start..end) != Some(chunk) {
            writes.push(WriteOp {
                offset: fat_offset + start as u64,
                bytes: chunk.to_vec(),
                reason: "exFAT FAT chain update".to_string(),
            });
        }
    }
    writes.extend(dir_writes);

    let journal_path = journal_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            manifest_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(JOURNAL_NAME)
        });

    let plan_out = RelinkPlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        source_size: plan.target.size_bytes,
        manifest_path: manifest_path.to_path_buf(),
        tree_path: tree_path.to_path_buf(),
        journal_path,
        filesystem: info,
        entries,
        writes: writes
            .iter()
            .map(|write| PlannedWrite {
                offset: write.offset,
                length: write.bytes.len() as u64,
                reason: write.reason.clone(),
            })
            .collect(),
        blockers,
        warnings,
        notes: std::mem::take(&mut notes),
    };
    Ok(RelinkPrepared {
        plan: plan_out,
        writes,
    })
}

fn occupy_exfat_slots(
    root: &mut [u8],
    clusters: &[u32],
    info: &FatInfo,
    slots: &[u64],
) {
    let per_cluster = info.cluster_size as usize / 32;
    for slot in slots {
        for (cluster_index, cluster) in clusters.iter().enumerate() {
            if let Some(base) = info.cluster_offset(*cluster) {
                let end = base + info.cluster_size as u64;
                if *slot >= base && *slot < end {
                    let index = cluster_index * per_cluster + ((*slot - base) / 32) as usize;
                    if index * 32 < root.len() {
                        root[index * 32] = 0xFE;
                    }
                }
            }
        }
    }
}

fn read_cluster(file: &mut File, info: &FatInfo, cluster: u32) -> io::Result<Vec<u8>> {
    let offset = info
        .cluster_offset(cluster)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cluster out of range"))?;
    let mut bytes = vec![0u8; info.cluster_size as usize];
    read_exact_at(file, &mut bytes, offset)?;
    Ok(bytes)
}

fn read_exfat_chain(
    file: &mut File,
    info: &FatInfo,
    table: &FatTable,
    start: u32,
) -> io::Result<(Vec<u8>, Vec<u32>)> {
    let mut bytes = Vec::new();
    let mut clusters = Vec::new();
    let mut cluster = start;
    let mut seen = HashSet::new();
    while cluster >= 2 && seen.insert(cluster) && clusters.len() < MAX_CHAIN {
        let data = read_cluster(file, info, cluster)?;
        bytes.extend_from_slice(&data);
        clusters.push(cluster);
        if bytes.len() as u64 > 64 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exFAT root directory is implausibly large",
            ));
        }
        let next = table.get(cluster);
        if next < 2 || next >= 0xFFFF_FFF8 {
            break;
        }
        cluster = next;
    }
    Ok((bytes, clusters))
}

fn read_exfat_stream(
    file: &mut File,
    info: &FatInfo,
    table: &FatTable,
    start: u32,
    length: u64,
) -> io::Result<(Vec<u8>, Vec<u32>)> {
    if length == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let cluster_size = info.cluster_size as u64;
    let mut bytes = Vec::with_capacity(length as usize);
    let mut clusters = Vec::new();
    let mut cluster = start;
    let mut seen = HashSet::new();
    while (bytes.len() as u64) < length && cluster >= 2 && seen.insert(cluster) {
        let data = read_cluster(file, info, cluster)?;
        let take = ((length - bytes.len() as u64).min(data.len() as u64)) as usize;
        bytes.extend_from_slice(&data[..take]);
        clusters.push(cluster);
        let next = table.get(cluster);
        if next < 2 || next >= 0xFFFF_FFF8 {
            break;
        }
        cluster = next;
    }
    if (bytes.len() as u64) < length {
        // System files are normally contiguous even when the FAT chain is not
        // populated; read the remaining bytes from consecutive clusters.
        bytes.clear();
        clusters.clear();
        let mut offset = info
            .cluster_offset(start)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cluster out of range"))?;
        let mut remaining = length;
        let mut cluster = start;
        while remaining > 0 {
            let mut data = vec![0u8; info.cluster_size as usize];
            read_exact_at(file, &mut data, offset)?;
            let take = (remaining.min(cluster_size)) as usize;
            bytes.extend_from_slice(&data[..take]);
            clusters.push(cluster);
            remaining -= take as u64;
            offset += cluster_size;
            cluster += 1;
        }
    }
    Ok((bytes, clusters))
}

fn clusters_contiguous(clusters: &[u32]) -> bool {
    clusters.windows(2).all(|pair| pair[1] == pair[0] + 1)
}

fn exfat_system_entries(root: &[u8]) -> Vec<(u8, u32, u64)> {
    let mut found = Vec::new();
    let mut index = 0usize;
    let total = root.len() / 32;
    while index < total {
        let entry = &root[index * 32..index * 32 + 32];
        let first = entry[0];
        if first == 0x00 {
            break;
        }
        let kind = first & 0x7F;
        match kind {
            0x01 | 0x02 => {
                found.push((kind, u32_at(entry, 20), u64_at(entry, 24)));
                index += 1;
            }
            0x05 => {
                index += 1 + entry[1] as usize;
            }
            _ => index += 1,
        }
    }
    found
}

fn exfat_dir_names(root: &[u8]) -> HashSet<String> {
    let mut names = HashSet::new();
    let total = root.len() / 32;
    let mut index = 0usize;
    while index < total {
        let entry = &root[index * 32..index * 32 + 32];
        if entry[0] == 0x00 {
            break;
        }
        if entry[0] & 0x7F != 0x05 || entry[0] & 0x80 == 0 {
            index += if entry[0] & 0x7F == 0x85 {
                1 + entry[1] as usize
            } else {
                1
            };
            continue;
        }
        let count = entry[1] as usize;
        let end = (index + 1 + count).min(total);
        let mut units = Vec::new();
        for secondary in root[(index + 1) * 32..end * 32].chunks_exact(32) {
            if secondary[0] & 0x7F == 0xC1 {
                for unit in 0..15 {
                    let value =
                        u16::from_le_bytes([secondary[2 + unit * 2], secondary[3 + unit * 2]]);
                    if value == 0 {
                        break;
                    }
                    units.push(value);
                }
            }
        }
        let name = String::from_utf16_lossy(&units);
        if !name.is_empty() {
            names.insert(name.to_lowercase());
        }
        index = end.max(index + 1);
    }
    names
}

fn unique_exfat_name(original: &str, used: &mut HashSet<String>) -> String {
    let mut base: String = original.chars().take(200).collect();
    if base.is_empty() {
        base = "RECOVERED.BIN".to_string();
    }
    for counter in 0..100u32 {
        let candidate = if counter == 0 {
            base.clone()
        } else {
            let (stem, extension) = match base.rsplit_once('.') {
                Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
                _ => (base.as_str(), None),
            };
            match extension {
                Some(extension) => format!("{stem}~{counter}.{extension}"),
                None => format!("{base}~{counter}"),
            }
        };
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    base
}

fn find_exfat_slots(
    root: &[u8],
    clusters: &[u32],
    info: &FatInfo,
    count: usize,
) -> Option<Vec<u64>> {
    let per_cluster = info.cluster_size as usize / 32;
    for (cluster_index, cluster) in clusters.iter().enumerate() {
        let start = cluster_index * per_cluster * 32;
        let end = (start + per_cluster * 32).min(root.len());
        if end <= start {
            continue;
        }
        let cluster_bytes = &root[start..end];
        let entries = cluster_bytes.len() / 32;
        for index in 0..entries {
            if index + count > entries {
                break;
            }
            let free = (0..count).all(|offset| cluster_bytes[(index + offset) * 32] == 0x00);
            if free {
                let base = info.cluster_offset(*cluster)?;
                return Some(
                    (0..count)
                        .map(|offset| base + ((index + offset) * 32) as u64)
                        .collect(),
                );
            }
        }
    }
    None
}

fn build_exfat_set(
    units: &[u16],
    first_cluster: u32,
    size: u64,
    no_fat_chain: bool,
    upcase: &[u16],
) -> Vec<u8> {
    let name_entries = units.len().div_ceil(15).max(1);
    let count = 2 + name_entries;
    let mut set = vec![0u8; count * 32];
    set[0] = 0x85;
    set[1] = (1 + name_entries) as u8;
    set[4..6].copy_from_slice(&0x20u16.to_le_bytes());

    let stream = &mut set[32..64];
    stream[0] = 0xC0;
    stream[1] = if no_fat_chain { 0x02 } else { 0x01 };
    stream[3] = units.len().min(255) as u8;
    stream[4..6].copy_from_slice(&exfat_name_hash(units, upcase).to_le_bytes());
    stream[8..16].copy_from_slice(&size.to_le_bytes());
    stream[20..24].copy_from_slice(&first_cluster.to_le_bytes());
    stream[24..32].copy_from_slice(&size.to_le_bytes());

    for (chunk_index, chunk) in units.chunks(15).enumerate() {
        let entry = &mut set[(2 + chunk_index) * 32..(3 + chunk_index) * 32];
        entry[0] = 0xC1;
        entry[1] = chunk.len() as u8;
        for (unit, value) in chunk.iter().enumerate() {
            entry[2 + unit * 2..4 + unit * 2].copy_from_slice(&value.to_le_bytes());
        }
    }
    let checksum = exfat_set_checksum(&set);
    set[2..4].copy_from_slice(&checksum.to_le_bytes());
    set
}

fn exfat_set_checksum(set: &[u8]) -> u16 {
    let mut checksum: u16 = 0;
    for (index, byte) in set.iter().enumerate() {
        if index == 2 || index == 3 {
            continue;
        }
        checksum = checksum.rotate_right(1).wrapping_add(*byte as u16);
    }
    checksum
}

fn exfat_name_hash(units: &[u16], upcase: &[u16]) -> u16 {
    let mut hash: u16 = 0;
    for unit in units {
        let folded = upcase.get(*unit as usize).copied().unwrap_or(*unit);
        hash = hash.rotate_right(1).wrapping_add(folded);
    }
    hash
}

/// Apply a prepared plan. Every touched sector is journaled first.
pub fn apply(
    target: &TargetInfo,
    prepared: &RelinkPrepared,
    options: &ApplyOptions,
) -> Result<RelinkReport, RelinkError> {
    safety::require_source_access(target)?;
    safety::require_unmounted(target)?;
    safety::require_backup_ack(options.backup_ack)?;
    safety::require_confirmation(target, &options.confirmation)?;
    if target.size_bytes != prepared.plan.source_size {
        return Err(RelinkError::Invalid(
            "the target changed size since the plan was built; nothing was written".to_string(),
        ));
    }
    if prepared.plan.entries.is_empty() {
        return Err(RelinkError::Invalid(
            "the plan has no re-linkable entries; nothing was written".to_string(),
        ));
    }

    let journal = build_journal(target, prepared)?;
    write_journal(&prepared.plan.journal_path, &journal)?;

    let mut file = target.open_rw()?;
    let mut bytes_written = 0u64;
    let mut writes = prepared.writes.clone();
    writes.sort_by_key(|write| write.offset);
    for write in &writes {
        write_at_all(&mut file, &write.bytes, write.offset)?;
        bytes_written += write.bytes.len() as u64;
    }
    file.flush()?;
    file.sync_all()?;

    // Read every write back before declaring success.
    let mut verified = 0u64;
    for write in &writes {
        let mut readback = vec![0u8; write.bytes.len()];
        read_exact_at(&mut file, &mut readback, write.offset)?;
        if readback == write.bytes {
            verified += 1;
        }
    }

    Ok(RelinkReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        journal_path: prepared.plan.journal_path.clone(),
        files_relinked: prepared.plan.entries.len() as u64,
        bytes_written,
        writes: prepared.writes.len() as u64,
        verified_writes: verified,
        notes: vec![
            "The export was the source of truth; the damaged volume was not re-scanned.".to_string(),
            "Keep the journal until the re-linked files have been opened and checked.".to_string(),
        ],
    })
}

/// Restore the before-images recorded by `apply`.
pub fn undo(target: &TargetInfo, journal_path: &Path) -> Result<UndoReport, RelinkError> {
    let journal: UndoJournal = report::load_json(journal_path)
        .map_err(|error| RelinkError::Invalid(format!("reading journal: {error}")))?;
    if journal.target.size_bytes != target.size_bytes {
        return Err(RelinkError::Invalid(format!(
            "the journal was written for a {}-byte device but the target is {} bytes",
            journal.target.size_bytes, target.size_bytes
        )));
    }
    safety::require_source_access(target)?;
    safety::require_unmounted(target)?;

    let mut file = target.open_rw()?;
    let mut bytes_written = 0u64;
    let mut entries = journal.entries.clone();
    entries.sort_by_key(|entry| entry.offset);
    for entry in &entries {
        let original = from_hex(&entry.original_hex)?;
        if original.len() as u64 != entry.length {
            return Err(RelinkError::Invalid(
                "journal entry length does not match its payload".to_string(),
            ));
        }
        if crc32(&original) != entry.crc32 {
            return Err(RelinkError::Invalid(
                "journal entry failed its CRC32 check; refusing to write it".to_string(),
            ));
        }
        write_at_all(&mut file, &original, entry.offset)?;
        bytes_written += original.len() as u64;
    }
    file.flush()?;
    file.sync_all()?;

    Ok(UndoReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        journal_path: journal_path.to_path_buf(),
        sectors: entries.len() as u64,
        bytes_written,
        notes: vec![
            "The before-images were restored and every journal CRC32 matched.".to_string(),
            "The journal was not deleted; remove it once the restore is confirmed.".to_string(),
        ],
    })
}

fn build_journal(
    target: &TargetInfo,
    prepared: &RelinkPrepared,
) -> Result<UndoJournal, RelinkError> {
    let bps = prepared.plan.filesystem.bytes_per_sector as u64;
    if bps == 0 {
        return Err(RelinkError::Invalid(
            "cannot journal writes without a sector size".to_string(),
        ));
    }
    let mut sectors: BTreeMap<u64, u64> = BTreeMap::new();
    for write in &prepared.writes {
        let start = write.offset / bps * bps;
        let end = (write.offset + write.bytes.len() as u64).div_ceil(bps) * bps;
        let mut offset = start;
        while offset < end {
            sectors.entry(offset).or_insert(bps);
            offset += bps;
        }
    }

    let mut file = target.open()?;
    let mut entries = Vec::with_capacity(sectors.len());
    for (offset, length) in sectors {
        let mut original = vec![0u8; length as usize];
        read_exact_at(&mut file, &mut original, offset)?;
        entries.push(UndoEntry {
            offset,
            length,
            crc32: crc32(&original),
            original_hex: to_hex(&original),
        });
    }

    Ok(UndoJournal {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        created_at: util::now_rfc3339(),
        target: target.clone(),
        device_size: target.size_bytes,
        manifest_path: prepared.plan.manifest_path.clone(),
        entries,
        notes: vec![
            "Each entry is a complete before-image of one sector.".to_string(),
            "Keep this file next to the export until the repair is confirmed.".to_string(),
        ],
    })
}

fn write_journal(path: &Path, journal: &UndoJournal) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("part-{}", std::process::id()));
    let data = serde_json::to_vec_pretty(journal)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)?;
        file.write_all(&data)?;
        file.flush()?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path)?;
    Ok(())
}

fn scan_root(
    file: &mut File,
    info: &FatInfo,
    table: &FatTable,
) -> Result<(Vec<u64>, HashSet<String>), RelinkError> {
    let bps = info.bytes_per_sector as u64;
    let mut slots = Vec::new();
    let mut used = HashSet::new();

    if info.kind == FatKind::Fat32 {
        let mut cluster = info.root_cluster;
        let mut visited = HashSet::new();
        while cluster >= 2 && visited.insert(cluster) && visited.len() <= MAX_CHAIN {
            let Some(offset) = info.cluster_offset(cluster) else {
                break;
            };
            let mut bytes = vec![0u8; info.cluster_size as usize];
            read_exact_at(file, &mut bytes, offset)?;
            collect_slots(&bytes, offset, &mut slots, &mut used);
            let next = table.get(cluster);
            if next == 0 || next == table.eoc() || next >= 0x0FFF_FFF7 {
                break;
            }
            cluster = next;
        }
    } else {
        let start = (info.reserved_sectors as u64 + info.num_fats as u64 * info.fat_size_sectors as u64)
            * bps;
        let length = info.root_entries as u64 * 32;
        let mut bytes = vec![0u8; length as usize];
        read_exact_at(file, &mut bytes, start)?;
        collect_slots(&bytes, start, &mut slots, &mut used);
    }

    if slots.is_empty() {
        return Err(RelinkError::Invalid(
            "the root directory has no free entry".to_string(),
        ));
    }
    Ok((slots, used))
}

fn collect_slots(bytes: &[u8], base: u64, slots: &mut Vec<u64>, used: &mut HashSet<String>) {
    for (index, entry) in bytes.chunks_exact(32).enumerate() {
        let offset = base + index as u64 * 32;
        let first = entry[0];
        if first == 0x00 || first == 0xE5 || first == 0x05 {
            slots.push(offset);
            continue;
        }
        if entry[0x0B] == 0x0F {
            // Long-file-name slot; its short-name sibling is what matters.
            continue;
        }
        if entry[0x0B] & 0x08 != 0 {
            // Volume label, not a name.
            continue;
        }
        used.insert(String::from_utf8_lossy(&entry[0..11]).to_string());
    }
}

fn short_name(original: &str, used: &mut HashSet<String>) -> Option<([u8; 11], String)> {
    let (raw_base, raw_ext) = match original.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => (base, ext),
        _ => (original, ""),
    };
    let clean = |text: &str| -> String {
        text.chars()
            .map(|ch| {
                let upper = ch.to_ascii_uppercase();
                if upper.is_ascii_alphanumeric() || "$%'-_@~`!(){}^#&".contains(upper) {
                    upper
                } else {
                    '_'
                }
            })
            .collect()
    };
    let base: String = clean(raw_base).chars().take(8).collect();
    let ext: String = clean(raw_ext).chars().take(3).collect();
    let base = if base.is_empty() {
        "FILE".to_string()
    } else {
        base
    };
    let base = if is_reserved(&base) {
        format!("_{}", &base[..base.len().min(7)])
    } else {
        base
    };

    for counter in 0..100u32 {
        let candidate_base = if counter == 0 {
            base.clone()
        } else {
            let suffix = format!("~{counter}");
            let keep = 8usize.saturating_sub(suffix.len());
            format!("{}{}", &base[..base.len().min(keep)], suffix)
        };
        let mut name = [b' '; 11];
        for (index, byte) in candidate_base.bytes().take(8).enumerate() {
            name[index] = byte;
        }
        for (index, byte) in ext.bytes().take(3).enumerate() {
            name[8 + index] = byte;
        }
        let key = String::from_utf8_lossy(&name).to_string();
        if used.insert(key) {
            let display = if ext.is_empty() {
                candidate_base
            } else {
                format!("{candidate_base}.{ext}")
            };
            return Some((name, display));
        }
    }
    None
}

fn is_reserved(base: &str) -> bool {
    matches!(
        base,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

fn build_dirent(name: &[u8; 11], start: u32, size: u32) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[0..11].copy_from_slice(name);
    entry[0x0B] = 0x20; // archive
    entry[0x0E..0x10].copy_from_slice(&DEFAULT_TIME.to_le_bytes());
    entry[0x10..0x12].copy_from_slice(&DEFAULT_DATE.to_le_bytes());
    entry[0x12..0x14].copy_from_slice(&DEFAULT_DATE.to_le_bytes());
    entry[0x14..0x16].copy_from_slice(&((start >> 16) as u16).to_le_bytes());
    entry[0x16..0x18].copy_from_slice(&DEFAULT_TIME.to_le_bytes());
    entry[0x18..0x1A].copy_from_slice(&DEFAULT_DATE.to_le_bytes());
    entry[0x1A..0x1C].copy_from_slice(&((start & 0xFFFF) as u16).to_le_bytes());
    entry[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
    entry
}

fn expand_runs(runs: &[ClusterRun]) -> Vec<u32> {
    let mut clusters = Vec::new();
    for run in runs {
        for index in 0..run.count {
            clusters.push(run.start.saturating_add(index));
        }
    }
    clusters
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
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

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn from_hex(text: &str) -> Result<Vec<u8>, RelinkError> {
    if text.len() % 2 != 0 {
        return Err(RelinkError::Invalid(
            "journal hex payload has an odd length".to_string(),
        ));
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let raw = text.as_bytes();
    for pair in raw.chunks_exact(2) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        bytes.push((high << 4) | low);
    }
    Ok(bytes)
}

fn hex_nibble(byte: u8) -> Result<u8, RelinkError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(RelinkError::Invalid(
            "journal contains a non-hex character".to_string(),
        )),
    }
}

fn read_exact_at(file: &mut File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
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
fn read_at(file: &mut File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buffer, offset)
}

#[cfg(not(unix))]
fn read_at(file: &mut File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read(buffer)
}

#[cfg(unix)]
fn write_at_all(file: &mut File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buffer.is_empty() {
        let written = file.write_at(buffer, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the target stopped accepting writes",
            ));
        }
        offset += written as u64;
        buffer = &buffer[written..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_at_all(file: &mut File, buffer: &[u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat::SalvageOptions;
    use std::sync::atomic::AtomicBool;

    const SECTOR: usize = 512;
    const TOTAL: usize = 5004;
    const RESERVED: usize = 1;
    const FATS: usize = 2;
    const FAT_SIZE: usize = 20;
    const ROOT_ENTRIES: usize = 32;
    const FIRST_DATA: usize = RESERVED + FATS * FAT_SIZE + ROOT_ENTRIES * 32 / SECTOR;

    fn set_u64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn fat16_set(image: &mut [u8], cluster: u16, value: u16) {
        let offset = RESERVED * SECTOR + cluster as usize * 2;
        set_u16(image, offset, value);
    }

    fn cluster_offset(cluster: u16) -> usize {
        (FIRST_DATA + (cluster as usize - 2)) * SECTOR
    }

    fn dir_entry(
        image: &mut [u8],
        offset: usize,
        name: &[u8; 11],
        attributes: u8,
        cluster: u16,
        size: u32,
        deleted: bool,
    ) {
        let entry = &mut image[offset..offset + 32];
        entry.fill(0);
        entry[0..11].copy_from_slice(name);
        if deleted {
            entry[0] = 0xE5;
        }
        entry[0x0B] = attributes;
        set_u16(entry, 0x1A, cluster);
        set_u32(entry, 0x1C, size);
        set_u16(entry, 0x18, 0x5A21);
        set_u16(entry, 0x16, 0x6000);
    }

    /// A FAT16 image with one live file and one deleted file whose FAT chain is
    /// still intact, which is exactly the case in-place re-link can restore.
    fn build_fat16(path: &Path) -> Vec<u8> {
        let mut image = vec![0u8; TOTAL * SECTOR];
        image[0] = 0xEB;
        image[1] = 0x3C;
        image[2] = 0x90;
        image[3..11].copy_from_slice(b"MSDOS5.0");
        set_u16(&mut image, 0x0B, SECTOR as u16);
        image[0x0D] = 1;
        set_u16(&mut image, 0x0E, RESERVED as u16);
        image[0x10] = FATS as u8;
        set_u16(&mut image, 0x11, ROOT_ENTRIES as u16);
        set_u16(&mut image, 0x13, TOTAL as u16);
        image[0x15] = 0xF8;
        set_u16(&mut image, 0x16, FAT_SIZE as u16);
        set_u16(&mut image, 0x18, 63);
        set_u16(&mut image, 0x1A, 255);
        image[0x26] = 0x29;
        set_u32(&mut image, 0x27, 0x1234_5678);
        image[0x2B..0x36].copy_from_slice(b"TESTVOL    ");
        image[0x36..0x3E].copy_from_slice(b"FAT16   ");
        image[510] = 0x55;
        image[511] = 0xAA;

        fat16_set(&mut image, 0, 0xFFF8);
        fat16_set(&mut image, 1, 0xFFFF);
        fat16_set(&mut image, 2, 3);
        fat16_set(&mut image, 3, 0xFFFF);
        fat16_set(&mut image, 6, 0xFFFF);

        let hello: Vec<u8> = (0..600).map(|index| (index % 251) as u8).collect();
        image[cluster_offset(2)..cluster_offset(2) + 512].copy_from_slice(&hello[..512]);
        image[cluster_offset(3)..cluster_offset(3) + 88].copy_from_slice(&hello[512..]);
        image[cluster_offset(6)..cluster_offset(6) + 100].fill(0xAB);

        let root = (RESERVED + FATS * FAT_SIZE) * SECTOR;
        dir_entry(&mut image, root, b"HELLO   TXT", 0x20, 2, 600, false);
        dir_entry(&mut image, root + 32, b"GONE    BIN", 0x20, 6, 100, true);
        std::fs::write(path, &image).unwrap();
        image
    }

    fn salvage(source: &Path, destination: &Path) -> (SalvagePlan, SalvageReport) {
        std::fs::create_dir_all(destination).unwrap();
        let target = crate::device::inspect_target(source).unwrap();
        let options = SalvageOptions {
            destination: destination.to_path_buf(),
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let plan = fat::plan(&target, &options, &cancel, |_| {}).unwrap();
        let report = fat::export(&target, &plan, &cancel, |_| {}).unwrap();
        (plan, report)
    }

    fn confirmation(path: &Path) -> String {
        format!("REPAIR {}", path.display())
    }

    const EX_SECTOR: usize = 512;
    const EX_TOTAL: usize = 2048;
    const EX_SPC: usize = 8;
    const EX_FAT_OFF: usize = 1;
    const EX_HEAP: usize = 32;
    const EX_CLUSTERS: u32 = 100;
    const EX_ROOT: u32 = 2;
    const EX_BITMAP: u32 = 3;
    const EX_GONE: u32 = 5;

    fn exfat_offset(cluster: u32) -> usize {
        (EX_HEAP + (cluster as usize - 2) * EX_SPC) * EX_SECTOR
    }

    fn exfat_set(image: &mut [u8], cluster: u32, value: u32) {
        set_u32(image, EX_FAT_OFF * EX_SECTOR + cluster as usize * 4, value);
    }

    fn exfat_deleted_set(root: &mut [u8], pos: &mut usize, name: &str, cluster: u32, size: u64) {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut primary = [0u8; 32];
        primary[0] = 0x05;
        primary[1] = (1 + units.len().div_ceil(15)) as u8;
        set_u16(&mut primary, 4, 0x20);
        root[*pos..*pos + 32].copy_from_slice(&primary);
        *pos += 32;

        let mut stream = [0u8; 32];
        stream[0] = 0x40;
        stream[1] = 0x02; // NoFatChain
        stream[3] = units.len() as u8;
        set_u64(&mut stream, 8, size);
        set_u32(&mut stream, 20, cluster);
        set_u64(&mut stream, 24, size);
        root[*pos..*pos + 32].copy_from_slice(&stream);
        *pos += 32;

        for chunk in units.chunks(15) {
            let mut entry = [0u8; 32];
            entry[0] = 0x41;
            entry[1] = chunk.len() as u8;
            for (unit, value) in chunk.iter().enumerate() {
                entry[2 + unit * 2..4 + unit * 2].copy_from_slice(&value.to_le_bytes());
            }
            root[*pos..*pos + 32].copy_from_slice(&entry);
            *pos += 32;
        }
    }

    fn build_exfat(path: &Path) -> Vec<u8> {
        let mut image = vec![0u8; EX_TOTAL * EX_SECTOR];
        image[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        image[3..11].copy_from_slice(b"EXFAT   ");
        set_u64(&mut image, 64, 0);
        set_u64(&mut image, 72, EX_TOTAL as u64);
        set_u32(&mut image, 80, EX_FAT_OFF as u32);
        set_u32(&mut image, 84, 1);
        set_u32(&mut image, 88, EX_HEAP as u32);
        set_u32(&mut image, 92, EX_CLUSTERS);
        set_u32(&mut image, 96, EX_ROOT);
        set_u32(&mut image, 100, 0x1234_5678);
        set_u16(&mut image, 104, 0x0100);
        image[108] = 9;
        image[109] = 3;
        image[110] = 1;
        image[111] = 0x80;
        image[112] = 5;
        image[510] = 0x55;
        image[511] = 0xAA;

        let eoc = 0xFFFF_FFFFu32;
        exfat_set(&mut image, EX_ROOT, eoc);
        exfat_set(&mut image, EX_BITMAP, eoc);
        exfat_set(&mut image, EX_GONE, eoc);

        let bitmap_len = (EX_CLUSTERS as usize).div_ceil(8);
        let mut bitmap = vec![0u8; bitmap_len];
        for cluster in [EX_ROOT, EX_BITMAP, EX_GONE] {
            let index = (cluster - 2) as usize;
            bitmap[index / 8] |= 1 << (index % 8);
        }
        let offset = exfat_offset(EX_BITMAP);
        image[offset..offset + bitmap_len].copy_from_slice(&bitmap);

        let mut root = vec![0u8; EX_SPC * EX_SECTOR];
        let mut pos = 0usize;
        let label: Vec<u16> = "SYNTH".encode_utf16().collect();
        let mut label_entry = [0u8; 32];
        label_entry[0] = 0x83;
        label_entry[1] = label.len() as u8;
        for (index, value) in label.iter().enumerate() {
            label_entry[2 + index * 2..4 + index * 2].copy_from_slice(&value.to_le_bytes());
        }
        root[pos..pos + 32].copy_from_slice(&label_entry);
        pos += 32;

        let mut bitmap_entry = [0u8; 32];
        bitmap_entry[0] = 0x81;
        set_u32(&mut bitmap_entry, 20, EX_BITMAP);
        set_u64(&mut bitmap_entry, 24, bitmap_len as u64);
        root[pos..pos + 32].copy_from_slice(&bitmap_entry);
        pos += 32;

        exfat_deleted_set(&mut root, &mut pos, "GONE.BIN", EX_GONE, 700);
        root[pos..pos + 32].fill(0);

        let offset = exfat_offset(EX_ROOT);
        image[offset..offset + root.len()].copy_from_slice(&root);
        let offset = exfat_offset(EX_GONE);
        image[offset..offset + 700].fill(0xAB);
        std::fs::write(path, &image).unwrap();
        image
    }

    #[test]
    fn exfat_relink_writes_entry_set_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("exfat.img");
        let original = build_exfat(&source);
        let destination = dir.path().join("out");
        let (_, report) = salvage(&source, &destination);
        let target = crate::device::inspect_target(&source).unwrap();

        let prepared = prepare(&target, &report.manifest_path, None).unwrap();
        assert_eq!(prepared.plan.entries.len(), 1);
        assert_eq!(prepared.plan.entries[0].new_name, "GONE.BIN");
        assert_eq!(prepared.plan.entries[0].size, 700);
        assert_eq!(std::fs::read(&source).unwrap(), original);

        let applied = apply(
            &target,
            &prepared,
            &ApplyOptions {
                backup_ack: true,
                confirmation: confirmation(&source),
            },
        )
        .unwrap();
        assert_eq!(applied.files_relinked, 1);

        let changed = std::fs::read(&source).unwrap();
        let slot = prepared.plan.entries[0].directory_offset as usize;
        assert_eq!(changed[slot], 0x85);
        assert_eq!(changed[slot + 1], 2);
        let set = &changed[slot..slot + 96];
        let stored = u16::from_le_bytes([set[2], set[3]]);
        assert_eq!(stored, exfat_set_checksum(set), "the entry-set checksum must be valid");
        assert_eq!(set[64], 0xC1);

        undo(&target, &prepared.plan.journal_path).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }

    #[test]
    fn prepares_applies_and_undoes_a_relink() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        let original = build_fat16(&source);
        let destination = dir.path().join("out");
        let (_, report) = salvage(&source, &destination);
        let target = crate::device::inspect_target(&source).unwrap();

        let prepared = prepare(&target, &report.manifest_path, None).unwrap();
        assert_eq!(prepared.plan.entries.len(), 1);
        assert_eq!(prepared.plan.entries[0].size, 100);
        assert_eq!(prepared.plan.entries[0].runs[0].start, 6);
        assert!(!prepared.writes.is_empty());
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "a dry-run plan must not change the image"
        );

        let applied = apply(
            &target,
            &prepared,
            &ApplyOptions {
                backup_ack: true,
                confirmation: confirmation(&source),
            },
        )
        .unwrap();
        assert_eq!(applied.files_relinked, 1);
        assert_eq!(applied.verified_writes, applied.writes);
        assert!(prepared.plan.journal_path.exists());

        let changed = std::fs::read(&source).unwrap();
        assert_ne!(changed, original);
        let slot = prepared.plan.entries[0].directory_offset as usize;
        assert_eq!(&changed[slot..slot + 8], b"_ONE    ");
        assert_eq!(&changed[slot + 0x1A..slot + 0x1C], &6u16.to_le_bytes());

        let undo = undo(&target, &prepared.plan.journal_path).unwrap();
        assert_eq!(undo.sectors, 1);
        assert_eq!(undo.bytes_written, SECTOR as u64);
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }

    #[test]
    fn apply_requires_the_exact_gates() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        build_fat16(&source);
        let destination = dir.path().join("out");
        let (_, report) = salvage(&source, &destination);
        let target = crate::device::inspect_target(&source).unwrap();
        let prepared = prepare(&target, &report.manifest_path, None).unwrap();

        let missing_ack = apply(
            &target,
            &prepared,
            &ApplyOptions {
                backup_ack: false,
                confirmation: confirmation(&source),
            },
        );
        assert!(matches!(
            missing_ack,
            Err(RelinkError::Safety(SafetyError::BackupNotAcknowledged))
        ));
        let wrong_confirmation = apply(
            &target,
            &prepared,
            &ApplyOptions {
                backup_ack: true,
                confirmation: "REPAIR something-else".to_string(),
            },
        );
        assert!(matches!(
            wrong_confirmation,
            Err(RelinkError::Safety(SafetyError::BadConfirmation(_)))
        ));
    }

    #[test]
    fn refuses_when_the_export_no_longer_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        build_fat16(&source);
        let destination = dir.path().join("out");
        let (_, report) = salvage(&source, &destination);
        let exported = destination.join("deleted/_ONE.BIN");
        std::fs::write(&exported, b"tampered").unwrap();
        let target = crate::device::inspect_target(&source).unwrap();
        let result = prepare(&target, &report.manifest_path, None);
        assert!(matches!(result, Err(RelinkError::Invalid(_))));
    }
}
