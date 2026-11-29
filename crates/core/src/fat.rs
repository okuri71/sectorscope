//! FAT12/16/32 salvage.
//!
//! The export-first rule: read the directory structure, write an explicit plan
//! (including how much space it needs), then write the files to a *different*
//! destination. The source is never modified.
//!
//! Scope is deliberately honest:
//!
//! * live files and directories are reconstructed from the FAT chain;
//! * deleted directory entries are salvaged when their clusters have not been
//!   reused (a deleted entry keeps its starting cluster and size);
//! * orphaned allocations ("lost chains") can be exported as raw runs;
//! * long file names are reassembled and checksum-validated;
//! * fragmented files are supported, because the chain is followed rather than
//!   assumed contiguous.
//!
//! The module does not invent metadata. When a name or a cluster is gone, the
//! plan says so instead of guessing.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::TargetInfo;
use crate::progress::{Meter, Sample, Stage};
use crate::report;
use crate::safety;
use crate::space::{self, SpaceEstimate};
use crate::util;
use crate::REPORT_SCHEMA;

const MAX_FAT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DIR_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 2_000_000;
const MAX_DEPTH: usize = 64;
const READ_CHUNK: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum FatError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not a FAT filesystem: {0}")]
    NotFat(String),
    #[error("invalid FAT geometry: {0}")]
    Geometry(String),
    #[error("the FAT table is too large to load safely ({0} bytes)")]
    FatTooLarge(u64),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
    Exfat,
    Ext4,
    Ntfs,
    HfsPlus,
}

impl FatKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::Exfat => "exFAT",
            Self::Ext4 => "ext4",
            Self::Ntfs => "NTFS",
            Self::HfsPlus => "HFS+",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FatInfo {
    pub kind: FatKind,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub cluster_size: u32,
    pub reserved_sectors: u32,
    pub num_fats: u32,
    pub fat_size_sectors: u32,
    pub root_entries: u32,
    pub total_sectors: u64,
    pub root_cluster: u32,
    pub first_data_sector: u64,
    pub cluster_count: u32,
    pub media: u8,
    pub volume_id: u32,
    pub volume_label: Option<String>,
    pub oem: String,
    pub fs_type_hint: String,
    pub hidden_sectors: u32,
    pub boot_signature: bool,
    pub warnings: Vec<String>,
}

impl FatInfo {
    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        if matches!(self.kind, FatKind::Ext4 | FatKind::Ntfs | FatKind::HfsPlus) {
            // ext4 blocks, NTFS clusters and HFS+ allocation blocks are
            // absolute volume indices.
            if cluster >= self.cluster_count {
                return None;
            }
            return Some(cluster as u64 * self.bytes_per_sector as u64);
        }
        if cluster < 2 || cluster >= self.cluster_count + 2 {
            return None;
        }
        let sector = self.first_data_sector + (cluster as u64 - 2) * self.sectors_per_cluster as u64;
        Some(sector * self.bytes_per_sector as u64)
    }

    pub fn clusters_for(&self, bytes: u64) -> u64 {
        if bytes == 0 {
            0
        } else {
            bytes.div_ceil(self.cluster_size as u64)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Live,
    Deleted,
    LostChain,
}

impl EntryKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Deleted => "deleted",
            Self::LostChain => "lost",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    /// Every needed cluster is present and unclaimed by another live file.
    Ready,
    /// Some bytes are available, but the chain ended or a cluster was reused.
    Partial,
    /// No useful bytes: the starting cluster is gone or fully reused.
    Overwritten,
    /// A zero-length file or directory.
    Empty,
}

impl EntryState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Partial => "partial",
            Self::Overwritten => "overwritten",
            Self::Empty => "empty",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterRun {
    pub start: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirRecord {
    pub path: String,
    pub kind: EntryKind,
    pub start_cluster: u32,
    #[serde(default)]
    pub data_length: u64,
    #[serde(default)]
    pub no_fat_chain: bool,
    pub modified: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FatEntry {
    pub id: usize,
    /// exFAT `NoFatChain`: clusters are contiguous and the FAT is not used.
    #[serde(default)]
    pub no_fat_chain: bool,
    /// Logical path inside the filesystem, using the original name.
    pub path: String,
    pub name: String,
    pub kind: EntryKind,
    pub state: EntryState,
    pub attributes: u8,
    pub size: u64,
    pub recoverable_size: u64,
    pub start_cluster: u32,
    pub runs: Vec<ClusterRun>,
    pub contiguous: bool,
    pub modified: Option<String>,
    pub deleted_name_reconstructed: bool,
    pub warnings: Vec<String>,
}

impl FatEntry {
    pub fn is_exportable(&self, include_overwritten: bool) -> bool {
        match self.state {
            EntryState::Ready | EntryState::Empty => true,
            EntryState::Partial => self.recoverable_size > 0,
            EntryState::Overwritten => include_overwritten && self.size == 0,
        }
    }

    pub fn bytes_to_write(&self) -> u64 {
        match self.state {
            EntryState::Empty => 0,
            _ => self.recoverable_size,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SalvageTotals {
    pub files: u64,
    pub live_files: u64,
    pub deleted_files: u64,
    pub lost_chains: u64,
    pub live_bytes: u64,
    pub deleted_bytes: u64,
    pub lost_bytes: u64,
    pub recoverable_bytes: u64,
    pub ready: u64,
    pub partial: u64,
    pub overwritten: u64,
    pub empty: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SalvageOptions {
    pub destination: PathBuf,
    pub include_deleted: bool,
    pub lost_chains: bool,
    pub include_overwritten: bool,
    pub verify: bool,
    pub resume: bool,
    /// ext2/3/4: scan the inode table for unlinked inodes whose directory
    /// entries are gone. Names become inode-number placeholders.
    #[serde(default)]
    pub orphan_inodes: bool,
}

impl Default for SalvageOptions {
    fn default() -> Self {
        Self {
            destination: PathBuf::new(),
            include_deleted: true,
            lost_chains: false,
            include_overwritten: false,
            verify: true,
            resume: true,
            orphan_inodes: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SalvagePlan {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub target: TargetInfo,
    pub fat: FatInfo,
    pub options: SalvageOptions,
    pub entries: Vec<FatEntry>,
    pub directories: Vec<DirRecord>,
    pub totals: SalvageTotals,
    pub space: SpaceEstimate,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedFile {
    pub id: usize,
    pub path: String,
    pub export_path: PathBuf,
    pub kind: EntryKind,
    pub state: EntryState,
    pub declared_size: u64,
    pub written_size: u64,
    pub crc32: u32,
    pub verified: Option<bool>,
    pub skipped: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SalvageReport {
    pub schema: u32,
    pub tool_version: String,
    pub started_at: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub destination: PathBuf,
    pub fat: FatInfo,
    pub options: SalvageOptions,
    pub files: Vec<ExportedFile>,
    pub directories_created: u64,
    pub bytes_written: u64,
    pub verified: u64,
    pub failures: u64,
    pub skipped: u64,
    pub required_bytes: u64,
    pub free_bytes_before: Option<u64>,
    pub free_bytes_after: Option<u64>,
    pub cancelled: bool,
    pub tree_path: PathBuf,
    pub manifest_path: PathBuf,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    Ok,
    Mismatch,
    Missing,
    Skipped,
    Failed,
}

impl VerifyStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Mismatch => "mismatch",
            Self::Missing => "missing",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyFile {
    pub id: usize,
    pub path: String,
    pub export_path: PathBuf,
    pub expected_size: u64,
    pub expected_crc32: u32,
    pub actual_size: Option<u64>,
    pub actual_crc32: Option<u32>,
    pub status: VerifyStatus,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub source_target: TargetInfo,
    pub manifest_path: PathBuf,
    pub manifest_generated_at: String,
    pub files: Vec<VerifyFile>,
    pub checked: u64,
    pub ok: u64,
    pub mismatched: u64,
    pub missing: u64,
    pub skipped: u64,
    pub failed: u64,
    pub total_bytes: u64,
    pub notes: Vec<String>,
}

impl VerifyReport {
    pub fn healthy(&self) -> bool {
        self.mismatched == 0 && self.missing == 0 && self.failed == 0
    }
}

#[derive(Debug, Clone)]
pub struct SalvageSnapshot {
    pub sample: Sample,
    pub phase: String,
    pub entries_found: u64,
    pub files_written: u64,
    pub bytes_done: u64,
    pub total_bytes: Option<u64>,
    pub current_path: Option<String>,
    pub finished: bool,
    pub cancelled: bool,
}

// ---------------------------------------------------------------------------
// Boot sector / geometry
// ---------------------------------------------------------------------------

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

fn fixed_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0 || *byte == 0x20)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

pub fn parse_boot(boot: &[u8]) -> Result<FatInfo, FatError> {
    if boot.len() < 512 {
        return Err(FatError::NotFat("boot sector is shorter than 512 bytes".to_string()));
    }
    if &boot[3..11] == b"EXFAT   " {
        return parse_exfat_boot(boot);
    }
    let bytes_per_sector = u16_at(boot, 0x0B) as u32;
    let sectors_per_cluster = boot[0x0D] as u32;
    let reserved_sectors = u16_at(boot, 0x0E) as u32;
    let num_fats = boot[0x10] as u32;
    let root_entries = u16_at(boot, 0x11) as u32;
    let total_sectors16 = u16_at(boot, 0x13) as u64;
    let media = boot[0x15];
    let fat_size16 = u16_at(boot, 0x16) as u32;
    let hidden_sectors = u32_at(boot, 0x1C);
    let total_sectors32 = u32_at(boot, 0x20) as u64;

    if ![512, 1024, 2048, 4096].contains(&bytes_per_sector) {
        return Err(FatError::NotFat(format!(
            "implausible bytes-per-sector {bytes_per_sector}"
        )));
    }
    if sectors_per_cluster == 0
        || !sectors_per_cluster.is_power_of_two()
        || sectors_per_cluster > 128
    {
        return Err(FatError::NotFat(format!(
            "implausible sectors-per-cluster {sectors_per_cluster}"
        )));
    }
    if reserved_sectors == 0 {
        return Err(FatError::NotFat("reserved sector count is zero".to_string()));
    }
    if num_fats == 0 || num_fats > 4 {
        return Err(FatError::NotFat(format!("implausible FAT count {num_fats}")));
    }
    let total_sectors = if total_sectors16 != 0 {
        total_sectors16
    } else {
        total_sectors32
    };
    if total_sectors == 0 {
        return Err(FatError::NotFat("total sector count is zero".to_string()));
    }

    // FAT32 is selected by the sector count, not by the fs_type string.
    let fat_size_sectors = if fat_size16 != 0 { fat_size16 } else { u32_at(boot, 0x24) };
    if fat_size_sectors == 0 {
        return Err(FatError::NotFat("FAT size is zero".to_string()));
    }
    let root_dir_sectors =
        ((root_entries as u64 * 32).div_ceil(bytes_per_sector as u64)) as u32;
    let first_root_sector = reserved_sectors as u64 + (num_fats * fat_size_sectors) as u64;
    let first_data_sector = first_root_sector + root_dir_sectors as u64;
    if first_data_sector >= total_sectors {
        return Err(FatError::Geometry(
            "data region starts beyond the volume".to_string(),
        ));
    }
    let data_sectors = total_sectors - first_data_sector;
    let cluster_count = (data_sectors / sectors_per_cluster as u64) as u32;
    let kind = if cluster_count < 4085 {
        FatKind::Fat12
    } else if cluster_count < 65525 {
        FatKind::Fat16
    } else {
        FatKind::Fat32
    };

    let mut warnings = Vec::new();
    if kind != FatKind::Fat32 && root_entries == 0 {
        return Err(FatError::Geometry(
            "FAT12/16 volume has no fixed root directory".to_string(),
        ));
    }
    if kind == FatKind::Fat32 {
        if root_entries != 0 {
            warnings.push("FAT32 boot sector declares a fixed root directory".to_string());
        }
        if fat_size16 != 0 {
            warnings.push("FAT32 boot sector uses the FAT12/16 FAT size field".to_string());
        }
    }
    let root_cluster = if kind == FatKind::Fat32 {
        let cluster = u32_at(boot, 0x2C);
        if cluster < 2 {
            warnings.push("FAT32 root cluster is invalid; using cluster 2".to_string());
            2
        } else {
            cluster
        }
    } else {
        0
    };
    let boot_signature = boot.get(510) == Some(&0x55) && boot.get(511) == Some(&0xAA);
    if !boot_signature {
        warnings.push("boot sector is missing the 0x55AA signature".to_string());
    }
    if kind == FatKind::Fat32 {
        let fs_type_hint = fixed_string(&boot[0x52..0x5A]);
        if !fs_type_hint.starts_with("FAT32") {
            warnings.push(format!(
                "fs_type hint `{fs_type_hint}` disagrees with the cluster count"
            ));
        }
    }

    let (volume_id, label_slice, hint_slice) = if kind == FatKind::Fat32 {
        (u32_at(boot, 0x43), &boot[0x47..0x52], &boot[0x52..0x5A])
    } else {
        let sig = boot.get(0x26).copied();
        if sig != Some(0x29) {
            warnings.push("extended boot signature is missing".to_string());
        }
        (u32_at(boot, 0x27), &boot[0x2B..0x36], &boot[0x36..0x3E])
    };
    let volume_label = {
        let label = fixed_string(label_slice);
        if label.is_empty() || label == "NO NAME" {
            None
        } else {
            Some(label)
        }
    };

    let cluster_size = bytes_per_sector * sectors_per_cluster;
    let fat_bytes = fat_size_sectors as u64 * bytes_per_sector as u64;
    if fat_bytes > MAX_FAT_BYTES {
        return Err(FatError::FatTooLarge(fat_bytes));
    }
    let max_resolvable = kind.max_cluster(fat_bytes) as u64;
    if cluster_count as u64 + 2 > max_resolvable {
        return Err(FatError::Geometry(format!(
            "{cluster_count} clusters do not fit in a {fat_bytes}-byte FAT"
        )));
    }

    Ok(FatInfo {
        kind,
        bytes_per_sector,
        sectors_per_cluster,
        cluster_size,
        reserved_sectors,
        num_fats,
        fat_size_sectors,
        root_entries,
        total_sectors,
        root_cluster,
        first_data_sector,
        cluster_count,
        media,
        volume_id,
        volume_label,
        oem: String::from_utf8_lossy(&boot[3..11]).trim().to_string(),
        fs_type_hint: fixed_string(hint_slice),
        hidden_sectors,
        boot_signature,
        warnings,
    })
}

impl FatKind {
    fn max_cluster(self, fat_bytes: u64) -> u32 {
        match self {
            Self::Fat12 => {
                let count = fat_bytes.saturating_mul(2) / 3;
                count.min(u32::MAX as u64) as u32
            }
            Self::Fat16 => (fat_bytes / 2).min(u32::MAX as u64) as u32,
            Self::Fat32 | Self::Exfat | Self::Ext4 | Self::Ntfs | Self::HfsPlus => {
                (fat_bytes / 4).min(u32::MAX as u64) as u32
            }
        }
    }
}

/// exFAT keeps its geometry in a different boot sector layout. It is mapped
/// onto [`FatInfo`] so the rest of the read planner can share cluster geometry
/// and the export writer. For exFAT, `reserved_sectors` holds `FatOffset`
/// (the sector where the FAT starts), because there is no reserved region.
fn parse_exfat_boot(boot: &[u8]) -> Result<FatInfo, FatError> {
    let sector_shift = boot[108];
    let cluster_shift = boot[109];
    if !(9..=12).contains(&sector_shift) {
        return Err(FatError::NotFat(format!(
            "implausible exFAT sector shift {sector_shift}"
        )));
    }
    let bytes_per_sector = 1u32 << sector_shift;
    if cluster_shift > 25 {
        return Err(FatError::NotFat(format!(
            "implausible exFAT cluster shift {cluster_shift}"
        )));
    }
    let sectors_per_cluster = 1u32 << cluster_shift;
    let cluster_size = bytes_per_sector.saturating_mul(sectors_per_cluster);
    if !(512..=32 * 1024 * 1024).contains(&cluster_size) {
        return Err(FatError::NotFat(format!(
            "implausible exFAT cluster size {cluster_size}"
        )));
    }

    let partition_offset = u64_at(boot, 64);
    let total_sectors = u64_at(boot, 72);
    let fat_offset = u32_at(boot, 80);
    let fat_size_sectors = u32_at(boot, 84);
    let first_data_sector = u32_at(boot, 88) as u64;
    let cluster_count = u32_at(boot, 92);
    let root_cluster = u32_at(boot, 96);
    let volume_id = u32_at(boot, 100);
    let revision = u16_at(boot, 104);
    let num_fats = boot[110] as u32;
    let percent_in_use = boot[112];

    if total_sectors == 0 {
        return Err(FatError::NotFat("exFAT volume length is zero".to_string()));
    }
    if fat_offset == 0 || fat_size_sectors == 0 {
        return Err(FatError::NotFat("exFAT FAT geometry is zero".to_string()));
    }
    if !(1..=2).contains(&num_fats) {
        return Err(FatError::NotFat(format!(
            "implausible exFAT FAT count {num_fats}"
        )));
    }
    if cluster_count == 0 {
        return Err(FatError::Geometry(
            "exFAT cluster count is zero".to_string(),
        ));
    }
    if first_data_sector >= total_sectors {
        return Err(FatError::Geometry(
            "exFAT cluster heap starts beyond the volume".to_string(),
        ));
    }
    let heap_sectors = cluster_count as u64 * sectors_per_cluster as u64;
    if first_data_sector.saturating_add(heap_sectors) > total_sectors {
        return Err(FatError::Geometry(format!(
            "exFAT cluster heap ({heap_sectors} sectors) runs past the volume"
        )));
    }
    let fat_end = fat_offset as u64 + fat_size_sectors as u64;
    if fat_end > first_data_sector {
        return Err(FatError::Geometry(
            "exFAT FAT overlaps the cluster heap".to_string(),
        ));
    }
    let fat_bytes = fat_size_sectors as u64 * bytes_per_sector as u64;
    if fat_bytes > MAX_FAT_BYTES {
        return Err(FatError::FatTooLarge(fat_bytes));
    }
    let max_resolvable = FatKind::Exfat.max_cluster(fat_bytes) as u64;
    if cluster_count as u64 + 2 > max_resolvable {
        return Err(FatError::Geometry(format!(
            "{cluster_count} clusters do not fit in a {fat_bytes}-byte exFAT FAT"
        )));
    }

    let mut warnings = Vec::new();
    if boot[11..64].iter().any(|byte| *byte != 0) {
        warnings.push("exFAT reserved boot bytes are not zero".to_string());
    }
    if revision != 0x0100 {
        warnings.push(format!(
            "exFAT revision {}.{} is newer than this reader",
            revision >> 8,
            revision & 0xFF
        ));
    }
    if percent_in_use > 100 {
        warnings.push(format!(
            "exFAT percent-in-use value {percent_in_use} is out of range"
        ));
    }
    if root_cluster < 2 || root_cluster >= cluster_count + 2 {
        warnings.push(format!(
            "exFAT root cluster {root_cluster} is outside the cluster heap"
        ));
    }
    let boot_signature = boot.get(510) == Some(&0x55) && boot.get(511) == Some(&0xAA);
    if !boot_signature {
        warnings.push("boot sector is missing the 0x55AA signature".to_string());
    }
    let _ = partition_offset;

    Ok(FatInfo {
        kind: FatKind::Exfat,
        bytes_per_sector,
        sectors_per_cluster,
        cluster_size,
        // Repurposed: exFAT FAT offset in sectors (no reserved region).
        reserved_sectors: fat_offset,
        num_fats,
        fat_size_sectors,
        root_entries: 0,
        total_sectors,
        root_cluster,
        first_data_sector,
        cluster_count,
        media: 0xF8,
        volume_id,
        volume_label: None,
        oem: "EXFAT".to_string(),
        fs_type_hint: "exFAT".to_string(),
        hidden_sectors: partition_offset.min(u32::MAX as u64) as u32,
        boot_signature,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Reading a volume
// ---------------------------------------------------------------------------

struct Volume {
    file: File,
    info: FatInfo,
    fat: Vec<u8>,
}

impl Volume {
    fn open(target: &TargetInfo) -> Result<Self, FatError> {
        let file = target.open()?;
        let mut boot = vec![0u8; 4096.min(target.size_bytes.max(512) as usize)];
        let read = read_exact_at(&file, &mut boot, 0)?;
        if read < 512 {
            return Err(FatError::NotFat("could not read a full boot sector".to_string()));
        }
        if target.filesystem.as_deref().map(|fs| !fs.to_ascii_lowercase().contains("fat") && !fs.to_ascii_lowercase().contains("msdos")).unwrap_or(false) {
            // Keep going: the boot sector is the authority, but add context.
        }
        let info = parse_boot(&boot)?;
        Self::from_parts(file, info)
    }

    /// Open a target using geometry supplied by a non-FAT planner (ext4).
    /// Only the FAT-family formats load a FAT; ext4 plans carry block runs.
    fn open_with_info(target: &TargetInfo, info: &FatInfo) -> Result<Self, FatError> {
        let file = target.open()?;
        Self::from_parts(file, info.clone())
    }

    fn from_parts(mut file: File, info: FatInfo) -> Result<Self, FatError> {
        let mut fat = Vec::new();
        if matches!(
            info.kind,
            FatKind::Fat12 | FatKind::Fat16 | FatKind::Fat32 | FatKind::Exfat
        ) {
            let fat_offset = info.reserved_sectors as u64 * info.bytes_per_sector as u64;
            let fat_len = info.fat_size_sectors as u64 * info.bytes_per_sector as u64;
            if fat_len > MAX_FAT_BYTES {
                return Err(FatError::FatTooLarge(fat_len));
            }
            fat = vec![0u8; fat_len as usize];
            read_exact_at(&mut file, &mut fat, fat_offset)?;
        }
        Ok(Self { file, info, fat })
    }

    fn fat_entry(&self, cluster: u32) -> u32 {
        match self.info.kind {
            FatKind::Fat12 => {
                let index = cluster as usize + cluster as usize / 2;
                if index + 1 >= self.fat.len() {
                    return 0;
                }
                let pair = u16::from_le_bytes([self.fat[index], self.fat[index + 1]]);
                if cluster & 1 == 1 {
                    (pair >> 4) as u32
                } else {
                    (pair & 0x0FFF) as u32
                }
            }
            FatKind::Fat16 => {
                let index = cluster as usize * 2;
                if index + 1 >= self.fat.len() {
                    return 0;
                }
                u16::from_le_bytes([self.fat[index], self.fat[index + 1]]) as u32
            }
            FatKind::Fat32 => {
                let index = cluster as usize * 4;
                if index + 3 >= self.fat.len() {
                    return 0;
                }
                u32::from_le_bytes([
                    self.fat[index],
                    self.fat[index + 1],
                    self.fat[index + 2],
                    self.fat[index + 3],
                ]) & 0x0FFF_FFFF
            }
            FatKind::Exfat => {
                let index = cluster as usize * 4;
                if index + 3 >= self.fat.len() {
                    return 0;
                }
                u32::from_le_bytes([
                    self.fat[index],
                    self.fat[index + 1],
                    self.fat[index + 2],
                    self.fat[index + 3],
                ])
            }
            FatKind::Ext4 | FatKind::Ntfs | FatKind::HfsPlus => 0,
        }
    }

    fn is_eoc(&self, value: u32) -> bool {
        match self.info.kind {
            FatKind::Fat12 => value >= 0x0FF8,
            FatKind::Fat16 => value >= 0xFFF8,
            FatKind::Fat32 => value >= 0x0FFF_FFF8,
            FatKind::Exfat => value >= 0xFFFF_FFF8,
            FatKind::Ext4 | FatKind::Ntfs | FatKind::HfsPlus => true,
        }
    }

    fn is_bad(&self, value: u32) -> bool {
        match self.info.kind {
            FatKind::Fat12 => value == 0x0FF7,
            FatKind::Fat16 => value == 0xFFF7,
            FatKind::Fat32 => value == 0x0FFF_FFF7,
            FatKind::Exfat => value == 0xFFFF_FFF7,
            FatKind::Ext4 | FatKind::Ntfs | FatKind::HfsPlus => false,
        }
    }

    fn is_free(&self, value: u32) -> bool {
        value == 0
    }

    fn chain(&self, start: u32, limit: u64) -> Chain {
        let mut chain = Chain::default();
        if start < 2 || start >= self.info.cluster_count + 2 {
            chain.invalid_start = true;
            return chain;
        }
        if limit == 0 {
            return chain;
        }
        let mut seen = HashSet::new();
        let mut cluster = start;
        while chain.clusters.len() < limit as usize {
            if !seen.insert(cluster) {
                chain.looped = true;
                break;
            }
            chain.clusters.push(cluster);
            let next = self.fat_entry(cluster);
            if self.is_eoc(next) {
                chain.terminated = true;
                break;
            }
            if self.is_free(next) {
                chain.ended_free = true;
                break;
            }
            if self.is_bad(next) {
                chain.hit_bad = true;
                break;
            }
            if next < 2 || next >= self.info.cluster_count + 2 {
                chain.invalid_next = true;
                break;
            }
            cluster = next;
        }
        if chain.clusters.len() as u64 >= limit {
            chain.reached_limit = true;
        }
        chain
    }

    fn read_bytes(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        read_exact_at(&mut self.file, buffer, offset)?;
        Ok(())
    }

    #[allow(dead_code)]
    fn read_cluster(&mut self, cluster: u32) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0u8; self.info.cluster_size as usize];
        self.read_cluster_into(cluster, &mut buffer)?;
        Ok(buffer)
    }

    fn read_cluster_into(&mut self, cluster: u32, buffer: &mut [u8]) -> io::Result<()> {
        let offset = self
            .info
            .cluster_offset(cluster)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cluster out of range"))?;
        self.read_bytes(offset, buffer)
    }

    fn read_dir_raw(&mut self, start_cluster: u32, limit: u64) -> io::Result<Vec<u8>> {
        let chain = self.chain(start_cluster, limit);
        let mut out = Vec::new();
        for cluster in chain.clusters {
            let offset = self
                .info
                .cluster_offset(cluster)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cluster out of range"))?;
            let at = out.len();
            out.resize(at + self.info.cluster_size as usize, 0);
            self.read_bytes(offset, &mut out[at..])?;
            if out.len() as u64 >= MAX_DIR_BYTES {
                break;
            }
        }
        Ok(out)
    }

    /// Read a contiguous (NoFatChain) exFAT directory. The FAT is not
    /// consulted, so the length comes from the stream extension.
    fn read_dir_contiguous(&mut self, start_cluster: u32, data_length: u64) -> io::Result<Vec<u8>> {
        if start_cluster < 2 || start_cluster >= self.info.cluster_count + 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory start cluster is outside the volume",
            ));
        }
        let needed = self
            .info
            .clusters_for(data_length.max(1))
            .max(1)
            .min(self.info.cluster_count as u64);
        let mut out = Vec::new();
        for cluster in start_cluster..start_cluster.saturating_add(needed as u32) {
            let offset = self
                .info
                .cluster_offset(cluster)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cluster out of range"))?;
            let at = out.len();
            out.resize(at + self.info.cluster_size as usize, 0);
            self.read_bytes(offset, &mut out[at..])?;
            if out.len() as u64 >= MAX_DIR_BYTES {
                break;
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default)]
struct Chain {
    clusters: Vec<u32>,
    terminated: bool,
    ended_free: bool,
    hit_bad: bool,
    invalid_start: bool,
    invalid_next: bool,
    looped: bool,
    reached_limit: bool,
}

/// Synthesize the implicit chain of an exFAT NoFatChain file: the clusters are
/// simply consecutive, so the FAT must not be consulted.
fn contiguous_chain(start: u32, needed: u64, cluster_count: u32) -> Chain {
    let mut chain = Chain::default();
    if start < 2 || start >= cluster_count + 2 {
        chain.invalid_start = true;
        return chain;
    }
    let available = (cluster_count as u64 + 2).saturating_sub(start as u64);
    let take = needed.min(available);
    chain.clusters = (start..start.saturating_add(take as u32)).collect();
    if take < needed {
        chain.invalid_next = true;
    } else {
        chain.terminated = true;
    }
    chain
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<usize> {
    let total = buffer.len();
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
    Ok(total)
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buffer, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Read as _, Seek as _};
    let mut clone = file.try_clone()?;
    clone.seek(std::io::SeekFrom::Start(offset))?;
    clone.read(buffer)
}

// ---------------------------------------------------------------------------
// Directory entries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawDirEntry {
    name: String,
    attributes: u8,
    start_cluster: u32,
    size: u64,
    data_length: u64,
    no_fat_chain: bool,
    modified: Option<String>,
    deleted: bool,
    lfn_lost: bool,
}

fn parse_directory(bytes: &[u8]) -> Vec<RawDirEntry> {
    let mut entries = Vec::new();
    let mut lfn_parts: Vec<(u8, Vec<u16>)> = Vec::new();
    let mut lfn_checksum = None;
    for chunk in bytes.chunks_exact(32) {
        let first = chunk[0];
        if first == 0x00 {
            break;
        }
        let attributes = chunk[0x0B];
        if attributes == 0x0F {
            // Long file name fragment.
            let sequence = first & 0x1F;
            let checksum = chunk[0x0D];
            if lfn_checksum.is_some() && lfn_checksum != Some(checksum) {
                lfn_parts.clear();
            }
            lfn_checksum = Some(checksum);
            let mut units = Vec::new();
            for range in [1..11, 14..26, 28..32] {
                for pair in chunk[range].chunks_exact(2) {
                    let unit = u16::from_le_bytes([pair[0], pair[1]]);
                    if unit == 0 || unit == 0xFFFF {
                        break;
                    }
                    units.push(unit);
                }
            }
            lfn_parts.push((sequence, units));
            continue;
        }

        let deleted = first == 0xE5;
        let short_name = short_name(chunk);
        let mut long_name = None;
        if !lfn_parts.is_empty() {
            if let Some(checksum) = lfn_checksum {
                if checksum == short_name_checksum(&chunk[0..11]) {
                    lfn_parts.sort_by_key(|(sequence, _)| *sequence);
                    let units: Vec<u16> = lfn_parts
                        .iter()
                        .flat_map(|(_, units)| units.iter().copied())
                        .collect();
                    let candidate = String::from_utf16_lossy(&units);
                    if !candidate.is_empty() {
                        long_name = Some(candidate);
                    }
                }
            }
            lfn_parts.clear();
            lfn_checksum = None;
        }

        if attributes & 0x08 != 0 && attributes & 0x10 == 0 {
            // Volume label entry.
            continue;
        }
        if short_name == "." || short_name == ".." {
            continue;
        }
        let start_cluster =
            (u16_at(chunk, 0x1A) as u32) | ((u16_at(chunk, 0x14) as u32) << 16);
        let size = u32_at(chunk, 0x1C) as u64;
        let modified = dos_timestamp(u16_at(chunk, 0x18), u16_at(chunk, 0x16));
        let lfn_lost = deleted && long_name.is_none();
        entries.push(RawDirEntry {
            name: long_name.unwrap_or_else(|| short_name.clone()),
            attributes,
            start_cluster,
            size,
            data_length: size,
            no_fat_chain: false,
            modified,
            deleted,
            lfn_lost,
        });
    }
    entries
}

fn short_name(chunk: &[u8]) -> String {
    let mut base: Vec<u8> = chunk[0..8].to_vec();
    let mut ext: Vec<u8> = chunk[8..11].to_vec();
    if base.first() == Some(&0xE5) {
        base[0] = b'_';
    }
    while base.last() == Some(&0x20) {
        base.pop();
    }
    while ext.last() == Some(&0x20) {
        ext.pop();
    }
    let base = String::from_utf8_lossy(&base).to_string();
    let ext = String::from_utf8_lossy(&ext).to_string();
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

fn short_name_checksum(name: &[u8]) -> u8 {
    let mut sum = 0u8;
    for byte in name {
        // VFAT rotates right, then adds the next name byte.
        sum = (sum >> 1) | ((sum & 1) << 7);
        sum = sum.wrapping_add(*byte);
    }
    sum
}

#[derive(Debug, Default)]
struct ExfatSystemEntry {
    kind: u8,
    start_cluster: u32,
    data_length: u64,
}

#[derive(Debug, Default)]
struct ExfatDirScan {
    entries: Vec<RawDirEntry>,
    label: Option<String>,
    system: Vec<ExfatSystemEntry>,
}

/// Parse exFAT directory entry sets. A file is one 0x85 entry followed by a
/// stream extension (0x40) and one or more name entries (0x41). The in-use bit
/// is 0x80, so clearing it marks a deleted entry without erasing its stream.
fn parse_exfat_directory(bytes: &[u8]) -> ExfatDirScan {
    let mut scan = ExfatDirScan::default();
    let total = bytes.len() / 32;
    let mut index = 0usize;
    while index < total {
        let chunk = &bytes[index * 32..index * 32 + 32];
        let first = chunk[0];
        if first == 0x00 {
            break;
        }
        let in_use = first & 0x80 != 0;
        let kind = first & 0x7F;
        match kind {
            0x01 | 0x02 => {
                scan.system.push(ExfatSystemEntry {
                    kind,
                    start_cluster: u32_at(chunk, 20),
                    data_length: u64_at(chunk, 24),
                });
                index += 1;
                continue;
            }
            0x03 => {
                let count = (chunk[1] as usize).min(11);
                let units: Vec<u16> = (0..count)
                    .map(|unit| u16::from_le_bytes([chunk[2 + unit * 2], chunk[3 + unit * 2]]))
                    .collect();
                let label = String::from_utf16_lossy(&units).trim().to_string();
                if !label.is_empty() {
                    scan.label = Some(label);
                }
                index += 1;
                continue;
            }
            0x05 => {}
            _ => {
                index += 1;
                continue;
            }
        }

        let secondary_count = chunk[1] as usize;
        let set_end = (index + 1 + secondary_count).min(total);
        let mut first_cluster = 0u32;
        let mut data_length = 0u64;
        let mut no_fat_chain = false;
        let mut name_units: Vec<u16> = Vec::new();
        for secondary in bytes[(index + 1) * 32..set_end * 32].chunks_exact(32) {
            match secondary[0] & 0x7F {
                0x40 => {
                    no_fat_chain = secondary[1] & 0x02 != 0;
                    first_cluster = u32_at(secondary, 20);
                    data_length = u64_at(secondary, 24);
                }
                0x41 => {
                    let name_length = secondary[1] as usize;
                    for unit in 0..15 {
                        if name_units.len() >= name_length.max(1) {
                            break;
                        }
                        let value = u16::from_le_bytes([
                            secondary[2 + unit * 2],
                            secondary[3 + unit * 2],
                        ]);
                        if value == 0 {
                            break;
                        }
                        name_units.push(value);
                    }
                }
                _ => {}
            }
        }
        let mut name = String::from_utf16_lossy(&name_units);
        if name.is_empty() {
            name = format!("deleted_{first_cluster:010}");
        }
        let deleted = !in_use;
        scan.entries.push(RawDirEntry {
            name,
            attributes: (u16_at(chunk, 4) & 0xFF) as u8,
            start_cluster: first_cluster,
            size: data_length,
            data_length,
            no_fat_chain,
            modified: exfat_timestamp(u32_at(chunk, 14)),
            deleted,
            lfn_lost: deleted && name_units.is_empty(),
        });
        index = set_end.max(index + 1);
    }
    scan
}

fn exfat_timestamp(stamp: u32) -> Option<String> {
    if stamp == 0 {
        return None;
    }
    let second = ((stamp & 0x1F) * 2) as u32;
    let minute = ((stamp >> 5) & 0x3F) as u32;
    let hour = ((stamp >> 11) & 0x1F) as u32;
    let day = ((stamp >> 16) & 0x1F) as u32;
    let month = ((stamp >> 21) & 0x0F) as u32;
    let year = 1980 + ((stamp >> 25) & 0x7F) as u32;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    ))
}

fn dos_timestamp(date: u16, time: u16) -> Option<String> {
    if date == 0 {
        return None;
    }
    let year = 1980 + ((date >> 9) & 0x7F) as u32;
    let month = ((date >> 5) & 0x0F) as u32;
    let day = (date & 0x1F) as u32;
    let hour = ((time >> 11) & 0x1F) as u32;
    let minute = ((time >> 5) & 0x3F) as u32;
    let second = ((time & 0x1F) * 2) as u32;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    ))
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

struct Walker<'a, F: FnMut(&SalvageSnapshot)> {
    volume: &'a mut Volume,
    entries: Vec<FatEntry>,
    directories: Vec<DirRecord>,
    visited_dirs: HashSet<u32>,
    exfat_system: Vec<ExfatSystemEntry>,
    warnings: Vec<String>,
    cancel: &'a AtomicBool,
    meter: &'a mut Meter,
    on_progress: &'a mut F,
    last_emit: Instant,
}

impl<F: FnMut(&SalvageSnapshot)> Walker<'_, F> {
    fn emit(&mut self) {
        if self.last_emit.elapsed() < Duration::from_millis(200) {
            return;
        }
        let sample = self
            .meter
            .observe(Stage::Salvaging, self.entries.len() as u64, None);
        (self.on_progress)(&SalvageSnapshot {
            sample,
            phase: "plan".to_string(),
            entries_found: self.entries.len() as u64,
            files_written: 0,
            bytes_done: 0,
            total_bytes: None,
            current_path: self
                .entries
                .last()
                .map(|entry| entry.path.clone())
                .or_else(|| self.directories.last().map(|dir| dir.path.clone())),
            finished: false,
            cancelled: false,
        });
        self.last_emit = Instant::now();
    }

    fn walk_directory(
        &mut self,
        start_cluster: u32,
        data_length: u64,
        no_fat_chain: bool,
        parent: &str,
        depth: usize,
        kind: EntryKind,
    ) -> Result<(), FatError> {
        if depth > MAX_DEPTH {
            self.warnings.push(format!(
                "{parent}: directory nesting exceeds {MAX_DEPTH}; not descending"
            ));
            return Ok(());
        }
        if !self.visited_dirs.insert(start_cluster) {
            self.warnings.push(format!(
                "{parent}: directory cluster {start_cluster} was already visited (loop)"
            ));
            return Ok(());
        }
        if self.volume.info.kind == FatKind::Exfat {
            let bytes = if no_fat_chain {
                self.volume.read_dir_contiguous(start_cluster, data_length)?
            } else {
                self.volume
                    .read_dir_raw(start_cluster, self.volume.info.cluster_count as u64)?
            };
            let scan = parse_exfat_directory(&bytes);
            if parent.is_empty() {
                if let Some(label) = scan.label.clone() {
                    self.volume.info.volume_label = Some(label);
                }
                self.exfat_system.extend(scan.system);
            }
            self.walk_raw_directory(scan.entries, parent, depth, kind)
        } else {
            let bytes = self
                .volume
                .read_dir_raw(start_cluster, self.volume.info.cluster_count as u64)?;
            self.walk_raw_directory(parse_directory(&bytes), parent, depth, kind)
        }
    }

    fn walk_raw_directory(
        &mut self,
        raws: Vec<RawDirEntry>,
        parent: &str,
        depth: usize,
        kind: EntryKind,
    ) -> Result<(), FatError> {
        for raw in raws {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if self.entries.len() + self.directories.len() >= MAX_ENTRIES {
                self.warnings.push(format!(
                    "stopped after {MAX_ENTRIES} directory entries; the rest were not walked"
                ));
                return Ok(());
            }
            let path = if parent.is_empty() {
                raw.name.clone()
            } else {
                format!("{parent}/{}", raw.name)
            };
            let entry_kind = if raw.deleted {
                EntryKind::Deleted
            } else {
                kind
            };

            if raw.attributes & 0x10 != 0 {
                self.directories.push(DirRecord {
                    path: path.clone(),
                    kind: entry_kind,
                    start_cluster: raw.start_cluster,
                    data_length: raw.data_length,
                    no_fat_chain: raw.no_fat_chain,
                    modified: raw.modified.clone(),
                    warnings: if raw.deleted {
                        vec!["deleted directory; contents may be partially reused".to_string()]
                    } else {
                        Vec::new()
                    },
                });
                if raw.start_cluster >= 2 {
                    self.walk_directory(
                        raw.start_cluster,
                        raw.data_length,
                        raw.no_fat_chain,
                        &path,
                        depth + 1,
                        entry_kind,
                    )?;
                } else if raw.deleted {
                    self.warnings
                        .push(format!("{path}: deleted directory has no start cluster"));
                }
                self.emit();
                continue;
            }

            let mut warnings = Vec::new();
            if raw.deleted {
                warnings.push("deleted entry; clusters may have been reused".to_string());
            }
            if raw.lfn_lost {
                warnings.push("long name was lost; short name is shown with `_`".to_string());
            }
            self.entries.push(FatEntry {
                id: 0,
                no_fat_chain: raw.no_fat_chain,
                path,
                name: raw.name,
                kind: entry_kind,
                state: EntryState::Empty,
                attributes: raw.attributes,
                size: raw.size,
                recoverable_size: 0,
                start_cluster: raw.start_cluster,
                runs: Vec::new(),
                contiguous: true,
                modified: raw.modified,
                deleted_name_reconstructed: raw.lfn_lost,
                warnings,
            });
            self.emit();
        }
        Ok(())
    }
}

pub fn plan<F>(
    target: &TargetInfo,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvagePlan, FatError>
where
    F: FnMut(&SalvageSnapshot),
{
    if target.size_bytes == 0 {
        return Err(FatError::NotFat("target has zero size".to_string()));
    }
    let mut volume = Volume::open(target)?;
    let info = volume.info.clone();
    let mut notes = vec![
        "The source is opened read-only; every byte is written to the destination only."
            .to_string(),
        format!(
            "{} with {}-byte clusters; {} clusters in the data region.",
            info.kind.label(),
            info.cluster_size,
            info.cluster_count
        ),
    ];
    for warning in &info.warnings {
        notes.push(format!("warning: {warning}"));
    }

    let mut meter = Meter::new();
    let started = Instant::now();
    let mut walker = Walker {
        volume: &mut volume,
        entries: Vec::new(),
        directories: Vec::new(),
        visited_dirs: HashSet::new(),
        exfat_system: Vec::new(),
        warnings: Vec::new(),
        cancel,
        meter: &mut meter,
        on_progress: &mut on_progress,
        last_emit: started,
    };

    // Fixed root directory for FAT12/16; cluster chain for FAT32 and exFAT.
    if matches!(info.kind, FatKind::Fat32 | FatKind::Exfat) {
        walker.walk_directory(info.root_cluster, 0, false, "", 0, EntryKind::Live)?;
    } else {
        let offset = (info.reserved_sectors as u64
            + info.num_fats as u64 * info.fat_size_sectors as u64)
            * info.bytes_per_sector as u64;
        let length = info.root_entries as u64 * 32;
        let mut bytes = vec![0u8; length as usize];
        read_exact_at(&walker.volume.file, &mut bytes, offset)?;
        walker.walk_raw_directory(parse_directory(&bytes), "", 0, EntryKind::Live)?;
    }

    let Walker {
        entries,
        directories,
        exfat_system,
        warnings,
        ..
    } = walker;

    // The walker may have found the exFAT volume label in the root directory.
    let info = volume.info.clone();
    if let Some(label) = &info.volume_label {
        notes.push(format!("Volume label: {label}"));
    }

    if cancel.load(Ordering::Relaxed) {
        let sample = meter.observe(Stage::Salvaging, entries.len() as u64, None);
        return Ok(empty_plan(
            target,
            options,
            info,
            notes,
            sample,
            true,
            warnings,
        ));
    }

    let mut entries = entries;
    let mut directories = directories;
    let mut warnings = warnings;

    // Live clusters are authoritative. A deleted file may only be recovered
    // where a live file has not reused the cluster.
    let mut claimed = vec![false; info.cluster_count as usize + 2];
    claim_directories(&mut claimed, &directories, &volume);
    claim_exfat_system(&mut claimed, &exfat_system, &volume);
    for entry in entries.iter_mut().filter(|entry| entry.kind == EntryKind::Live) {
        evaluate_entry(entry, &volume, &mut claimed, true, &mut warnings);
    }
    if options.include_deleted {
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.kind == EntryKind::Deleted)
        {
            evaluate_entry(entry, &volume, &mut claimed, false, &mut warnings);
        }
        // A second pass lets two deleted files that share clusters both be
        // reported, but the first one keeps ownership for orphan detection.
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.kind == EntryKind::Deleted)
        {
            if entry.state == EntryState::Ready {
                mark_runs(&mut claimed, &entry.runs);
            }
        }
    } else {
        entries.retain(|entry| entry.kind != EntryKind::Deleted);
        directories.retain(|dir| dir.kind != EntryKind::Deleted);
    }

    if options.lost_chains {
        let lost = if info.kind == FatKind::Exfat {
            find_lost_chains_exfat(&mut volume, &claimed, &exfat_system)
        } else {
            find_lost_chains(&volume, &claimed)
        };
        for (index, (start, count)) in lost.into_iter().enumerate() {
            entries.push(FatEntry {
                id: 0,
                no_fat_chain: false,
                path: format!("lost+found/lost_{start:010}.bin"),
                name: format!("lost_{start:010}.bin"),
                kind: EntryKind::LostChain,
                state: EntryState::Ready,
                attributes: 0,
                size: count as u64 * info.cluster_size as u64,
                recoverable_size: count as u64 * info.cluster_size as u64,
                start_cluster: start,
                runs: vec![ClusterRun { start, count }],
                contiguous: true,
                modified: None,
                deleted_name_reconstructed: false,
                warnings: vec![
                    "orphaned allocation: no directory entry refers to this run".to_string(),
                ],
            });
            if index >= 9_999 {
                warnings.push("lost-chain list truncated at 10,000 runs".to_string());
                break;
            }
        }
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
        fat: info.clone(),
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

#[allow(clippy::too_many_arguments)]
fn empty_plan(
    target: &TargetInfo,
    options: &SalvageOptions,
    info: FatInfo,
    notes: Vec<String>,
    sample: Sample,
    cancelled: bool,
    warnings: Vec<String>,
) -> SalvagePlan {
    let estimate = space::estimate(&[], 0, 64 * 1024, &options.destination);
    let _ = sample;
    SalvagePlan {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        fat: info,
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

fn claim_directories(claimed: &mut [bool], directories: &[DirRecord], volume: &Volume) {
    if matches!(volume.info.kind, FatKind::Fat32 | FatKind::Exfat) {
        let chain = volume.chain(volume.info.root_cluster, volume.info.cluster_count as u64);
        for cluster in chain.clusters {
            mark(claimed, cluster);
        }
    }
    for dir in directories {
        if dir.kind != EntryKind::Live || dir.start_cluster < 2 {
            continue;
        }
        let chain = volume.chain(dir.start_cluster, volume.info.cluster_count as u64);
        for cluster in chain.clusters {
            mark(claimed, cluster);
        }
    }
}

fn mark(claimed: &mut [bool], cluster: u32) {
    if let Some(slot) = claimed.get_mut(cluster as usize) {
        *slot = true;
    }
}

fn mark_runs(claimed: &mut [bool], runs: &[ClusterRun]) {
    for run in runs {
        for cluster in run.start..run.start.saturating_add(run.count) {
            mark(claimed, cluster);
        }
    }
}

fn evaluate_entry(
    entry: &mut FatEntry,
    volume: &Volume,
    claimed: &mut [bool],
    is_live: bool,
    warnings: &mut Vec<String>,
) {
    if entry.size == 0 {
        entry.state = EntryState::Empty;
        entry.recoverable_size = 0;
        return;
    }
    let needed = volume.info.clusters_for(entry.size);
    if entry.start_cluster < 2 {
        entry.state = EntryState::Overwritten;
        entry.recoverable_size = 0;
        entry
            .warnings
            .push("directory entry has no starting cluster".to_string());
        warnings.push(format!("{}: no starting cluster", entry.path));
        return;
    }
    let chain = if entry.no_fat_chain {
        contiguous_chain(
            entry.start_cluster,
            needed.max(1),
            volume.info.cluster_count,
        )
    } else {
        volume.chain(entry.start_cluster, needed.max(1))
    };
    if chain.invalid_start {
        entry.state = EntryState::Overwritten;
        entry.recoverable_size = 0;
        entry
            .warnings
            .push("starting cluster is outside the volume".to_string());
        return;
    }

    let mut runs: Vec<ClusterRun> = Vec::new();
    let mut usable_clusters = 0u64;
    let mut reused_at = None;
    for cluster in &chain.clusters {
        if !is_live && claimed.get(*cluster as usize).copied().unwrap_or(false) {
            reused_at = Some(*cluster);
            break;
        }
        let last = runs.last_mut();
        if let Some(last) = last {
            if last.start + last.count == *cluster {
                last.count += 1;
            } else {
                runs.push(ClusterRun {
                    start: *cluster,
                    count: 1,
                });
            }
        } else {
            runs.push(ClusterRun {
                start: *cluster,
                count: 1,
            });
        }
        usable_clusters += 1;
        if is_live {
            mark(claimed, *cluster);
        }
    }

    entry.runs = runs;
    entry.contiguous = entry.runs.len() <= 1;
    entry.recoverable_size = (usable_clusters as u64 * volume.info.cluster_size as u64)
        .min(entry.size);
    if let Some(cluster) = reused_at {
        entry.state = if entry.recoverable_size > 0 {
            EntryState::Partial
        } else {
            EntryState::Overwritten
        };
        entry.warnings.push(format!(
            "cluster {cluster} has been reused by a live file; recovery stops before it"
        ));
    } else if usable_clusters < needed {
        entry.state = if entry.recoverable_size > 0 {
            EntryState::Partial
        } else {
            EntryState::Overwritten
        };
        entry.warnings.push(format!(
            "chain has {usable_clusters} of {needed} clusters"
        ));
    } else {
        entry.state = EntryState::Ready;
    }
    if chain.looped {
        entry.warnings.push("cluster chain loops".to_string());
    }
    if chain.hit_bad {
        entry.warnings.push("chain reaches a cluster marked bad".to_string());
    }
    if chain.ended_free {
        entry
            .warnings
            .push("chain reaches a free cluster".to_string());
    }
    if chain.invalid_next {
        entry
            .warnings
            .push("chain points outside the volume".to_string());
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

fn claim_exfat_system(
    claimed: &mut [bool],
    system: &[ExfatSystemEntry],
    volume: &Volume,
) {
    for entry in system {
        if entry.start_cluster < 2 || entry.data_length == 0 {
            continue;
        }
        let count = volume
            .info
            .clusters_for(entry.data_length)
            .min(volume.info.cluster_count as u64);
        for cluster in entry.start_cluster..entry.start_cluster.saturating_add(count as u32) {
            mark(claimed, cluster);
        }
    }
}

/// Read the exFAT allocation bitmap into a per-cluster table.
fn exfat_allocation(volume: &mut Volume, system: &[ExfatSystemEntry]) -> Option<Vec<bool>> {
    let bitmap = system.iter().find(|entry| entry.kind == 0x01)?;
    if bitmap.start_cluster < 2 || bitmap.data_length == 0 {
        return None;
    }
    let bytes = volume
        .read_dir_contiguous(bitmap.start_cluster, bitmap.data_length)
        .ok()?;
    let total = volume.info.cluster_count as usize + 2;
    let mut allocated = vec![false; total];
    for (index, cluster) in (2..total).enumerate() {
        let byte = *bytes.get(index / 8)?;
        allocated[cluster] = byte & (1 << (index % 8)) != 0;
    }
    Some(allocated)
}

fn find_lost_chains_exfat(
    volume: &mut Volume,
    claimed: &[bool],
    system: &[ExfatSystemEntry],
) -> Vec<(u32, u32)> {
    let Some(allocated) = exfat_allocation(volume, system) else {
        // Without a readable bitmap the FAT is the only clue; NoFatChain
        // files are invisible there, but real chains are still useful.
        return find_lost_chains(volume, claimed);
    };
    let mut runs = Vec::new();
    let mut start = None;
    for cluster in 2..volume.info.cluster_count + 2 {
        let owned = claimed.get(cluster as usize).copied().unwrap_or(true);
        let is_lost = allocated
            .get(cluster as usize)
            .copied()
            .unwrap_or(false)
            && !owned;
        if is_lost {
            if start.is_none() {
                start = Some(cluster);
            }
        } else if let Some(first) = start.take() {
            runs.push((first, cluster - first));
        }
    }
    if let Some(first) = start {
        runs.push((first, volume.info.cluster_count + 2 - first));
    }
    runs
}

fn find_lost_chains(volume: &Volume, claimed: &[bool]) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    let mut start = None;
    for cluster in 2..volume.info.cluster_count + 2 {
        let allocated = !volume.is_free(volume.fat_entry(cluster));
        let owned = claimed.get(cluster as usize).copied().unwrap_or(true);
        if allocated && !owned {
            match start {
                Some(_) => {}
                None => start = Some(cluster),
            }
        } else if let Some(first) = start.take() {
            runs.push((first, cluster - first));
        }
    }
    if let Some(first) = start {
        runs.push((first, volume.info.cluster_count + 2 - first));
    }
    runs
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

const CRC_TABLE: [u32; 256] = make_crc_table();

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

#[derive(Debug, Clone, Copy)]
struct Crc32(u32);

impl Crc32 {
    fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    fn update(&mut self, bytes: &[u8]) {
        let mut value = self.0;
        for byte in bytes {
            value = CRC_TABLE[((value ^ *byte as u32) & 0xFF) as usize] ^ (value >> 8);
        }
        self.0 = value;
    }

    fn finish(self) -> u32 {
        self.0 ^ 0xFFFF_FFFF
    }
}

fn crc_file(path: &Path) -> io::Result<(u64, u32)> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; READ_CHUNK];
    let mut crc = Crc32::new();
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        crc.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((total, crc.finish()))
}

fn sanitize_component(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let cleaned = cleaned.trim_end_matches(['.', ' ']).trim();
    let cleaned = if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned.chars().take(120).collect()
    };
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    if reserved {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

fn sanitized_relative(path: &str) -> String {
    let parts: Vec<String> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .map(sanitize_component)
        .collect();
    if parts.is_empty() {
        "unnamed".to_string()
    } else {
        parts.join("/")
    }
}

fn export_relative(entry: &FatEntry) -> String {
    let relative = sanitized_relative(&entry.path);
    match entry.kind {
        EntryKind::Live => format!("live/{relative}"),
        EntryKind::Deleted => format!("deleted/{relative}"),
        EntryKind::LostChain => relative,
    }
}

fn unique_relative(base: &str, used: &mut HashSet<String>) -> String {
    let mut candidate = base.to_string();
    let mut counter = 1u32;
    while used.contains(&candidate.to_ascii_lowercase()) {
        let (stem, extension) = match base.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
            _ => (base, None),
        };
        candidate = match extension {
            Some(extension) => format!("{stem}~{counter}.{extension}"),
            None => format!("{base}~{counter}"),
        };
        counter += 1;
    }
    used.insert(candidate.to_ascii_lowercase());
    candidate
}

fn manifest_path(destination: &Path) -> PathBuf {
    destination.join("sectorscope-fat-manifest.json")
}

fn tree_path(destination: &Path) -> PathBuf {
    destination.join("sectorscope-fat-tree.json")
}

/// One file's payload, read from the FAT chain and written crash-safely.
#[allow(clippy::too_many_arguments)]
fn write_one<F>(
    volume: &mut Volume,
    entry: &FatEntry,
    export_path: &Path,
    destination: &Path,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    meter: &mut Meter,
    bytes_before: u64,
    total_bytes: u64,
    on_progress: &mut F,
) -> Result<(ExportedFile, bool), FatError>
where
    F: FnMut(&SalvageSnapshot),
{
    let mut record = ExportedFile {
        id: entry.id,
        path: entry.path.clone(),
        export_path: export_path.to_path_buf(),
        kind: entry.kind,
        state: entry.state,
        declared_size: entry.size,
        written_size: 0,
        crc32: 0,
        verified: None,
        skipped: false,
        error: None,
    };
    if let Some(parent) = export_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = {
        let name = export_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        export_path.with_file_name(format!(".{name}.part"))
    };
    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&part)?;
    let mut crc = Crc32::new();
    let mut remaining = entry.bytes_to_write();
    let mut cancelled = false;
    let mut buffer = vec![0u8; volume.info.cluster_size as usize];
    // A run starting at cluster 0 is a sparse hole (ext4); write zeros instead
    // of reading the source. FAT/exFAT never produce cluster 0.
    let zero_buffer = vec![0u8; volume.info.cluster_size as usize];
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    'outer: for run in &entry.runs {
        let zero_run = run.start == 0;
        for cluster in run.start..run.start.saturating_add(run.count) {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break 'outer;
            }
            let take = remaining.min(volume.info.cluster_size as u64) as usize;
            if take == 0 {
                break 'outer;
            }
            if !zero_run {
                if let Err(error) = volume.read_cluster_into(cluster, &mut buffer) {
                    record.error = Some(format!("read failed at cluster {cluster}: {error}"));
                    let _ = output.flush();
                    let _ = output.sync_all();
                    drop(output);
                    let _ = std::fs::rename(&part, export_path);
                    record.state = EntryState::Partial;
                    return Ok((record, false));
                }
            }
            let bytes = if zero_run {
                &zero_buffer[..take]
            } else {
                &buffer[..take]
            };
            if let Err(error) = output.write_all(bytes) {
                let _ = std::fs::remove_file(&part);
                record.written_size = 0;
                record.crc32 = 0;
                record.error = Some(format!("write failed: {error}"));
                return Ok((record, false));
            }
            crc.update(bytes);
            remaining -= take as u64;
            record.written_size += take as u64;
            let sample = meter.observe(
                Stage::Exporting,
                bytes_before + record.written_size,
                Some(total_bytes.max(1)),
            );
            if last_emit.elapsed() >= Duration::from_millis(100) {
                on_progress(&SalvageSnapshot {
                    sample,
                    phase: "export".to_string(),
                    entries_found: 0,
                    files_written: 0,
                    bytes_done: bytes_before + record.written_size,
                    total_bytes: Some(total_bytes),
                    current_path: Some(entry.path.clone()),
                    finished: false,
                    cancelled,
                });
                last_emit = Instant::now();
            }
        }
    }

    if cancelled {
        let _ = std::fs::remove_file(&part);
        record.written_size = 0;
        record.crc32 = 0;
        record.error = Some("cancelled".to_string());
        return Ok((record, true));
    }

    output.flush()?;
    output.sync_all()?;
    drop(output);
    if let Err(error) = std::fs::rename(&part, export_path) {
        let _ = std::fs::remove_file(&part);
        record.error = Some(format!("rename failed: {error}"));
        return Ok((record, false));
    }
    record.crc32 = crc.finish();

    if options.verify {
        match crc_file(export_path) {
            Ok((size, crc32)) => {
                if size == record.written_size && crc32 == record.crc32 {
                    record.verified = Some(true);
                } else {
                    record.verified = Some(false);
                    record.error = Some(format!(
                        "verification mismatch: wrote {} bytes crc {:08x}, read back {size} bytes crc {crc32:08x}",
                        record.written_size, record.crc32
                    ));
                }
            }
            Err(error) => {
                record.verified = Some(false);
                record.error = Some(format!("verification read failed: {error}"));
            }
        }
    }
    let _ = destination;
    Ok((record, false))
}

pub fn export<F>(
    target: &TargetInfo,
    plan: &SalvagePlan,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvageReport, FatError>
where
    F: FnMut(&SalvageSnapshot),
{
    let options = &plan.options;
    let destination = &options.destination;
    let dest_info = safety::inspect_destination(target, destination)
        .map_err(|error| FatError::Safety(error.to_string()))?;
    safety::require_space(plan.space.required, &dest_info)
        .map_err(|error| FatError::Safety(error.to_string()))?;
    if !plan.space.sufficient {
        return Err(FatError::InsufficientSpace {
            required: util::human_bytes(plan.space.required),
            available: plan
                .space
                .available
                .map(util::human_bytes)
                .unwrap_or_else(|| "unknown".to_string()),
        });
    }

    let started = Instant::now();
    let started_at = util::now_rfc3339();
    let mut volume = Volume::open_with_info(target, &plan.fat)?;
    let tree = tree_path(destination);
    let manifest = manifest_path(destination);
    std::fs::create_dir_all(destination)?;
    report::write_json(&tree, plan)?;

    let prior = if options.resume {
        load_prior(target, &manifest, plan)
    } else {
        None
    };
    let prior_files: HashMap<PathBuf, ExportedFile> = prior
        .map(|report| {
            report
                .files
                .into_iter()
                .map(|file| (file.export_path.clone(), file))
                .collect()
        })
        .unwrap_or_default();

    let mut used = HashSet::new();
    let mut assignments: Vec<(usize, PathBuf)> = Vec::new();
    for (index, entry) in plan.entries.iter().enumerate() {
        let relative = unique_relative(&export_relative(entry), &mut used);
        assignments.push((index, destination.join(relative)));
    }

    let mut directories_created = 0u64;
    for dir in &plan.directories {
        let relative = match dir.kind {
            EntryKind::Live => format!("live/{}", sanitized_relative(&dir.path)),
            EntryKind::Deleted => format!("deleted/{}", sanitized_relative(&dir.path)),
            EntryKind::LostChain => sanitized_relative(&dir.path),
        };
        let path = destination.join(relative);
        if !path.exists() {
            std::fs::create_dir_all(&path)?;
            directories_created += 1;
        }
    }

    let total_bytes: u64 = plan
        .entries
        .iter()
        .filter(|entry| entry.is_exportable(options.include_overwritten))
        .map(FatEntry::bytes_to_write)
        .sum();
    let mut meter = Meter::new();
    let mut files = Vec::new();
    let mut bytes_written = 0u64;
    let mut verified = 0u64;
    let mut failures = 0u64;
    let mut skipped = 0u64;
    let mut cancelled = false;
    let mut last_checkpoint = Instant::now();

    for (index, export_path) in assignments {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let entry = &plan.entries[index];
        if !entry.is_exportable(options.include_overwritten) {
            skipped += 1;
            files.push(ExportedFile {
                id: entry.id,
                path: entry.path.clone(),
                export_path,
                kind: entry.kind,
                state: entry.state,
                declared_size: entry.size,
                written_size: 0,
                crc32: 0,
                verified: None,
                skipped: true,
                error: Some(match entry.state {
                    EntryState::Overwritten => "clusters were reused; no payload remains".to_string(),
                    _ => "skipped".to_string(),
                }),
            });
            continue;
        }

        let expected = entry.bytes_to_write();
        if let Some(old) = prior_files.get(&export_path) {
            if old.written_size == expected && old.state == entry.state {
                if let Ok(metadata) = std::fs::metadata(&export_path) {
                    if metadata.len() != expected {
                        // Fall through and rewrite the incomplete file.
                    } else if options.verify {
                        match crc_file(&export_path) {
                            Ok((size, crc)) if size == expected && crc == old.crc32 => {
                                let mut resumed = old.clone();
                                resumed.verified = Some(true);
                                files.push(resumed);
                                verified += 1;
                                continue;
                            }
                            _ => {}
                        }
                    } else {
                        files.push(old.clone());
                        continue;
                    }
                }
            }
        }

        let (record, was_cancelled) = match write_one(
            &mut volume,
            entry,
            &export_path,
            destination,
            options,
            cancel,
            &mut meter,
            bytes_written,
            total_bytes,
            &mut on_progress,
        ) {
            Ok(result) => result,
            Err(error) => {
                failures += 1;
                files.push(ExportedFile {
                    id: entry.id,
                    path: entry.path.clone(),
                    export_path,
                    kind: entry.kind,
                    state: entry.state,
                    declared_size: entry.size,
                    written_size: 0,
                    crc32: 0,
                    verified: None,
                    skipped: false,
                    error: Some(error.to_string()),
                });
                continue;
            }
        };
        bytes_written = bytes_written.saturating_add(record.written_size);
        if record.verified == Some(true) {
            verified += 1;
        }
        if record.error.is_some() {
            failures += 1;
        }
        files.push(record);
        if was_cancelled {
            cancelled = true;
            break;
        }
        if last_checkpoint.elapsed() >= Duration::from_secs(2) {
            let snapshot = checkpoint(
                target,
                plan,
                destination,
                started_at.clone(),
                &files,
                directories_created,
                bytes_written,
                verified,
                failures,
                skipped,
                cancelled,
                &tree,
                &manifest,
                dest_info.free_bytes,
            );
            report::write_json(&manifest, &snapshot)?;
            last_checkpoint = Instant::now();
        }
    }

    let duration = started.elapsed();
    let mut notes = vec![
        "The source was read-only. The export is a separate copy; verify it before deleting anything."
            .to_string(),
        "Directories are split into live/, deleted/ and lost+found/ so their provenance stays obvious."
            .to_string(),
    ];
    if plan.totals.overwritten > 0 {
        notes.push(format!(
            "{} file(s) had no recoverable clusters and were listed but not written.",
            plan.totals.overwritten
        ));
    }
    if plan.totals.partial > 0 {
        notes.push(format!(
            "{} file(s) were only partially recoverable; the manifest records the exact size.",
            plan.totals.partial
        ));
    }
    if cancelled {
        notes.push("Export was cancelled; run again to resume from the manifest.".to_string());
    }
    if let Ok(throughput) = std::panic::catch_unwind(|| {
        if duration.as_secs_f64() > 0.0 {
            bytes_written as f64 / duration.as_secs_f64()
        } else {
            0.0
        }
    }) {
        notes.push(format!(
            "Wrote {} at {}.",
            util::human_bytes(bytes_written),
            util::human_rate(throughput)
        ));
    }
    let report = checkpoint(
        target,
        plan,
        destination,
        started_at,
        &files,
        directories_created,
        bytes_written,
        verified,
        failures,
        skipped,
        cancelled,
        &tree,
        &manifest,
        dest_info.free_bytes,
    );
    let mut report = report;
    report.finished_at = util::now_rfc3339();
    report.free_bytes_after = util::free_bytes(destination).ok();
    report.notes.extend(notes);
    report::write_json(&manifest, &report)?;

    let sample = meter.observe(
        Stage::Exporting,
        bytes_written,
        Some(total_bytes.max(1)),
    );
    on_progress(&SalvageSnapshot {
        sample,
        phase: "export".to_string(),
        entries_found: plan.entries.len() as u64,
        files_written: report.files.len() as u64,
        bytes_done: bytes_written,
        total_bytes: Some(total_bytes),
        current_path: None,
        finished: true,
        cancelled,
    });
    Ok(report)
}

/// Re-check an exported tree against its recorded manifest.
///
/// This never touches the source. It only reads the files named by the manifest
/// (the export destination) and compares their size and CRC32. It is safe to run
/// after copying the export to another disk.
pub fn verify_export(manifest_path: &Path) -> io::Result<VerifyReport> {
    let report: SalvageReport = report::load_json(manifest_path)?;
    let mut files = Vec::with_capacity(report.files.len());
    let mut ok = 0u64;
    let mut mismatched = 0u64;
    let mut missing = 0u64;
    let mut skipped = 0u64;
    let mut failed = 0u64;
    let mut total_bytes = 0u64;

    for file in &report.files {
        if file.skipped {
            skipped += 1;
            files.push(VerifyFile {
                id: file.id,
                path: file.path.clone(),
                export_path: file.export_path.clone(),
                expected_size: file.written_size,
                expected_crc32: file.crc32,
                actual_size: None,
                actual_crc32: None,
                status: VerifyStatus::Skipped,
                detail: Some("the manifest marked this file as skipped".to_string()),
            });
            continue;
        }
        match crc_file(&file.export_path) {
            Ok((size, crc)) => {
                total_bytes = total_bytes.saturating_add(size);
                let status = if size == file.written_size && crc == file.crc32 {
                    ok += 1;
                    VerifyStatus::Ok
                } else {
                    mismatched += 1;
                    VerifyStatus::Mismatch
                };
                let detail = if status == VerifyStatus::Mismatch {
                    Some(format!(
                        "manifest says {} bytes crc {:08x}; found {size} bytes crc {crc:08x}",
                        file.written_size, file.crc32
                    ))
                } else {
                    file.error.clone()
                };
                files.push(VerifyFile {
                    id: file.id,
                    path: file.path.clone(),
                    export_path: file.export_path.clone(),
                    expected_size: file.written_size,
                    expected_crc32: file.crc32,
                    actual_size: Some(size),
                    actual_crc32: Some(crc),
                    status,
                    detail,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing += 1;
                files.push(VerifyFile {
                    id: file.id,
                    path: file.path.clone(),
                    export_path: file.export_path.clone(),
                    expected_size: file.written_size,
                    expected_crc32: file.crc32,
                    actual_size: None,
                    actual_crc32: None,
                    status: VerifyStatus::Missing,
                    detail: Some(format!("cannot read {}: {error}", file.export_path.display())),
                });
            }
            Err(error) => {
                failed += 1;
                files.push(VerifyFile {
                    id: file.id,
                    path: file.path.clone(),
                    export_path: file.export_path.clone(),
                    expected_size: file.written_size,
                    expected_crc32: file.crc32,
                    actual_size: None,
                    actual_crc32: None,
                    status: VerifyStatus::Failed,
                    detail: Some(format!("cannot read {}: {error}", file.export_path.display())),
                });
            }
        }
    }

    let mut notes = vec![
        "Re-verification read only the exported files; the source was not opened.".to_string(),
        "A mismatch can mean media rot, a bad copy to this disk, or an edited file.".to_string(),
    ];
    if report.cancelled {
        notes.push(
            "The original export was cancelled, so the manifest may be incomplete.".to_string(),
        );
    }

    Ok(VerifyReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        source_target: report.target.clone(),
        manifest_path: manifest_path.to_path_buf(),
        manifest_generated_at: report.finished_at.clone(),
        files,
        checked: report.files.len() as u64,
        ok,
        mismatched,
        missing,
        skipped,
        failed,
        total_bytes,
        notes,
    })
}

fn load_prior(target: &TargetInfo, manifest: &Path, plan: &SalvagePlan) -> Option<SalvageReport> {
    let report: SalvageReport = report::load_json(manifest).ok()?;
    if report.target.path != target.path
        || report.fat.volume_id != plan.fat.volume_id
        || report.fat.cluster_count != plan.fat.cluster_count
    {
        return None;
    }
    Some(report)
}

#[allow(clippy::too_many_arguments)]
fn checkpoint(
    target: &TargetInfo,
    plan: &SalvagePlan,
    destination: &Path,
    started_at: String,
    files: &[ExportedFile],
    directories_created: u64,
    bytes_written: u64,
    verified: u64,
    failures: u64,
    skipped: u64,
    cancelled: bool,
    tree: &Path,
    manifest: &Path,
    free_before: Option<u64>,
) -> SalvageReport {
    SalvageReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        started_at,
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        destination: destination.to_path_buf(),
        fat: plan.fat.clone(),
        options: plan.options.clone(),
        files: files.to_vec(),
        directories_created,
        bytes_written,
        verified,
        failures,
        skipped,
        required_bytes: plan.space.required,
        free_bytes_before: free_before,
        free_bytes_after: None,
        cancelled,
        tree_path: tree.to_path_buf(),
        manifest_path: manifest.to_path_buf(),
        notes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device;

    const SECTOR: usize = 512;
    const TOTAL: usize = 5004;
    const RESERVED: usize = 1;
    const FATS: usize = 2;
    const FAT_SIZE: usize = 20;
    const ROOT_ENTRIES: usize = 32;
    const FIRST_DATA: usize = RESERVED + FATS * FAT_SIZE + (ROOT_ENTRIES * 32 / SECTOR);

    fn set_u16(buffer: &mut [u8], offset: usize, value: u16) {
        buffer[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u32(buffer: &mut [u8], offset: usize, value: u32) {
        buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u64(buffer: &mut [u8], offset: usize, value: u64) {
        buffer[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn fat16_set(image: &mut [u8], cluster: u16, value: u16) {
        let offset = RESERVED * SECTOR + cluster as usize * 2;
        set_u16(image, offset, value);
    }

    fn cluster_offset(cluster: u16) -> usize {
        (FIRST_DATA + (cluster as usize - 2)) * SECTOR
    }

    fn put_cluster(image: &mut [u8], cluster: u16, bytes: &[u8]) {
        let offset = cluster_offset(cluster);
        image[offset..offset + bytes.len()].copy_from_slice(bytes);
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
        set_u16(entry, 0x18, 0x5A21); // 2025-01-01
        set_u16(entry, 0x16, 0x6000); // 12:00:00
    }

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
        for cluster in [4u16, 5, 6, 8] {
            fat16_set(&mut image, cluster, 0xFFFF);
        }
        fat16_set(&mut image, 2, 3);
        fat16_set(&mut image, 3, 0xFFFF);
        fat16_set(&mut image, 7, 8);

        let hello: Vec<u8> = (0..600).map(|index| (index % 251) as u8).collect();
        put_cluster(&mut image, 2, &hello[..512]);
        put_cluster(&mut image, 3, &hello[512..]);

        let root = (RESERVED + FATS * FAT_SIZE) * SECTOR;
        dir_entry(&mut image, root, b"HELLO   TXT", 0x20, 2, 600, false);
        dir_entry(&mut image, root + 32, b"SUBDIR     ", 0x10, 4, 0, false);
        dir_entry(&mut image, root + 64, b"GONE    BIN", 0x20, 6, 100, true);

        let sub = cluster_offset(4);
        dir_entry(&mut image, sub, b"INNER   TXT", 0x20, 5, 15, false);
        put_cluster(&mut image, 5, b"inner contents\n");
        put_cluster(&mut image, 6, &vec![0xABu8; 100]);
        put_cluster(&mut image, 7, &vec![0xCDu8; 512]);
        put_cluster(&mut image, 8, &vec![0xEFu8; 512]);

        std::fs::write(path, &image).unwrap();
        hello
    }

    fn test_options(destination: &Path) -> SalvageOptions {
        SalvageOptions {
            destination: destination.to_path_buf(),
            ..Default::default()
        }
    }

    fn boot_sector() -> Vec<u8> {
        vec![0u8; 512]
    }

    #[test]
    fn parses_fat12_and_fat32_boot_sectors() {
        let mut fat12 = boot_sector();
        set_u16(&mut fat12, 0x0B, 512);
        fat12[0x0D] = 1;
        set_u16(&mut fat12, 0x0E, 1);
        fat12[0x10] = 1;
        set_u16(&mut fat12, 0x11, 16);
        set_u16(&mut fat12, 0x13, 2000);
        set_u16(&mut fat12, 0x16, 6);
        fat12[0x26] = 0x29;
        fat12[0x36..0x3E].copy_from_slice(b"FAT12   ");
        fat12[510] = 0x55;
        fat12[511] = 0xAA;
        let info = parse_boot(&fat12).unwrap();
        assert_eq!(info.kind, FatKind::Fat12);
        assert_eq!(info.cluster_count, 1992);

        let mut fat32 = boot_sector();
        set_u16(&mut fat32, 0x0B, 512);
        fat32[0x0D] = 1;
        set_u16(&mut fat32, 0x0E, 32);
        fat32[0x10] = 2;
        set_u16(&mut fat32, 0x11, 0);
        set_u32(&mut fat32, 0x20, 100_000);
        set_u32(&mut fat32, 0x24, 800);
        set_u32(&mut fat32, 0x2C, 2);
        fat32[0x43..0x47].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        fat32[0x47..0x52].copy_from_slice(b"FAT32VOL   ");
        fat32[0x52..0x5A].copy_from_slice(b"FAT32   ");
        fat32[510] = 0x55;
        fat32[511] = 0xAA;
        let info = parse_boot(&fat32).unwrap();
        assert_eq!(info.kind, FatKind::Fat32);
        assert_eq!(info.root_cluster, 2);
        assert_eq!(info.cluster_count, 98_368);
    }

    #[test]
    fn reassembles_and_validates_long_names() {
        let short = b"LONGNA~1TXT";
        assert_eq!(short_name_checksum(short), 0xF4);
        let checksum = short_name_checksum(short);
        let mut bytes = vec![0u8; 64];
        let lfn = &mut bytes[0..32];
        lfn[0] = 0x41;
        lfn[0x0B] = 0x0F;
        lfn[0x0D] = checksum;
        let units: Vec<u16> = "Long Name.txt".encode_utf16().collect();
        let mut position = 0usize;
        for offset in [1usize, 14, 28] {
            let slots = if offset == 28 { 2 } else if offset == 14 { 6 } else { 5 };
            for slot in 0..slots {
                let value = units.get(position).copied().unwrap_or(0xFFFF);
                let at = offset + slot * 2;
                lfn[at..at + 2].copy_from_slice(&value.to_le_bytes());
                if position < units.len() {
                    position += 1;
                }
            }
        }
        let entry = &mut bytes[32..64];
        entry[0..11].copy_from_slice(short);
        entry[0x0B] = 0x20;
        set_u16(entry, 0x1A, 2);
        set_u32(entry, 0x1C, 10);
        let parsed = parse_directory(&bytes);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Long Name.txt");
    }

    #[test]
    fn plans_live_deleted_and_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        build_fat16(&source);
        let target = device::inspect_target(&source).unwrap();
        let options = test_options(dir.path());
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();

        assert_eq!(plan.fat.kind, FatKind::Fat16);
        assert_eq!(plan.fat.volume_label.as_deref(), Some("TESTVOL"));
        assert_eq!(plan.entries.len(), 3);
        let hello = plan
            .entries
            .iter()
            .find(|entry| entry.path == "HELLO.TXT")
            .unwrap();
        assert_eq!(hello.kind, EntryKind::Live);
        assert_eq!(hello.state, EntryState::Ready);
        assert_eq!(hello.size, 600);
        assert_eq!(hello.recoverable_size, 600);
        assert_eq!(hello.runs.len(), 1);
        assert!(hello.contiguous);
        let inner = plan
            .entries
            .iter()
            .find(|entry| entry.path == "SUBDIR/INNER.TXT")
            .unwrap();
        assert_eq!(inner.size, 15);
        let gone = plan
            .entries
            .iter()
            .find(|entry| entry.path == "_ONE.BIN")
            .unwrap();
        assert_eq!(gone.kind, EntryKind::Deleted);
        assert_eq!(gone.state, EntryState::Ready);
        assert!(gone.deleted_name_reconstructed);
        assert_eq!(plan.directories.len(), 1);
    }

    #[test]
    fn exports_verifies_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        let hello = build_fat16(&source);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let options = test_options(&destination);
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        assert!(plan.space.sufficient);
        let report = export(&target, &plan, &cancel, |_| {}).unwrap();

        assert_eq!(report.bytes_written, 600 + 15 + 100);
        assert_eq!(report.failures, 0);
        assert_eq!(
            report
                .files
                .iter()
                .filter(|file| file.verified == Some(true))
                .count(),
            3
        );
        assert_eq!(
            std::fs::read(destination.join("live/HELLO.TXT")).unwrap(),
            hello
        );
        assert_eq!(
            std::fs::read(destination.join("live/SUBDIR/INNER.TXT")).unwrap(),
            b"inner contents\n"
        );
        assert_eq!(
            std::fs::read(destination.join("deleted/_ONE.BIN")).unwrap(),
            vec![0xABu8; 100]
        );
        assert!(report.manifest_path.exists());
        assert!(report.tree_path.exists());

        let again = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(again.bytes_written, 0, "verified files should be skipped");
        assert_eq!(again.files.len(), 3);
        assert_eq!(again.failures, 0);

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 3);
        assert!(verify.healthy());

        std::fs::write(destination.join("live/HELLO.TXT"), b"tampered").unwrap();
        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.mismatched, 1);
        assert!(!verify.healthy());
    }

    #[test]
    fn follows_fragmented_chains() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        let hello = build_fat16(&source);
        let mut image = std::fs::read(&source).unwrap();
        // Move the second half of HELLO.TXT from cluster 3 to cluster 9.
        fat16_set(&mut image, 2, 9);
        fat16_set(&mut image, 9, 0xFFFF);
        let second = hello[512..].to_vec();
        let target = cluster_offset(9);
        image[target..target + second.len()].copy_from_slice(&second);
        std::fs::write(&source, &image).unwrap();

        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let options = test_options(&destination);
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        let entry = plan
            .entries
            .iter()
            .find(|entry| entry.path == "HELLO.TXT")
            .unwrap();
        assert_eq!(entry.runs.len(), 2);
        assert!(!entry.contiguous);
        assert_eq!(entry.state, EntryState::Ready);
        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.failures, 0);
        assert_eq!(
            std::fs::read(destination.join("live/HELLO.TXT")).unwrap(),
            hello
        );
    }

    #[test]
    fn deleted_entry_is_overwritten_when_a_live_file_reuses_its_cluster() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        build_fat16(&source);
        let mut image = std::fs::read(&source).unwrap();
        let root = (RESERVED + FATS * FAT_SIZE) * SECTOR;
        dir_entry(&mut image, root + 96, b"LIVE2   BIN", 0x20, 6, 100, false);
        std::fs::write(&source, &image).unwrap();

        let target = device::inspect_target(&source).unwrap();
        let options = test_options(dir.path());
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        let deleted = plan
            .entries
            .iter()
            .find(|entry| entry.path == "_ONE.BIN")
            .unwrap();
        assert_eq!(deleted.kind, EntryKind::Deleted);
        assert_eq!(deleted.state, EntryState::Overwritten);
        assert_eq!(deleted.recoverable_size, 0);
        assert_eq!(plan.totals.overwritten, 1);
        assert!(!deleted.is_exportable(false));
        assert!(!deleted.is_exportable(true));
    }

    #[test]
    fn finds_orphaned_allocations() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fat16.img");
        build_fat16(&source);
        let target = device::inspect_target(&source).unwrap();
        let mut options = test_options(dir.path());
        options.lost_chains = true;
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        let lost: Vec<&FatEntry> = plan
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::LostChain)
            .collect();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].start_cluster, 7);
        assert_eq!(lost[0].runs[0].count, 2);
        assert_eq!(lost[0].size, 1024);
    }

    // -- exFAT ------------------------------------------------------------

    const EX_SECTOR: usize = 512;
    const EX_TOTAL: usize = 2048;
    const EX_SPC: usize = 8;
    const EX_FAT_OFF: usize = 1;
    const EX_HEAP: usize = 32;
    const EX_CLUSTERS: u32 = 100;
    const EX_ROOT: u32 = 2;
    const EX_BITMAP: u32 = 3;

    fn exfat_cluster_offset(cluster: u32) -> usize {
        (EX_HEAP + (cluster as usize - 2) * EX_SPC) * EX_SECTOR
    }

    fn exfat_set_fat(image: &mut [u8], cluster: u32, value: u32) {
        set_u32(image, EX_FAT_OFF * EX_SECTOR + cluster as usize * 4, value);
    }

    fn exfat_file_set(
        root: &mut [u8],
        pos: &mut usize,
        name: &str,
        cluster: u32,
        size: u64,
        no_fat_chain: bool,
        deleted: bool,
    ) {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_length = units.len();
        let mut primary = [0u8; 32];
        primary[0] = if deleted { 0x05 } else { 0x85 };
        primary[1] = (1 + name_length.div_ceil(15)) as u8;
        set_u16(&mut primary, 4, 0x20);
        root[*pos..*pos + 32].copy_from_slice(&primary);
        *pos += 32;

        let mut stream = [0u8; 32];
        stream[0] = if deleted { 0x40 } else { 0xC0 };
        stream[1] = if no_fat_chain { 0x02 } else { 0x01 };
        stream[3] = name_length as u8;
        set_u64(&mut stream, 8, size);
        set_u32(&mut stream, 20, cluster);
        set_u64(&mut stream, 24, size);
        root[*pos..*pos + 32].copy_from_slice(&stream);
        *pos += 32;

        for (index, chunk) in units.chunks(15).enumerate() {
            let mut entry = [0u8; 32];
            entry[0] = if deleted { 0x41 } else { 0xC1 };
            entry[1] = chunk.len() as u8;
            for (unit, value) in chunk.iter().enumerate() {
                entry[2 + unit * 2..4 + unit * 2].copy_from_slice(&value.to_le_bytes());
            }
            let _ = index;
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
        exfat_set_fat(&mut image, EX_ROOT, eoc);
        exfat_set_fat(&mut image, EX_BITMAP, eoc);
        exfat_set_fat(&mut image, 6, 8);
        exfat_set_fat(&mut image, 8, eoc);

        let bitmap_len = (EX_CLUSTERS as usize).div_ceil(8);
        let mut bitmap = vec![0u8; bitmap_len];
        for cluster in [EX_ROOT, EX_BITMAP, 4, 6, 8] {
            let index = (cluster - 2) as usize;
            bitmap[index / 8] |= 1 << (index % 8);
        }
        let offset = exfat_cluster_offset(EX_BITMAP);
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

        exfat_file_set(&mut root, &mut pos, "HELLO.TXT", 4, 600, true, false);
        exfat_file_set(&mut root, &mut pos, "GONE.BIN", 5, 700, true, true);
        exfat_file_set(&mut root, &mut pos, "FRAG.BIN", 6, 5000, false, false);
        root[pos..pos + 32].fill(0);

        let offset = exfat_cluster_offset(EX_ROOT);
        image[offset..offset + root.len()].copy_from_slice(&root);

        let payload = |cluster: u32, size: usize| -> Vec<u8> {
            (0..size)
                .map(|index| ((index * 7 + cluster as usize) % 251) as u8)
                .collect()
        };
        let hello = payload(4, 600);
        let offset = exfat_cluster_offset(4);
        image[offset..offset + hello.len()].copy_from_slice(&hello);
        let gone = payload(5, 700);
        let offset = exfat_cluster_offset(5);
        image[offset..offset + gone.len()].copy_from_slice(&gone);
        let frag = payload(6, 5000);
        let first = exfat_cluster_offset(6);
        image[first..first + EX_SPC * EX_SECTOR]
            .copy_from_slice(&frag[..EX_SPC * EX_SECTOR]);
        let second = exfat_cluster_offset(8);
        image[second..second + frag.len() - EX_SPC * EX_SECTOR]
            .copy_from_slice(&frag[EX_SPC * EX_SECTOR..]);

        std::fs::write(path, &image).unwrap();
        image
    }

    #[test]
    fn parses_exfat_boot_and_plans_entries() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("exfat.img");
        build_exfat(&source);
        let target = device::inspect_target(&source).unwrap();
        let options = test_options(dir.path());
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();

        assert_eq!(plan.fat.kind, FatKind::Exfat);
        assert_eq!(plan.fat.volume_label.as_deref(), Some("SYNTH"));
        assert_eq!(plan.fat.cluster_count, EX_CLUSTERS);
        assert_eq!(plan.entries.len(), 3);

        let hello = plan
            .entries
            .iter()
            .find(|entry| entry.path == "HELLO.TXT")
            .unwrap();
        assert!(hello.no_fat_chain);
        assert_eq!(hello.state, EntryState::Ready);
        assert_eq!(hello.size, 600);

        let gone = plan
            .entries
            .iter()
            .find(|entry| entry.path == "GONE.BIN")
            .unwrap();
        assert_eq!(gone.kind, EntryKind::Deleted);
        assert_eq!(gone.state, EntryState::Ready);
        assert_eq!(gone.size, 700);

        let frag = plan
            .entries
            .iter()
            .find(|entry| entry.path == "FRAG.BIN")
            .unwrap();
        assert!(!frag.no_fat_chain);
        assert_eq!(frag.runs.len(), 2);
        assert_eq!((frag.runs[0].start, frag.runs[0].count), (6, 1));
        assert_eq!((frag.runs[1].start, frag.runs[1].count), (8, 1));
        assert_eq!(frag.recoverable_size, 5000);
    }

    #[test]
    fn exports_and_verifies_exfat_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("exfat.img");
        let image = build_exfat(&source);
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let options = test_options(&destination);
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        let report = export(&target, &plan, &cancel, |_| {}).unwrap();

        assert_eq!(report.bytes_written, 600 + 700 + 5000);
        assert_eq!(report.failures, 0);
        let hello_offset = exfat_cluster_offset(4);
        assert_eq!(
            std::fs::read(destination.join("live/HELLO.TXT")).unwrap(),
            image[hello_offset..hello_offset + 600]
        );
        let mut expected_frag = Vec::new();
        let first = exfat_cluster_offset(6);
        expected_frag.extend_from_slice(&image[first..first + EX_SPC * EX_SECTOR]);
        let second = exfat_cluster_offset(8);
        expected_frag.extend_from_slice(&image[second..second + 5000 - EX_SPC * EX_SECTOR]);
        assert_eq!(
            std::fs::read(destination.join("live/FRAG.BIN")).unwrap(),
            expected_frag
        );
        assert_eq!(
            std::fs::read(destination.join("deleted/GONE.BIN")).unwrap().len(),
            700
        );

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 3);
        assert!(verify.healthy());
    }

    #[test]
    fn exfat_lost_chains_use_the_allocation_bitmap() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("exfat.img");
        let mut image = build_exfat(&source);
        let bitmap_offset = exfat_cluster_offset(EX_BITMAP);
        for cluster in [9u32, 10] {
            let index = (cluster - 2) as usize;
            image[bitmap_offset + index / 8] |= 1 << (index % 8);
            let offset = exfat_cluster_offset(cluster);
            image[offset..offset + EX_SECTOR].fill(0xA5);
        }
        std::fs::write(&source, &image).unwrap();

        let target = device::inspect_target(&source).unwrap();
        let mut options = test_options(dir.path());
        options.lost_chains = true;
        let cancel = AtomicBool::new(false);
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        let lost: Vec<&FatEntry> = plan
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::LostChain)
            .collect();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].start_cluster, 9);
        assert_eq!(lost[0].runs[0].count, 2);
    }
}
