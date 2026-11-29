//! Read-only NTFS preview and export.
//!
//! NTFS is a record-based filesystem: every file, directory and metadata
//! object is an MFT record made of typed attributes. This module reads the
//! boot sector to find the MFT, applies the update-sequence fixups, decodes
//! non-resident `$DATA` runlists into ordered cluster runs, walks directory
//! indexes, and hands the result to the shared export/verification pipeline.
//!
//! Scope is deliberately honest:
//!
//! * live files and directories are reconstructed from `$INDEX_ROOT` and
//!   `$INDEX_ALLOCATION`;
//! * deleted records are previewed by scanning the MFT, because NTFS removes
//!   their directory index entry;
//! * resident (tiny) files live inside the MFT record and are reported, not
//!   exported;
//! * compressed streams are exported as their raw compressed bytes, encrypted
//!   streams are skipped, and `$ATTRIBUTE_LIST` extents are reported.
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

const NTFS_OEM: &[u8; 8] = b"NTFS    ";
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ROOT: u32 = 0x90;
const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
const ATTR_BITMAP: u32 = 0xB0;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_END: u32 = 0xFFFF_FFFF;
const FIRST_USER_RECORD: u32 = 16;
const MAX_RECORDS: u64 = 4_000_000;
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 2_000_000;
const ROOT_RECORD: u32 = 5;
const BITMAP_RECORD: u32 = 6;

#[derive(Debug, Error)]
pub enum NtfsError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not an NTFS filesystem: {0}")]
    NotNtfs(String),
    #[error("invalid NTFS geometry: {0}")]
    Geometry(String),
    #[error("unsupported NTFS feature: {0}")]
    Unsupported(String),
    #[error("no salvageable entries")]
    Empty,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NtfsInfo {
    cluster_size: u32,
    bytes_per_sector: u32,
    sectors_per_cluster: u32,
    total_sectors: u64,
    cluster_count: u32,
    record_size: u32,
    index_size: u32,
    serial: u64,
    hidden_sectors: u32,
    mft_lcn: u64,
    mft_mirror_lcn: u64,
    label: Option<String>,
    warnings: Vec<String>,
}

impl NtfsInfo {
    fn to_fat_info(&self) -> FatInfo {
        FatInfo {
            kind: FatKind::Ntfs,
            bytes_per_sector: self.cluster_size,
            sectors_per_cluster: 1,
            cluster_size: self.cluster_size,
            reserved_sectors: 0,
            num_fats: 0,
            fat_size_sectors: 0,
            root_entries: 0,
            total_sectors: self.cluster_count as u64,
            root_cluster: ROOT_RECORD,
            first_data_sector: 0,
            cluster_count: self.cluster_count,
            media: 0xF8,
            volume_id: self.serial as u32,
            volume_label: self.label.clone(),
            oem: "NTFS".to_string(),
            fs_type_hint: "NTFS".to_string(),
            hidden_sectors: self.hidden_sectors,
            boot_signature: true,
            warnings: self.warnings.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct NameInfo {
    name: String,
    size: u64,
    namespace: u8,
}

#[derive(Debug, Clone, Default)]
struct ParsedRecord {
    in_use: bool,
    is_dir: bool,
    names: Vec<NameInfo>,
    data_size: u64,
    runs: Vec<ClusterRun>,
    resident_data: u64,
    compressed: bool,
    encrypted: bool,
    index_root: Option<Vec<u8>>,
    index_runs: Vec<ClusterRun>,
    index_data_size: u64,
    bitmap: Option<Vec<u8>>,
    bitmap_runs: Vec<ClusterRun>,
    bitmap_size: u64,
    volume_name: Option<String>,
    warnings: Vec<String>,
}

impl ParsedRecord {
    fn preferred_name(&self) -> Option<&NameInfo> {
        self.names
            .iter()
            .find(|name| name.namespace != 2)
            .or_else(|| self.names.first())
    }
}

struct NtfsVolume {
    file: File,
    info: NtfsInfo,
    mft_runs: Vec<ClusterRun>,
    mft_records: u64,
    bitmap: Option<Vec<u8>>,
    cache: HashMap<u32, ParsedRecord>,
}

/// Cheap signature check used to route a target to the NTFS planner.
pub fn probe(target: &TargetInfo) -> bool {
    let Ok(mut file) = target.open() else {
        return false;
    };
    let mut boot = [0u8; 512];
    if file.read_exact(&mut boot).is_err() {
        return false;
    }
    &boot[3..11] == NTFS_OEM && u16_at(&boot, 510) == 0xAA55
}

impl NtfsVolume {
    fn open(target: &TargetInfo) -> Result<Self, NtfsError> {
        let mut file = target.open()?;
        let mut boot = [0u8; 512];
        file.read_exact(&mut boot)
            .map_err(|error| NtfsError::NotNtfs(format!("cannot read the boot sector: {error}")))?;
        let info = parse_boot(&boot)?;
        let mut volume = Self {
            file,
            info,
            mft_runs: Vec::new(),
            mft_records: 0,
            bitmap: None,
            cache: HashMap::new(),
        };
        let mft = volume
            .parse_record(0)
            .map_err(|error| NtfsError::Geometry(format!("MFT record 0 is unreadable: {error}")))?;
        if mft.runs.is_empty() {
            return Err(NtfsError::Geometry(
                "MFT record 0 has no data run".to_string(),
            ));
        }
        if mft.data_size == 0 {
            return Err(NtfsError::Geometry(
                "MFT record 0 declares zero length".to_string(),
            ));
        }
        volume.mft_runs = mft.runs.clone();
        volume.mft_records =
            (mft.data_size / volume.info.record_size as u64).min(MAX_RECORDS);
        volume.cache.clear();
        Ok(volume)
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        read_exact_at(&mut self.file, buffer, offset)
    }

    /// Read bytes addressed by a runlist, translating through the runs in
    /// logical order. A run starting at cluster 0 is a sparse hole.
    fn read_runs(
        &mut self,
        runs: &[ClusterRun],
        offset: u64,
        buffer: &mut [u8],
    ) -> io::Result<()> {
        let cluster_size = self.info.cluster_size as u64;
        let mut done = 0usize;
        let mut logical = 0u64;
        for run in runs {
            let run_bytes = run.count as u64 * cluster_size;
            if offset >= logical + run_bytes {
                logical += run_bytes;
                continue;
            }
            let within = offset - logical;
            let mut cluster_index = within / cluster_size;
            let mut in_cluster = within % cluster_size;
            while done < buffer.len() && cluster_index < run.count as u64 {
                let cluster = run.start as u64 + cluster_index;
                let take = ((cluster_size - in_cluster).min((buffer.len() - done) as u64)) as usize;
                if run.start == 0 {
                    buffer[done..done + take].fill(0);
                } else {
                    read_exact_at(
                        &self.file,
                        &mut buffer[done..done + take],
                        cluster * cluster_size + in_cluster,
                    )?;
                }
                done += take;
                cluster_index += 1;
                in_cluster = 0;
            }
            if done == buffer.len() {
                return Ok(());
            }
            logical += run_bytes;
        }
        if done < buffer.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "runlist ended before the expected length",
            ));
        }
        Ok(())
    }

    fn parse_record(&mut self, number: u32) -> Result<ParsedRecord, NtfsError> {
        if let Some(record) = self.cache.get(&number) {
            return Ok(record.clone());
        }
        if self.mft_runs.is_empty() && number != 0 {
            return Err(NtfsError::Geometry(
                "the MFT runlist is not loaded yet".to_string(),
            ));
        }
        let record_size = self.info.record_size as u64;
        let mut bytes = vec![0u8; record_size as usize];
        if self.mft_runs.is_empty() {
            // Bootstrap: record 0 sits at the MFT LCN from the boot sector.
            let offset = self.info.mft_lcn * self.info.cluster_size as u64;
            self.read_at(offset, &mut bytes)?;
        } else {
            let offset = number as u64 * record_size;
            let runs = self.mft_runs.clone();
            self.read_runs(&runs, offset, &mut bytes)?;
        }
        let record = parse_record_bytes(number, &mut bytes, self.info.bytes_per_sector as usize)?;
        self.cache.insert(number, record.clone());
        Ok(record)
    }

    fn load_bitmap(&mut self) -> Result<(), NtfsError> {
        let record = self.parse_record(BITMAP_RECORD)?;
        if let Some(bytes) = record.bitmap {
            self.bitmap = Some(bytes);
            return Ok(());
        }
        if record.bitmap_runs.is_empty() || record.bitmap_size == 0 {
            return Ok(());
        }
        let mut bytes = vec![0u8; record.bitmap_size as usize];
        let runs = record.bitmap_runs.clone();
        self.read_runs(&runs, 0, &mut bytes)?;
        self.bitmap = Some(bytes);
        Ok(())
    }

    fn cluster_allocated(&self, cluster: u32) -> Option<bool> {
        let bytes = self.bitmap.as_ref()?;
        let index = cluster as usize;
        let byte = *bytes.get(index / 8)?;
        Some((byte >> (index % 8)) & 1 == 1)
    }

    fn volume_label(&mut self) -> Option<String> {
        let record = self.parse_record(3).ok()?;
        record.volume_name
    }

    fn index_entries(
        &mut self,
        record: &ParsedRecord,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<(u64, String)>, NtfsError> {
        let mut entries = Vec::new();
        if let Some(root) = &record.index_root {
            parse_index_entries(root, 0x10, &mut entries, warnings);
        }
        if !record.index_runs.is_empty() && record.index_data_size > 0 {
            let index_size = self.info.index_size as u64;
            let blocks = record.index_data_size.div_ceil(index_size);
            let runs = record.index_runs.clone();
            for block in 0..blocks {
                let mut bytes = vec![0u8; index_size as usize];
                self.read_runs(&runs, block * index_size, &mut bytes)?;
                if &bytes[0..4] != b"INDX" {
                    warnings.push(format!(
                        "index block {} does not start with INDX",
                        block
                    ));
                    continue;
                }
                if let Err(error) = apply_fixup(&mut bytes, self.info.bytes_per_sector as usize) {
                    warnings.push(format!("index block {} fixup failed: {error}", block));
                    continue;
                }
                parse_index_entries(&bytes, 0x18, &mut entries, warnings);
            }
        }
        Ok(entries)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dir<F>(
        &mut self,
        number: u32,
        parent: &str,
        depth: usize,
        state: &mut WalkState,
        cancel: &AtomicBool,
        meter: &mut Meter,
        on_progress: &mut F,
    ) -> Result<(), NtfsError>
    where
        F: FnMut(&SalvageSnapshot),
    {
        if depth > MAX_DEPTH {
            state
                .warnings
                .push(format!("{parent}: directory nesting exceeds {MAX_DEPTH}"));
            return Ok(());
        }
        if !state.visited.insert(number) {
            return Ok(());
        }
        if state.entries.len() + state.directories.len() >= MAX_ENTRIES {
            state
                .warnings
                .push(format!("stopped after {MAX_ENTRIES} entries"));
            return Ok(());
        }
        let record = match self.parse_record(number) {
            Ok(record) => record,
            Err(error) => {
                state
                    .warnings
                    .push(format!("{parent}: record {number} is unreadable: {error}"));
                return Ok(());
            }
        };
        if !record.is_dir {
            state
                .warnings
                .push(format!("{parent}: record {number} is not a directory"));
            return Ok(());
        }
        let mut warnings = Vec::new();
        let entries = match self.index_entries(&record, &mut warnings) {
            Ok(entries) => entries,
            Err(error) => {
                state
                    .warnings
                    .push(format!("{parent}: directory index failed: {error}"));
                return Ok(());
            }
        };
        state.warnings.extend(warnings);

        for (child_ref, entry_name) in entries {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let child_number = (child_ref & 0x0000_FFFF_FFFF_FFFF) as u32;
            if child_number == 0 || entry_name.is_empty() || entry_name == "." || entry_name == ".." {
                continue;
            }
            // Records 0..15 are NTFS metadata ($MFT, $LogFile, $Secure, …).
            // They are not user data and $Extend would otherwise pull in the
            // quota, object-id and reparse indexes.
            if child_number < FIRST_USER_RECORD {
                continue;
            }
            if !state.live_records.insert(child_number) {
                continue;
            }
            let child = match self.parse_record(child_number) {
                Ok(child) => child,
                Err(error) => {
                    let path = join_path(parent, &entry_name);
                    state
                        .warnings
                        .push(format!("{path}: record {child_number} is unreadable: {error}"));
                    continue;
                }
            };
            let name = child
                .preferred_name()
                .map(|info| info.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or(entry_name);
            let path = join_path(parent, &name);

            if child.is_dir {
                state.directories.push(DirRecord {
                    path: path.clone(),
                    kind: EntryKind::Live,
                    start_cluster: 0,
                    data_length: 0,
                    no_fat_chain: true,
                    modified: None,
                    warnings: Vec::new(),
                });
                self.walk_dir(
                    child_number,
                    &path,
                    depth + 1,
                    state,
                    cancel,
                    meter,
                    on_progress,
                )?;
                continue;
            }

            if child.encrypted {
                state.skipped_encrypted += 1;
                continue;
            }
            if child.resident_data > 0 && child.runs.is_empty() {
                state.skipped_resident += 1;
                continue;
            }
            let size = child.data_size;
            let mut entry_warnings = child.warnings.clone();
            if child.compressed {
                entry_warnings.push(
                    "the NTFS stream is compressed; exported bytes are the compressed stream"
                        .to_string(),
                );
            }
            let entry_state = if size == 0 {
                EntryState::Empty
            } else if child.runs.is_empty() {
                entry_warnings.push("no readable data run".to_string());
                EntryState::Overwritten
            } else if child.compressed {
                EntryState::Partial
            } else {
                EntryState::Ready
            };
            let contiguous = child
                .runs
                .first()
                .map(|run| run.count as u64 * self.info.cluster_size as u64 >= size)
                .unwrap_or(false);
            state.entries.push(FatEntry {
                id: 0,
                no_fat_chain: true,
                path,
                name,
                kind: EntryKind::Live,
                state: entry_state,
                attributes: 0x20,
                size,
                recoverable_size: if entry_state == EntryState::Overwritten {
                    0
                } else {
                    size
                },
                start_cluster: child.runs.first().map(|run| run.start).unwrap_or(0),
                runs: child.runs,
                contiguous,
                modified: None,
                deleted_name_reconstructed: false,
                warnings: entry_warnings,
            });

            if state.entries.len() % 64 == 0 {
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
        Ok(())
    }

    /// Preview deleted records. NTFS removes the directory entry, so the MFT
    /// is the only place the record survives; the name comes from its
    /// `$FILE_NAME` attribute, and `$Bitmap` says whether its clusters were
    /// reused.
    fn scan_deleted<F>(
        &mut self,
        state: &mut WalkState,
        cancel: &AtomicBool,
        meter: &mut Meter,
        on_progress: &mut F,
    ) -> Result<(), NtfsError>
    where
        F: FnMut(&SalvageSnapshot),
    {
        let mut found = 0u64;
        let mut unreadable = 0u64;
        let mut last_emit = Instant::now();
        for number in FIRST_USER_RECORD..self.mft_records.min(u32::MAX as u64) as u32 {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if state.live_records.contains(&number) || state.visited.contains(&number) {
                continue;
            }
            if state.entries.len() + state.directories.len() >= MAX_ENTRIES {
                state
                    .warnings
                    .push(format!("stopped after {MAX_ENTRIES} entries"));
                break;
            }
            let record = match self.parse_record(number) {
                Ok(record) => record,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            if record.in_use || record.is_dir {
                continue;
            }
            if record.data_size == 0 {
                continue;
            }
            if record.encrypted {
                state.skipped_encrypted += 1;
                continue;
            }
            if record.resident_data > 0 && record.runs.is_empty() {
                state.skipped_resident += 1;
                continue;
            }
            let mut free = 0u64;
            let mut reused = 0u64;
            let mut unknown = 0u64;
            for run in record.runs.iter().filter(|run| run.start != 0) {
                for cluster in run.start..run.start.saturating_add(run.count) {
                    if cluster >= self.info.cluster_count {
                        unknown += 1;
                        continue;
                    }
                    match self.cluster_allocated(cluster) {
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
            let name = record
                .preferred_name()
                .map(|info| info.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("record_{number}.bin"));
            let mut warnings = vec![
                "the directory entry is gone; the parent path is unknown".to_string(),
            ];
            if reused > 0 {
                warnings.push(format!(
                    "{reused} of {total} clusters are allocated to something else, so those bytes are unreliable"
                ));
            }
            if unknown > 0 {
                warnings.push(format!(
                    "{unknown} of {total} clusters could not be checked against $Bitmap"
                ));
            }
            state.entries.push(FatEntry {
                id: 0,
                no_fat_chain: true,
                path: name.clone(),
                name,
                kind: EntryKind::Deleted,
                state: entry_state,
                attributes: 0x20,
                size: record.data_size,
                recoverable_size: if entry_state == EntryState::Overwritten {
                    0
                } else {
                    record.data_size
                },
                start_cluster: record.runs.first().map(|run| run.start).unwrap_or(0),
                runs: record.runs,
                contiguous: false,
                modified: None,
                deleted_name_reconstructed: false,
                warnings,
            });
            found += 1;

            if last_emit.elapsed() >= Duration::from_millis(250) {
                let sample = meter.observe(
                    Stage::Salvaging,
                    number as u64,
                    Some(self.mft_records),
                );
                on_progress(&SalvageSnapshot {
                    sample,
                    phase: "plan".to_string(),
                    entries_found: state.entries.len() as u64,
                    files_written: 0,
                    bytes_done: 0,
                    total_bytes: None,
                    current_path: Some(format!("record {number}")),
                    finished: false,
                    cancelled: false,
                });
                last_emit = Instant::now();
            }
        }
        if found > 0 {
            state.notes.push(format!(
                "{found} deleted MFT record(s) previewed; parent paths are unknown"
            ));
        }
        if unreadable > 0 {
            state
                .warnings
                .push(format!("{unreadable} unreadable MFT record(s) were skipped"));
        }
        Ok(())
    }
}

struct WalkState {
    entries: Vec<FatEntry>,
    directories: Vec<DirRecord>,
    visited: HashSet<u32>,
    live_records: HashSet<u32>,
    warnings: Vec<String>,
    notes: Vec<String>,
    skipped_resident: u64,
    skipped_encrypted: u64,
}

pub fn plan<F>(
    target: &TargetInfo,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvagePlan, NtfsError>
where
    F: FnMut(&SalvageSnapshot),
{
    if target.size_bytes == 0 {
        return Err(NtfsError::NotNtfs("target has zero size".to_string()));
    }
    let mut volume = NtfsVolume::open(target)?;
    if let Some(label) = volume.volume_label() {
        volume.info.label = Some(label);
    }
    if options.orphan_inodes {
        volume.load_bitmap()?;
    }
    let info = volume.info.clone();
    let mut notes = vec![
        "The source is opened read-only; every byte is written to the destination only.".to_string(),
        format!(
            "NTFS with {}-byte clusters, {} clusters and {}-byte MFT records.",
            info.cluster_size, info.cluster_count, info.record_size
        ),
    ];
    if let Some(label) = &info.label {
        notes.push(format!("Volume label: {label}"));
    }
    for warning in &info.warnings {
        notes.push(format!("warning: {warning}"));
    }

    let mut meter = Meter::new();
    let mut state = WalkState {
        entries: Vec::new(),
        directories: Vec::new(),
        visited: HashSet::new(),
        live_records: HashSet::new(),
        warnings: Vec::new(),
        notes: Vec::new(),
        skipped_resident: 0,
        skipped_encrypted: 0,
    };
    volume.walk_dir(
        ROOT_RECORD,
        "",
        0,
        &mut state,
        cancel,
        &mut meter,
        &mut on_progress,
    )?;
    if options.orphan_inodes {
        volume.scan_deleted(&mut state, cancel, &mut meter, &mut on_progress)?;
    }

    if state.skipped_resident > 0 {
        state.notes.push(format!(
            "{} resident file(s) live inside MFT records and are not exported",
            state.skipped_resident
        ));
    }
    if state.skipped_encrypted > 0 {
        state.notes.push(format!(
            "{} encrypted file(s) were skipped",
            state.skipped_encrypted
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
    info: &NtfsInfo,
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

fn parse_boot(boot: &[u8]) -> Result<NtfsInfo, NtfsError> {
    if boot.len() < 512 {
        return Err(NtfsError::NotNtfs("boot sector is too short".to_string()));
    }
    if &boot[3..11] != NTFS_OEM {
        return Err(NtfsError::NotNtfs(
            "the OEM identifier is not `NTFS    `".to_string(),
        ));
    }
    if u16_at(boot, 510) != 0xAA55 {
        return Err(NtfsError::NotNtfs(
            "the boot sector signature 0xAA55 is missing".to_string(),
        ));
    }
    let bytes_per_sector = u16_at(boot, 0x0B) as u32;
    if !(256..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
        return Err(NtfsError::Geometry(format!(
            "implausible bytes per sector {bytes_per_sector}"
        )));
    }
    let sectors_per_cluster = boot[0x0D] as u32;
    if sectors_per_cluster == 0
        || sectors_per_cluster > 128
        || !sectors_per_cluster.is_power_of_two()
    {
        return Err(NtfsError::Geometry(format!(
            "implausible sectors per cluster {sectors_per_cluster}"
        )));
    }
    let cluster_size = bytes_per_sector * sectors_per_cluster;
    let total_sectors = {
        let wide = u64_at(boot, 0x28);
        if wide > 0 {
            wide
        } else {
            u32_at(boot, 0x20) as u64
        }
    };
    if total_sectors == 0 {
        return Err(NtfsError::Geometry(
            "the total sector count is zero".to_string(),
        ));
    }
    let cluster_count = (total_sectors / sectors_per_cluster as u64)
        .min(u32::MAX as u64) as u32;
    if cluster_count == 0 {
        return Err(NtfsError::Geometry(
            "the cluster count is zero".to_string(),
        ));
    }
    let mft_lcn = u64_at(boot, 0x30);
    let mft_mirror_lcn = u64_at(boot, 0x38);
    if mft_lcn == 0 || mft_lcn >= cluster_count as u64 {
        return Err(NtfsError::Geometry(format!(
            "MFT cluster {mft_lcn} is outside the volume"
        )));
    }
    let mft_record_size =
        record_size(boot[0x40] as i8, cluster_size, bytes_per_sector, "MFT record")?;
    let index_size = record_size(
        boot[0x44] as i8,
        cluster_size,
        bytes_per_sector,
        "index buffer",
    )?;

    let mut warnings = Vec::new();
    if mft_mirror_lcn == mft_lcn {
        warnings.push("the MFT mirror points at the primary MFT".to_string());
    }

    Ok(NtfsInfo {
        cluster_size,
        bytes_per_sector,
        sectors_per_cluster,
        total_sectors,
        cluster_count,
        record_size: mft_record_size,
        index_size,
        serial: u64_at(boot, 0x48),
        hidden_sectors: u32_at(boot, 0x1C),
        mft_lcn,
        mft_mirror_lcn,
        label: None,
        warnings,
    })
}

fn record_size(raw: i8, cluster_size: u32, sector_size: u32, what: &str) -> Result<u32, NtfsError> {
    let size = if raw > 0 {
        raw as u32 * cluster_size
    } else if raw < 0 {
        let shift = (-raw) as u32;
        if shift > 20 {
            return Err(NtfsError::Geometry(format!(
                "implausible {what} size exponent {shift}"
            )));
        }
        1u32 << shift
    } else {
        return Err(NtfsError::Geometry(format!(
            "{what} size is zero"
        )));
    };
    if size < 256 || size > 65_536 || !size.is_power_of_two() || size % sector_size != 0 {
        return Err(NtfsError::Geometry(format!(
            "implausible {what} size {size}"
        )));
    }
    Ok(size)
}

fn apply_fixup(bytes: &mut [u8], sector_size: usize) -> Result<(), String> {
    if bytes.len() < 8 || sector_size == 0 || bytes.len() % sector_size != 0 {
        return Err("record is not a whole number of sectors".to_string());
    }
    let usa_offset = u16_at(bytes, 0x04) as usize;
    let usa_count = u16_at(bytes, 0x06) as usize;
    let expected = bytes.len() / sector_size + 1;
    if usa_count != expected {
        return Err(format!(
            "update sequence count {usa_count} does not match {expected} sectors"
        ));
    }
    if usa_offset < 8 || usa_offset + usa_count * 2 > bytes.len() {
        return Err("update sequence array is outside the record".to_string());
    }
    let usn = u16_at(bytes, usa_offset);
    for index in 1..usa_count {
        let end = index * sector_size;
        if u16_at(bytes, end - 2) != usn {
            return Err(format!("sector {index} does not end with the update sequence"));
        }
        let saved = u16_at(bytes, usa_offset + index * 2);
        bytes[end - 2..end].copy_from_slice(&saved.to_le_bytes());
    }
    Ok(())
}

fn parse_record_bytes(
    number: u32,
    bytes: &mut [u8],
    sector_size: usize,
) -> Result<ParsedRecord, NtfsError> {
    if bytes.len() < 48 || &bytes[0..4] != b"FILE" {
        return Err(NtfsError::Geometry(format!(
            "record {number} does not start with FILE"
        )));
    }
    apply_fixup(bytes, sector_size).map_err(|error| {
        NtfsError::Geometry(format!("record {number} fixup failed: {error}"))
    })?;
    let flags = u16_at(bytes, 0x16);
    let mut record = ParsedRecord {
        in_use: flags & 0x0001 != 0,
        is_dir: flags & 0x0002 != 0,
        ..Default::default()
    };
    let used = u32_at(bytes, 0x18) as usize;
    let end = used.clamp(48, bytes.len());
    let mut pos = u16_at(bytes, 0x14) as usize;
    if pos < 48 || pos >= end {
        return Err(NtfsError::Geometry(format!(
            "record {number} has an invalid first attribute offset {pos}"
        )));
    }

    while pos + 8 <= end {
        let kind = u32_at(bytes, pos);
        if kind == ATTR_END {
            break;
        }
        let length = u32_at(bytes, pos + 4) as usize;
        if length < 24 || pos + length > end {
            record
                .warnings
                .push(format!("attribute at {pos} has an invalid length {length}"));
            break;
        }
        let attr = &bytes[pos..pos + length];
        let non_resident = attr[8] != 0;
        let name_len = attr[9] as usize;
        let name_offset = u16_at(attr, 0x0A) as usize;
        let attr_name = if name_len > 0 {
            let start = name_offset;
            let finish = start + name_len * 2;
            if finish <= attr.len() {
                utf16_string(&attr[start..finish])
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let attr_flags = u16_at(attr, 0x0C);

        match kind {
            ATTR_FILE_NAME if !non_resident => {
                if let Some((value_offset, value_len)) = resident_value(attr) {
                    if let Some(name) = parse_file_name(&attr[value_offset..value_offset + value_len])
                    {
                        record.names.push(name);
                    }
                }
            }
            ATTR_DATA if attr_name.is_empty() => {
                if non_resident {
                    if let Some((runs, data_size)) = parse_non_resident(attr, length) {
                        record.runs = runs;
                        record.data_size = data_size;
                    }
                } else if let Some((offset, len)) = resident_value(attr) {
                    record.resident_data = len as u64;
                    record.data_size = len as u64;
                    let _ = offset;
                }
                record.compressed = attr_flags & 0x0001 != 0;
                record.encrypted = attr_flags & 0x4000 != 0;
            }
            ATTR_INDEX_ROOT if !non_resident => {
                if let Some((offset, len)) = resident_value(attr) {
                    record.index_root = Some(attr[offset..offset + len].to_vec());
                }
            }
            ATTR_INDEX_ALLOCATION if non_resident => {
                if let Some((runs, data_size)) = parse_non_resident(attr, length) {
                    record.index_runs = runs;
                    record.index_data_size = data_size;
                }
            }
            ATTR_BITMAP if non_resident => {
                if let Some((runs, data_size)) = parse_non_resident(attr, length) {
                    record.bitmap_runs = runs;
                    record.bitmap_size = data_size;
                }
            }
            ATTR_BITMAP if !non_resident => {
                if let Some((offset, len)) = resident_value(attr) {
                    record.bitmap = Some(attr[offset..offset + len].to_vec());
                }
            }
            ATTR_VOLUME_NAME if !non_resident => {
                if let Some((offset, len)) = resident_value(attr) {
                    let name = utf16_string(&attr[offset..offset + len]);
                    if !name.is_empty() {
                        record.volume_name = Some(name);
                    }
                }
            }
            ATTR_ATTRIBUTE_LIST => {
                record
                    .warnings
                    .push("the record has an $ATTRIBUTE_LIST; extra extents were not followed"
                        .to_string());
            }
            _ => {}
        }
        pos += length;
    }
    if record.data_size == 0 {
        if let Some(name) = record.preferred_name() {
            record.data_size = name.size;
        }
    }

    Ok(record)
}

fn resident_value(attr: &[u8]) -> Option<(usize, usize)> {
    if attr.len() < 24 {
        return None;
    }
    let value_len = u32_at(attr, 0x10) as usize;
    let value_offset = u16_at(attr, 0x14) as usize;
    if value_offset < 24 || value_offset + value_len > attr.len() {
        return None;
    }
    Some((value_offset, value_len))
}

fn parse_file_name(value: &[u8]) -> Option<NameInfo> {
    if value.len() < 0x42 {
        return None;
    }
    let size = u64_at(value, 0x30);
    let namespace = value[0x41];
    let name_len = value[0x40] as usize;
    let end = 0x42 + name_len * 2;
    if end > value.len() {
        return None;
    }
    let name = utf16_string(&value[0x42..end]);
    if name.is_empty() {
        return None;
    }
    Some(NameInfo {
        name,
        size,
        namespace,
    })
}

fn parse_non_resident(attr: &[u8], length: usize) -> Option<(Vec<ClusterRun>, u64)> {
    if attr.len() < 0x30 {
        return None;
    }
    let mapping_offset = u16_at(attr, 0x20) as usize;
    let data_size = u64_at(attr, 0x30);
    if mapping_offset < 0x40 || mapping_offset >= length {
        return None;
    }
    let runs = decode_runs(&attr[mapping_offset..length]);
    Some((runs, data_size))
}

/// Decode an NTFS mapping-pairs runlist. Each pair is a nibble header (length
/// size, offset size), an unsigned run length and a signed delta from the
/// previous LCN. An offset size of zero is a sparse hole.
fn decode_runs(bytes: &[u8]) -> Vec<ClusterRun> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut previous = 0i64;
    while pos < bytes.len() {
        let header = bytes[pos];
        pos += 1;
        if header == 0 {
            break;
        }
        let length_size = (header & 0x0F) as usize;
        let offset_size = (header >> 4) as usize;
        if length_size == 0 || length_size > 8 || offset_size > 8 {
            break;
        }
        if pos + length_size + offset_size > bytes.len() {
            break;
        }
        let mut length = 0u64;
        for index in 0..length_size {
            length |= (bytes[pos + index] as u64) << (8 * index);
        }
        pos += length_size;
        let mut offset = 0i64;
        for index in 0..offset_size {
            offset |= (bytes[pos + index] as i64) << (8 * index);
        }
        // Sign-extend the offset.
        if offset_size > 0 && offset_size < 8 {
            let sign = 1i64 << (8 * offset_size - 1);
            if offset & sign != 0 {
                offset -= 1i64 << (8 * offset_size);
            }
        }
        pos += offset_size;
        if length == 0 {
            continue;
        }
        let start = if offset_size == 0 {
            0
        } else {
            previous = previous.wrapping_add(offset);
            previous
        };
        let start = start.max(0).min(u32::MAX as i64) as u32;
        let count = length.min(u32::MAX as u64) as u32;
        push_run(&mut runs, start, count);
    }
    runs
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

fn parse_index_entries(
    data: &[u8],
    header_offset: usize,
    out: &mut Vec<(u64, String)>,
    warnings: &mut Vec<String>,
) {
    if header_offset + 16 > data.len() {
        return;
    }
    let entries_offset = u32_at(data, header_offset) as usize;
    let length = u32_at(data, header_offset + 4) as usize;
    let mut pos = header_offset + entries_offset;
    let end = (header_offset + length).min(data.len());
    if pos < header_offset + 16 || pos > end {
        warnings.push("index header points outside its buffer".to_string());
        return;
    }
    while pos + 16 <= end {
        let file_ref = u64_at(data, pos);
        let entry_len = u16_at(data, pos + 8) as usize;
        let key_len = u16_at(data, pos + 0x0A) as usize;
        let flags = u16_at(data, pos + 0x0C);
        if entry_len < 16 || pos + entry_len > end {
            break;
        }
        if flags & 0x0002 != 0 {
            break;
        }
        let key_start = pos + 16;
        let key_end = key_start + key_len;
        if key_end <= pos + entry_len && key_end <= data.len() {
            if let Some(name) = parse_file_name(&data[key_start..key_end]) {
                out.push((file_ref, name.name));
            }
        }
        pos += entry_len;
    }
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
        .trim_end_matches('\0')
        .to_string()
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

    const SECTOR: usize = 512;
    const CLUSTER: usize = 512;
    const RECORD: usize = 1024;
    const MFT_LCN: usize = 4;
    const MFT_CLUSTERS: usize = 40;
    const TOTAL_SECTORS: usize = 4096;
    const BITMAP_LCN: usize = 48;
    const HELLO_CLUSTER: u32 = 50;
    const GONE_CLUSTER: u32 = 51;
    const FREE_CLUSTER: u32 = 52;

    fn set_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn resident_attr(kind: u32, value: &[u8]) -> Vec<u8> {
        let total = (24 + value.len() + 7) & !7;
        let mut attr = vec![0u8; total];
        set_u32(&mut attr, 0, kind);
        set_u32(&mut attr, 4, total as u32);
        set_u16(&mut attr, 0x10, value.len() as u16);
        set_u16(&mut attr, 0x14, 24);
        attr[24..24 + value.len()].copy_from_slice(value);
        attr
    }

    fn encode_unsigned(value: u64) -> Vec<u8> {
        let mut bytes = value.to_le_bytes().to_vec();
        while bytes.len() > 1 && *bytes.last().unwrap() == 0 {
            bytes.pop();
        }
        bytes
    }

    fn encode_signed(value: i64) -> Vec<u8> {
        let mut bytes = value.to_le_bytes().to_vec();
        while bytes.len() > 1 {
            let last = *bytes.last().unwrap();
            let previous = bytes[bytes.len() - 2];
            let sign_ok = (last == 0x00 && previous & 0x80 == 0)
                || (last == 0xFF && previous & 0x80 != 0);
            if !sign_ok {
                break;
            }
            bytes.pop();
        }
        bytes
    }

    fn non_resident_attr(kind: u32, runs: &[(u32, u32)], data_size: u64) -> Vec<u8> {
        let mut pairs = Vec::new();
        let mut previous = 0i64;
        let mut clusters = 0u64;
        for (start, count) in runs {
            let length = encode_unsigned(*count as u64);
            if *start == 0 {
                pairs.push(length.len() as u8);
                pairs.extend_from_slice(&length);
                clusters += *count as u64;
                continue;
            }
            let delta = *start as i64 - previous;
            let offset = encode_signed(delta);
            pairs.push(((offset.len() as u8) << 4) | length.len() as u8);
            pairs.extend_from_slice(&length);
            pairs.extend_from_slice(&offset);
            previous = *start as i64;
            clusters += *count as u64;
        }
        pairs.push(0);
        let total = (0x40 + pairs.len() + 7) & !7;
        let mut attr = vec![0u8; total];
        set_u32(&mut attr, 0, kind);
        set_u32(&mut attr, 4, total as u32);
        attr[8] = 1;
        set_u64(&mut attr, 0x10, 0);
        set_u64(&mut attr, 0x18, clusters.saturating_sub(1));
        set_u16(&mut attr, 0x20, 0x40);
        set_u64(&mut attr, 0x28, clusters * CLUSTER as u64);
        set_u64(&mut attr, 0x30, data_size);
        set_u64(&mut attr, 0x38, data_size);
        attr[0x40..0x40 + pairs.len()].copy_from_slice(&pairs);
        attr
    }

    fn file_name_value(name: &str, parent: u64, size: u64) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut value = vec![0u8; 0x42 + units.len() * 2];
        set_u64(&mut value, 0, parent);
        set_u64(&mut value, 0x28, (size.div_ceil(SECTOR as u64)) * SECTOR as u64);
        set_u64(&mut value, 0x30, size);
        value[0x40] = units.len() as u8;
        value[0x41] = 1;
        for (index, unit) in units.iter().enumerate() {
            set_u16(&mut value, 0x42 + index * 2, *unit);
        }
        value
    }

    fn index_root_value(entries: &[(u64, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (record, name) in entries {
            let key = file_name_value(name, ROOT_RECORD as u64, 0);
            let entry_len = (16 + key.len() + 7) & !7;
            let mut entry = vec![0u8; entry_len];
            set_u64(&mut entry, 0, *record | (1 << 48));
            set_u16(&mut entry, 8, entry_len as u16);
            set_u16(&mut entry, 0x0A, key.len() as u16);
            entry[16..16 + key.len()].copy_from_slice(&key);
            body.extend_from_slice(&entry);
        }
        let mut last = vec![0u8; 16];
        set_u16(&mut last, 8, 16);
        set_u16(&mut last, 0x0C, 2);
        body.extend_from_slice(&last);

        let header = 0x10usize;
        let mut value = vec![0u8; header + 16 + body.len()];
        set_u32(&mut value, 0, 0x30);
        set_u32(&mut value, 4, 1);
        set_u32(&mut value, 8, 4096);
        value[0x0C] = 8;
        set_u32(&mut value, header, 0x10);
        set_u32(&mut value, header + 4, (0x10 + body.len()) as u32);
        set_u32(&mut value, header + 8, (0x10 + body.len()) as u32);
        value[header + 0x10..].copy_from_slice(&body);
        value
    }

    fn build_record(number: u32, flags: u16, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut record = vec![0u8; RECORD];
        record[0..4].copy_from_slice(b"FILE");
        set_u16(&mut record, 4, 0x30);
        set_u16(&mut record, 6, 3);
        set_u16(&mut record, 0x12, 1);
        set_u16(&mut record, 0x14, 0x38);
        set_u16(&mut record, 0x16, flags);
        set_u32(&mut record, 0x2C, number);
        let mut pos = 0x38;
        for attr in attrs {
            record[pos..pos + attr.len()].copy_from_slice(attr);
            pos += attr.len();
        }
        set_u32(&mut record, pos, ATTR_END);
        pos += 8;
        set_u32(&mut record, 0x18, pos as u32);
        set_u32(&mut record, 0x1C, RECORD as u32);
        set_u16(&mut record, 0x28, 1);

        let usn = 0x0001u16;
        set_u16(&mut record, 0x30, usn);
        for index in 1..3usize {
            let end = index * SECTOR;
            let saved = u16_at(&record, end - 2);
            set_u16(&mut record, 0x30 + index * 2, saved);
            set_u16(&mut record, end - 2, usn);
        }
        record
    }

    fn standard_info() -> Vec<u8> {
        resident_attr(0x10, &[0u8; 48])
    }

    fn file_record(number: u32, name: &str, size: u64, cluster: u32, in_use: bool) -> Vec<u8> {
        let flags = if in_use { 0x0001 } else { 0 };
        build_record(
            number,
            flags,
            &[
                standard_info(),
                resident_attr(
                    ATTR_FILE_NAME,
                    &file_name_value(name, ROOT_RECORD as u64, size),
                ),
                non_resident_attr(ATTR_DATA, &[(cluster, 1)], size),
            ],
        )
    }

    /// Build a small NTFS image with one live file and two deleted records,
    /// one of which has already had its cluster reallocated.
    fn build_ntfs(path: &Path) -> (Vec<u8>, Vec<u8>) {
        let mut image = vec![0u8; TOTAL_SECTORS * SECTOR];
        image[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        image[3..11].copy_from_slice(NTFS_OEM);
        set_u16(&mut image, 0x0B, SECTOR as u16);
        image[0x0D] = 1;
        set_u64(&mut image, 0x28, TOTAL_SECTORS as u64);
        set_u64(&mut image, 0x30, MFT_LCN as u64);
        set_u64(&mut image, 0x38, (MFT_LCN + MFT_CLUSTERS) as u64);
        image[0x40] = 2; // two clusters per 1 KiB MFT record
        image[0x44] = 8; // 4 KiB index buffers
        set_u64(&mut image, 0x48, 0x1122_3344_5566_7788);
        set_u16(&mut image, 510, 0xAA55);

        let records = vec![
            build_record(
                0,
                0x0001,
                &[
                    standard_info(),
                    resident_attr(ATTR_FILE_NAME, &file_name_value("$MFT", 5, 0)),
                    non_resident_attr(
                        ATTR_DATA,
                        &[(MFT_LCN as u32, MFT_CLUSTERS as u32)],
                        (MFT_CLUSTERS * CLUSTER) as u64,
                    ),
                ],
            ),
            build_record(
                ROOT_RECORD,
                0x0003,
                &[
                    standard_info(),
                    resident_attr(ATTR_FILE_NAME, &file_name_value("ROOT", ROOT_RECORD as u64, 0)),
                    resident_attr(ATTR_INDEX_ROOT, &index_root_value(&[(16, "HELLO.TXT")])),
                ],
            ),
            build_record(
                BITMAP_RECORD,
                0x0001,
                &[
                    standard_info(),
                    resident_attr(ATTR_FILE_NAME, &file_name_value("$Bitmap", 5, 0)),
                    non_resident_attr(ATTR_BITMAP, &[(BITMAP_LCN as u32, 1)], SECTOR as u64),
                ],
            ),
            file_record(16, "HELLO.TXT", 100, HELLO_CLUSTER, true),
            file_record(17, "GONE.BIN", 80, GONE_CLUSTER, false),
            file_record(18, "FREE.BIN", 80, FREE_CLUSTER, false),
        ];
        for record in &records {
            let number = u32_at(record, 0x2C) as usize;
            let offset = MFT_LCN * CLUSTER + number * RECORD;
            image[offset..offset + RECORD].copy_from_slice(record);
        }

        // $Bitmap: HELLO and GONE clusters are in use; FREE is not.
        let bitmap = BITMAP_LCN * CLUSTER;
        for cluster in [HELLO_CLUSTER, GONE_CLUSTER] {
            let bit = cluster as usize;
            image[bitmap + bit / 8] |= 1 << (bit % 8);
        }

        image[HELLO_CLUSTER as usize * CLUSTER..][..100].fill(0xA1);
        image[GONE_CLUSTER as usize * CLUSTER..][..80].fill(0xB2);
        image[FREE_CLUSTER as usize * CLUSTER..][..80].fill(0xC3);
        std::fs::write(path, &image).unwrap();
        (image, records.concat())
    }

    fn options(destination: &Path) -> SalvageOptions {
        SalvageOptions {
            destination: destination.to_path_buf(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_boot_geometry_and_record_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ntfs.img");
        build_ntfs(&source);
        let target = device::inspect_target(&source).unwrap();
        assert!(probe(&target));
        let volume = NtfsVolume::open(&target).unwrap();
        assert_eq!(volume.info.cluster_size, 512);
        assert_eq!(volume.info.record_size, 1024);
        assert_eq!(volume.info.cluster_count, 4096);
        assert_eq!(volume.info.serial, 0x1122_3344_5566_7788);
        assert_eq!(volume.mft_records, 20);
    }

    #[test]
    fn decodes_runlists_with_sparse_holes_and_signed_deltas() {
        // len 2 @ +40, sparse len 5, len 1 @ +10 (relative → 50).
        let runs = decode_runs(&[0x11, 0x02, 0x28, 0x01, 0x05, 0x11, 0x01, 0x0A, 0x00]);
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].start, runs[0].count), (40, 2));
        assert_eq!((runs[1].start, runs[1].count), (0, 5));
        assert_eq!((runs[2].start, runs[2].count), (50, 1));
    }

    #[test]
    fn rejects_records_with_a_bad_fixup() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ntfs.img");
        let (mut image, _) = build_ntfs(&source);
        let offset = MFT_LCN * CLUSTER; // record 0
        set_u16(&mut image, offset + SECTOR - 2, 0xBEEF);
        std::fs::write(&source, &image).unwrap();
        let target = device::inspect_target(&source).unwrap();
        assert!(NtfsVolume::open(&target).is_err());
    }

    #[test]
    fn plans_live_files_and_previews_deleted_records() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ntfs.img");
        let image = build_ntfs(&source).0;
        let destination = dir.path().join("out");
        std::fs::create_dir(&destination).unwrap();
        let target = device::inspect_target(&source).unwrap();
        let cancel = AtomicBool::new(false);

        let mut options = options(&destination);
        options.orphan_inodes = true;
        let plan = plan(&target, &options, &cancel, |_| {}).unwrap();
        assert_eq!(plan.fat.kind, FatKind::Ntfs);
        assert_eq!(plan.fat.fs_type_hint, "NTFS");
        assert_eq!(plan.entries.len(), 3);

        let hello = plan
            .entries
            .iter()
            .find(|entry| entry.path == "HELLO.TXT")
            .unwrap();
        assert_eq!(hello.state, EntryState::Ready);
        assert_eq!(hello.size, 100);
        assert_eq!(hello.runs[0].start, HELLO_CLUSTER);

        let gone = plan
            .entries
            .iter()
            .find(|entry| entry.path == "GONE.BIN")
            .unwrap();
        assert_eq!(gone.kind, EntryKind::Deleted);
        assert_eq!(gone.state, EntryState::Overwritten);

        let free = plan
            .entries
            .iter()
            .find(|entry| entry.path == "FREE.BIN")
            .unwrap();
        assert_eq!(free.state, EntryState::Ready);

        let report = export(&target, &plan, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 180);
        assert_eq!(
            std::fs::read(destination.join("live/HELLO.TXT")).unwrap(),
            image[HELLO_CLUSTER as usize * CLUSTER..][..100]
        );
        assert_eq!(
            std::fs::read(destination.join("deleted/FREE.BIN")).unwrap(),
            image[FREE_CLUSTER as usize * CLUSTER..][..80]
        );
        assert!(!destination.join("deleted/GONE.BIN").exists());

        let verify = verify_export(&report.manifest_path).unwrap();
        assert_eq!(verify.checked, 3);
        assert_eq!(verify.ok, 2);
        assert_eq!(verify.skipped, 1);
        assert!(verify.healthy());
    }
}
