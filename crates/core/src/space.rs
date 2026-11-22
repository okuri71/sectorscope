//! Destination space planning.
//!
//! Recovery must never discover "no space" halfway through a 40 GB export.
//! This module produces an explicit, line-item estimate that the GUI and CLI
//! show *before* a single byte is written, and refuses the operation when the
//! answer is "it does not fit".
//!
//! The estimate is deliberately pessimistic: every file is rounded up to the
//! destination allocation unit, metadata and manifests are counted, and a 5%
//! margin covers filesystem bookkeeping.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

/// Five percent of the payload, as a reserve.
pub const MARGIN_DIVISOR: u64 = 20;

/// Fixed manifest/report reservation.
pub const MANIFEST_BASE: u64 = 1024 * 1024;

/// Per-node allowance in the manifest and human-readable tree.
pub const MANIFEST_PER_NODE: u64 = 512;

/// FAT32's per-file ceiling.
pub const FAT32_MAX_FILE: u64 = 4 * 1024 * 1024 * 1024 - 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceLine {
    pub label: String,
    pub bytes: u64,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceEstimate {
    pub destination: PathBuf,
    pub required: u64,
    pub available: Option<u64>,
    pub shortfall: u64,
    pub sufficient: bool,
    pub block_size: u64,
    pub breakdown: Vec<SpaceLine>,
    pub blockers: Vec<String>,
    pub notes: Vec<String>,
}

impl SpaceEstimate {
    pub fn percent_available(&self) -> f32 {
        match self.available {
            Some(available) if self.required > 0 => {
                (available as f64 / self.required as f64).clamp(0.0, 1.0) as f32
            }
            _ => 0.0,
        }
    }
}

/// Plan an export into `destination`.
///
/// * `payload_sizes` are the sizes of the files that would be written.
/// * `nodes` is the number of manifest entries (including directories).
/// * `metadata_bytes` is the exact size of the metadata snapshot.
pub fn estimate(
    payload_sizes: &[u64],
    nodes: usize,
    metadata_bytes: u64,
    destination: &Path,
) -> SpaceEstimate {
    let (block_size, available) = destination_space(destination);
    let blockers = destination_blockers(payload_sizes, destination);
    estimate_with(
        payload_sizes,
        nodes,
        metadata_bytes,
        block_size,
        available,
        blockers,
        destination,
    )
}

/// Pure part of the estimate, separated so it can be tested without touching a
/// real filesystem.
#[allow(clippy::too_many_arguments)]
fn estimate_with(
    payload_sizes: &[u64],
    nodes: usize,
    metadata_bytes: u64,
    block_size: u64,
    available: Option<u64>,
    blockers: Vec<String>,
    destination: &Path,
) -> SpaceEstimate {
    let block_size = block_size.max(512);
    let payload: u64 = payload_sizes
        .iter()
        .map(|size| round_up(*size, block_size))
        .sum();

    let file_count = payload_sizes.len() as u64;
    let manifest = MANIFEST_BASE.saturating_add((nodes as u64).saturating_mul(MANIFEST_PER_NODE));
    let margin = (payload / MARGIN_DIVISOR).max(MANIFEST_BASE);
    let required = payload
        .saturating_add(manifest)
        .saturating_add(metadata_bytes)
        .saturating_add(margin);

    let mut breakdown = vec![
        SpaceLine {
            label: "payload".to_string(),
            bytes: payload,
            detail: Some(format!(
                "{file_count} file(s), rounded to {block_size}-byte units"
            )),
        },
        SpaceLine {
            label: "manifest and reports".to_string(),
            bytes: manifest,
            detail: Some(format!("{nodes} node(s)")),
        },
        SpaceLine {
            label: "metadata snapshot".to_string(),
            bytes: metadata_bytes,
            detail: None,
        },
        SpaceLine {
            label: "safety margin (5%)".to_string(),
            bytes: margin,
            detail: None,
        },
    ];
    if file_count == 0 {
        breakdown[0].detail = Some("no payload selected".to_string());
    }

    let shortfall = match available {
        Some(available) => required.saturating_sub(available),
        None => 0,
    };

    let mut notes = Vec::new();
    if available.is_none() {
        notes.push(
            "Free space could not be queried; the destination may still be too small.".to_string(),
        );
    }
    if let Some(available) = available {
        if shortfall == 0 {
            notes.push(format!(
                "{} would remain free afterwards.",
                util::human_bytes(available.saturating_sub(required))
            ));
        }
    }

    let sufficient = shortfall == 0
        && blockers.is_empty()
        && available.map(|available| available >= required).unwrap_or(false);

    SpaceEstimate {
        destination: destination.to_path_buf(),
        required,
        available,
        shortfall,
        sufficient,
        block_size,
        breakdown,
        blockers,
        notes,
    }
}

/// Query the nearest existing ancestor, because the export directory may not
/// exist yet and preflight must not create it.
fn destination_space(destination: &Path) -> (u64, Option<u64>) {
    let probe = nearest_existing(destination).unwrap_or_else(|| PathBuf::from("."));
    match util::fs_space(&probe) {
        Ok((free, block)) => (block, Some(free)),
        Err(_) => (4096, None),
    }
}

pub fn nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut current = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    loop {
        if current.exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
        if current.as_os_str().is_empty() {
            current.push(".");
        }
    }
}

fn round_up(value: u64, block: u64) -> u64 {
    if value == 0 {
        return 0;
    }
    value.div_ceil(block).saturating_mul(block)
}

/// Hard limits that no amount of free space can fix.
fn destination_blockers(payload_sizes: &[u64], destination: &Path) -> Vec<String> {
    let probe = nearest_existing(destination).unwrap_or_else(|| PathBuf::from("."));
    let entries = util::mounts();
    let Some(mount) = util::mount_for_path(&entries, &probe) else {
        return Vec::new();
    };
    let fstype = mount.fstype.to_ascii_lowercase();
    let is_fat = fstype.starts_with("vfat") || fstype == "fat" || fstype == "msdos";
    if !is_fat {
        return Vec::new();
    }
    let oversized = payload_sizes
        .iter()
        .filter(|size| **size > FAT32_MAX_FILE)
        .count();
    if oversized == 0 {
        Vec::new()
    } else {
        vec![format!(
            "{oversized} file(s) exceed the 4 GiB per-file limit of {} on {}",
            mount.fstype,
            mount.target.display()
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(sizes: &[u64], available: Option<u64>, blockers: Vec<String>) -> SpaceEstimate {
        estimate_with(
            sizes,
            10,
            2 * 1024 * 1024,
            4096,
            available,
            blockers,
            Path::new("/tmp/export"),
        )
    }

    #[test]
    fn files_are_rounded_to_destination_blocks() {
        let estimate = base(&[1, 4096, 5000], Some(u64::MAX / 2), Vec::new());
        assert_eq!(estimate.breakdown[0].bytes, 4096 + 4096 + 8192);
        assert_eq!(estimate.block_size, 4096);
    }

    #[test]
    fn breakdown_sums_to_required() {
        let estimate = base(&[10_000_000], Some(1_000_000_000), Vec::new());
        let sum: u64 = estimate.breakdown.iter().map(|line| line.bytes).sum();
        assert_eq!(sum, estimate.required);
        assert!(estimate.sufficient);
    }

    #[test]
    fn shortfall_is_reported_and_blocks_export() {
        let estimate = base(&[10_000_000], Some(1024 * 1024), Vec::new());
        assert!(!estimate.sufficient);
        assert!(estimate.shortfall > 0);
        assert_eq!(
            estimate.shortfall,
            estimate.required - estimate.available.unwrap()
        );
    }

    #[test]
    fn unknown_free_space_is_not_assumed_safe() {
        let estimate = base(&[4096], None, Vec::new());
        assert!(!estimate.sufficient);
        assert!(estimate.notes.iter().any(|note| note.contains("could not")));
    }

    #[test]
    fn filesystem_blockers_block_export_even_with_space() {
        let estimate = base(
            &[4096],
            Some(u64::MAX / 2),
            vec!["a file exceeds 4 GiB".to_string()],
        );
        assert!(!estimate.sufficient);
        assert_eq!(estimate.shortfall, 0);
    }

    #[test]
    fn nearest_existing_walks_up() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c");
        assert_eq!(nearest_existing(&nested).unwrap(), dir.path());
    }

    #[test]
    fn real_destination_reports_available_space() {
        let dir = tempfile::tempdir().unwrap();
        let estimate = estimate(&[1024], 1, 512, dir.path());
        assert!(estimate.available.unwrap() > 0);
        assert!(estimate.sufficient);
    }
}
