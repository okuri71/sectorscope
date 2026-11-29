//! Filesystem-agnostic salvage dispatch.
//!
//! The export, verification and space-preflight pipeline is shared; only the
//! planner differs per filesystem. This module picks the right reader from the
//! on-disk signature and normalises their errors so the CLI and GUI can treat
//! "not a filesystem we can read" uniformly.
//!
//! The source is always opened read-only. Nothing here writes to it.

use std::sync::atomic::AtomicBool;

use thiserror::Error;

use crate::device::TargetInfo;
use crate::ext4;
use crate::fat::{self, SalvageOptions, SalvagePlan, SalvageSnapshot};
use crate::hfs;
use crate::ntfs;

pub use crate::fat::{export, verify_export};

#[derive(Debug, Error)]
pub enum SalvageError {
    #[error(transparent)]
    Fat(#[from] fat::FatError),
    #[error(transparent)]
    Ext4(#[from] ext4::Ext4Error),
    #[error(transparent)]
    Ntfs(#[from] ntfs::NtfsError),
    #[error(transparent)]
    Hfs(#[from] hfs::HfsError),
}

impl SalvageError {
    /// The reason the signature did not match a supported filesystem, if that
    /// is what went wrong. Callers use this to offer the "image it first"
    /// advice instead of a generic failure.
    pub fn unsupported(&self) -> Option<&str> {
        match self {
            Self::Fat(fat::FatError::NotFat(message)) => Some(message),
            Self::Ext4(ext4::Ext4Error::NotExt4(message)) => Some(message),
            Self::Ntfs(ntfs::NtfsError::NotNtfs(message)) => Some(message),
            Self::Hfs(hfs::HfsError::NotHfs(message)) => Some(message),
            _ => None,
        }
    }
}

/// Build a salvage plan for whichever filesystem the boot region contains.
pub fn plan<F>(
    target: &TargetInfo,
    options: &SalvageOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SalvagePlan, SalvageError>
where
    F: FnMut(&SalvageSnapshot),
{
    if ntfs::probe(target) {
        Ok(ntfs::plan(target, options, cancel, &mut on_progress)?)
    } else if ext4::probe(target) {
        Ok(ext4::plan(target, options, cancel, &mut on_progress)?)
    } else if hfs::probe(target) {
        Ok(hfs::plan(target, options, cancel, &mut on_progress)?)
    } else {
        Ok(fat::plan(target, options, cancel, on_progress)?)
    }
}
