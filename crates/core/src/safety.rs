use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::{self, TargetInfo};
use crate::util;

#[derive(Debug, Error)]
pub enum SafetyError {
    #[error("raw device access requires root; run with sudo or install a privileged helper")]
    RootRequired,
    #[error("destination does not exist: {0}")]
    DestinationMissing(String),
    #[error("destination is not a directory: {0}")]
    DestinationNotDirectory(String),
    #[error("destination is not writable: {0}")]
    DestinationNotWritable(String),
    #[error("{0}")]
    SameDisk(String),
    #[error("insufficient destination space: need {required}, only {free} available")]
    InsufficientSpace { required: String, free: String },
    #[error("source is mounted at {0}; unmount it first")]
    Mounted(String),
    #[error("repair confirmation mismatch; expected exactly `{0}`")]
    BadConfirmation(String),
    #[error("repair refused: acknowledge that you have a backup")]
    BackupNotAcknowledged,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DestinationInfo {
    pub path: PathBuf,
    pub free_bytes: Option<u64>,
    pub same_disk_conflict: Option<String>,
}

pub fn require_source_access(target: &TargetInfo) -> Result<(), SafetyError> {
    if target.is_block_device() && !util::is_root() {
        return Err(SafetyError::RootRequired);
    }
    Ok(())
}

pub fn require_unmounted(target: &TargetInfo) -> Result<(), SafetyError> {
    let mounts = device::related_mounts(target);
    if let Some(entry) = mounts.first() {
        return Err(SafetyError::Mounted(entry.target.display().to_string()));
    }
    if let Some(mountpoint) = target.mountpoints.first() {
        return Err(SafetyError::Mounted(mountpoint.clone()));
    }
    Ok(())
}

pub fn require_backup_ack(acknowledged: bool) -> Result<(), SafetyError> {
    if acknowledged {
        Ok(())
    } else {
        Err(SafetyError::BackupNotAcknowledged)
    }
}

pub fn require_confirmation(target: &TargetInfo, confirmation: &str) -> Result<(), SafetyError> {
    let expected = format!("REPAIR {}", target.path.display());
    if confirmation.trim() == expected {
        Ok(())
    } else {
        Err(SafetyError::BadConfirmation(expected))
    }
}

/// Validate a recovery destination without writing any recovered payload.
pub fn inspect_destination(
    target: &TargetInfo,
    destination: &Path,
) -> Result<DestinationInfo, SafetyError> {
    let metadata = std::fs::metadata(destination).map_err(|_| {
        SafetyError::DestinationMissing(destination.display().to_string())
    })?;
    if !metadata.is_dir() {
        return Err(SafetyError::DestinationNotDirectory(
            destination.display().to_string(),
        ));
    }

    let probe = destination.join(format!(".sectorscope-write-test-{}", std::process::id()));
    match std::fs::write(&probe, b"sectorscope") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
        }
        Err(error) => {
            return Err(SafetyError::DestinationNotWritable(format!(
                "{} ({error})",
                destination.display()
            )));
        }
    }

    if target.is_image() {
        if let (Ok(source), Ok(dest)) = (
            std::fs::canonicalize(&target.path),
            std::fs::canonicalize(destination),
        ) {
            if source == dest {
                return Err(SafetyError::SameDisk(
                    "recovery destination is the source image path".to_string(),
                ));
            }
        }
    }

    let conflict = device::destination_on_source(target, destination);
    if let Some(conflict) = &conflict {
        return Err(SafetyError::SameDisk(conflict.clone()));
    }

    let free_bytes = util::free_bytes(destination).ok();
    Ok(DestinationInfo {
        path: destination.to_path_buf(),
        free_bytes,
        same_disk_conflict: conflict,
    })
}

pub fn require_space(
    required: u64,
    destination: &DestinationInfo,
) -> Result<(), SafetyError> {
    if let Some(free) = destination.free_bytes {
        if free < required {
            return Err(SafetyError::InsufficientSpace {
                required: util::human_bytes(required),
                free: util::human_bytes(free),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_is_exact() {
        let target = TargetInfo {
            path: PathBuf::from("/dev/fake"),
            name: "fake".to_string(),
            kind: device::TargetKind::Disk,
            size_bytes: 1,
            logical_sector_size: 512,
            physical_sector_size: None,
            model: None,
            vendor: None,
            serial: None,
            firmware: None,
            transport: None,
            removable: false,
            rotational: None,
            read_only: false,
            filesystem: None,
            label: None,
            uuid: None,
            mountpoints: vec![],
            parent: None,
            partition_table: None,
            partuuid: None,
            sysfs: None,
        };
        assert!(require_confirmation(&target, "REPAIR /dev/fake").is_ok());
        assert!(require_confirmation(&target, "repair /dev/fake").is_err());
    }
}
