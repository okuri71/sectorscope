use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::util::{self, MountEntry};

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("could not enumerate block devices: {0}")]
    Enumeration(String),
    #[error("target not found: {0}")]
    NotFound(String),
    #[error("this platform is not supported yet: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Disk,
    Partition,
    Optical,
    Virtual,
    Image,
}

impl TargetKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::Partition => "partition",
            Self::Optical => "optical",
            Self::Virtual => "virtual/block",
            Self::Image => "image file",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetInfo {
    pub path: PathBuf,
    pub name: String,
    pub kind: TargetKind,
    pub size_bytes: u64,
    pub logical_sector_size: u64,
    pub physical_sector_size: Option<u64>,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub transport: Option<String>,
    pub removable: bool,
    pub rotational: Option<bool>,
    pub read_only: bool,
    pub filesystem: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mountpoints: Vec<String>,
    pub parent: Option<String>,
    pub partition_table: Option<String>,
    pub partuuid: Option<String>,
    pub sysfs: Option<PathBuf>,
}

impl TargetInfo {
    pub fn is_image(&self) -> bool {
        self.kind == TargetKind::Image
    }

    pub fn is_block_device(&self) -> bool {
        !self.is_image()
    }

    pub fn display_name(&self) -> String {
        self.model
            .as_deref()
            .filter(|model| !model.is_empty())
            .map(|model| format!("{} ({model})", self.name))
            .unwrap_or_else(|| self.name.clone())
    }

    pub fn media_type(&self) -> &'static str {
        match (self.rotational, self.removable) {
            (Some(true), true) => "rotational removable",
            (Some(true), false) => "HDD",
            (Some(false), true) => "flash removable",
            (Some(false), false) => "SSD",
            (None, true) => "removable",
            (None, false) => "unknown",
        }
    }

    pub fn parent_disk_path(&self) -> PathBuf {
        resolve_disk_path(self)
    }

    /// Open the source for reading.  On Linux O_DIRECT is attempted first so
    /// the operating system page cache does not hide failing sectors.  If the
    /// kernel/filesystem rejects O_DIRECT we transparently return a buffered
    /// handle instead; the boolean indicates which mode was used.
    pub fn open_with_mode(&self, prefer_direct: bool) -> io::Result<(File, bool)> {
        if prefer_direct && !self.is_image() {
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let direct = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECT)
                    .open(&self.path);
                if let Ok(file) = direct {
                    return Ok((file, true));
                }
                // Fall through to buffered I/O.  Many USB bridges and network
                // block devices reject O_DIRECT.
            }
        }
        let file = OpenOptions::new().read(true).open(&self.path)?;
        Ok((file, false))
    }

    pub fn open(&self) -> io::Result<File> {
        Ok(self.open_with_mode(true)?.0)
    }

    /// Open the target read/write. Only the explicitly gated re-link and undo
    /// paths may use this; everything else opens read-only.
    pub fn open_rw(&self) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(&self.path)
    }
}

pub fn list_targets() -> Result<Vec<TargetInfo>, DeviceError> {
    #[cfg(target_os = "linux")]
    {
        match linux_lsblk() {
            Ok(targets) if !targets.is_empty() => Ok(targets),
            Ok(_) => Ok(linux_sysfs_all()),
            Err(error) => {
                let fallback = linux_sysfs_all();
                if fallback.is_empty() {
                    Err(error)
                } else {
                    Ok(fallback)
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(DeviceError::Unsupported(
            "device enumeration is currently implemented on Linux only".to_string(),
        ))
    }
}

/// One entry per physical device: whole disks and optical drives.  Partitions
/// are rolled up under their parent disk so a health sweep reads SMART once per
/// drive instead of once per partition.  A partition whose parent is not listed
/// (some filtered `lsblk` setups) is still included so it cannot be missed.
pub fn physical_targets() -> Result<Vec<TargetInfo>, DeviceError> {
    let all = list_targets()?;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut result = Vec::new();

    for target in &all {
        if matches!(target.kind, TargetKind::Disk | TargetKind::Optical) {
            let key = resolve_disk_path(target);
            if seen.insert(key) {
                result.push(target.clone());
            }
        }
    }
    for target in &all {
        if target.kind == TargetKind::Partition {
            let key = resolve_disk_path(target);
            if seen.insert(key) {
                result.push(target.clone());
            }
        }
    }

    Ok(result)
}

pub fn inspect_target(path: &Path) -> Result<TargetInfo, DeviceError> {
    if !path.exists() {
        return Err(DeviceError::NotFound(path.display().to_string()));
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let metadata = std::fs::metadata(&canonical)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if metadata.file_type().is_file() {
            return Ok(image_target(canonical, metadata.len()));
        }
        if metadata.file_type().is_block_device() {
            if let Ok(targets) = list_targets() {
                if let Some(found) = targets
                    .into_iter()
                    .find(|target| same_path(&target.path, &canonical))
                {
                    return Ok(found);
                }
            }
            #[cfg(target_os = "linux")]
            {
                return linux_target_from_sysfs(&canonical);
            }
        }
    }

    if metadata.is_file() {
        return Ok(image_target(canonical, metadata.len()));
    }

    Err(DeviceError::Unsupported(format!(
        "{} is neither a regular file nor a block device",
        canonical.display()
    )))
}

fn image_target(path: PathBuf, size_bytes: u64) -> TargetInfo {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());
    TargetInfo {
        path,
        name,
        kind: TargetKind::Image,
        size_bytes,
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
        mountpoints: Vec::new(),
        parent: None,
        partition_table: None,
        partuuid: None,
        sysfs: None,
    }
}

pub fn resolve_disk_path(target: &TargetInfo) -> PathBuf {
    if target.is_image() {
        return target.path.clone();
    }
    if let Some(parent) = &target.parent {
        let candidate = PathBuf::from("/dev").join(parent);
        if candidate.exists() {
            return candidate;
        }
    }
    if let Some(sysfs) = &target.sysfs {
        if let Ok(canonical) = std::fs::canonicalize(sysfs) {
            if canonical.join("partition").exists() {
                if let Some(parent_name) = canonical.parent().and_then(|p| p.file_name()) {
                    let candidate = PathBuf::from("/dev").join(parent_name);
                    if candidate.exists() {
                        return candidate;
                    }
                }
            }
        }
    }
    target.path.clone()
}

fn disk_for_device_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if let Some(name) = path.file_name() {
            let sys = Path::new("/sys/class/block").join(name);
            if let Ok(canonical) = std::fs::canonicalize(&sys) {
                if canonical.join("partition").exists() {
                    if let Some(parent) = canonical.parent().and_then(|p| p.file_name()) {
                        return PathBuf::from("/dev").join(parent);
                    }
                }
            }
        }
    }
    path.to_path_buf()
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Mount entries related to the target.  For a whole disk, mounts of child
/// partitions are included so a repair can refuse to touch a busy disk.
pub fn related_mounts(target: &TargetInfo) -> Vec<MountEntry> {
    let mut sources: Vec<PathBuf> = vec![target.path.clone()];
    if target.kind == TargetKind::Disk || target.kind == TargetKind::Optical {
        if let Ok(targets) = list_targets() {
            for child in targets {
                if child.parent.as_deref() == Some(target.name.as_str()) {
                    sources.push(child.path);
                }
            }
        }
    }

    util::mounts()
        .into_iter()
        .filter(|entry| {
            let source = PathBuf::from(&entry.source);
            sources.iter().any(|candidate| same_path(candidate, &source))
        })
        .collect()
}

pub fn mounted_read_write(target: &TargetInfo) -> bool {
    related_mounts(target)
        .iter()
        .any(|entry| entry.is_read_write())
}

/// Return a human-readable conflict when `destination` is backed by the same
/// physical disk as the recovery source.  Writing recovered data there can
/// overwrite exactly the sectors we are trying to recover.
pub fn destination_on_source(target: &TargetInfo, destination: &Path) -> Option<String> {
    if target.is_image() {
        return None;
    }
    let destination = std::fs::canonicalize(destination).unwrap_or_else(|_| destination.to_path_buf());
    let entries = util::mounts();
    let mount = util::mount_for_path(&entries, &destination)?;
    let source_path = PathBuf::from(&mount.source);
    if !source_path.starts_with("/dev") {
        return None;
    }
    let source_disk = disk_for_device_path(&source_path);
    let target_disk = resolve_disk_path(target);
    if same_path(&source_disk, &target_disk) {
        Some(format!(
            "destination {} is on {}, the same physical disk as source {}",
            destination.display(),
            mount.source,
            target.path.display()
        ))
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_lsblk() -> Result<Vec<TargetInfo>, DeviceError> {
    use std::process::Command;

    let output = Command::new("lsblk")
        .args([
            "--json",
            "--bytes",
            "--output",
            "NAME,PATH,TYPE,SIZE,RO,RM,ROTA,MODEL,SERIAL,TRAN,FSTYPE,LABEL,UUID,MOUNTPOINTS,PTTYPE,PARTUUID",
        ])
        .output()
        .map_err(|error| DeviceError::Enumeration(format!("running lsblk: {error}")))?;

    if !output.status.success() {
        return Err(DeviceError::Enumeration(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| DeviceError::Enumeration(format!("parsing lsblk JSON: {error}")))?;
    let devices = json
        .get("blockdevices")
        .and_then(Value::as_array)
        .ok_or_else(|| DeviceError::Enumeration("lsblk JSON has no blockdevices".to_string()))?;

    let mut targets = Vec::new();
    let mut disks: HashMap<String, TargetInfo> = HashMap::new();
    walk_lsblk(devices, None, &mut targets, &mut disks);
    Ok(targets)
}

#[cfg(target_os = "linux")]
fn walk_lsblk(
    devices: &[Value],
    parent_disk: Option<&str>,
    out: &mut Vec<TargetInfo>,
    disks: &mut HashMap<String, TargetInfo>,
) {
    for device in devices {
        let Some(name) = device.get("name").and_then(Value::as_str) else {
            continue;
        };
        let kind = match device.get("type").and_then(Value::as_str).unwrap_or("") {
            "disk" => TargetKind::Disk,
            "part" => TargetKind::Partition,
            "rom" => TargetKind::Optical,
            "loop" | "ram" | "zram" => {
                // Loop/ram devices are noise in a disk utility; their children
                // are still skipped recursively.
                continue;
            }
            _ => TargetKind::Virtual,
        };

        let path = device
            .get("path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/dev").join(name));
        let mut target = TargetInfo {
            path,
            name: name.to_string(),
            kind,
            size_bytes: json_u64(device.get("size")).unwrap_or(0),
            logical_sector_size: 512,
            physical_sector_size: None,
            model: json_string(device.get("model")),
            vendor: None,
            serial: json_string(device.get("serial")),
            firmware: None,
            transport: json_string(device.get("tran")),
            removable: json_bool(device.get("rm")).unwrap_or(false),
            rotational: json_bool(device.get("rota")),
            read_only: json_bool(device.get("ro")).unwrap_or(false),
            filesystem: json_string(device.get("fstype")),
            label: json_string(device.get("label")),
            uuid: json_string(device.get("uuid")),
            mountpoints: json_mountpoints(device),
            parent: parent_disk.map(str::to_string),
            partition_table: json_string(device.get("pttype")),
            partuuid: json_string(device.get("partuuid")),
            sysfs: Some(Path::new("/sys/class/block").join(name)),
        };

        if let Some(disk_name) = if kind == TargetKind::Disk {
            Some(name.to_string())
        } else {
            parent_disk.map(str::to_string)
        } {
            if let Some(disk) = disks.get(&disk_name) {
                if target.model.is_none() {
                    target.model = disk.model.clone();
                }
                if target.vendor.is_none() {
                    target.vendor = disk.vendor.clone();
                }
                if target.serial.is_none() {
                    target.serial = disk.serial.clone();
                }
                if target.firmware.is_none() {
                    target.firmware = disk.firmware.clone();
                }
                if target.transport.is_none() {
                    target.transport = disk.transport.clone();
                }
                if target.rotational.is_none() {
                    target.rotational = disk.rotational;
                }
                if kind == TargetKind::Partition {
                    target.removable = disk.removable;
                }
            }
        }

        enrich_from_sysfs(&mut target);
        if kind == TargetKind::Disk {
            disks.insert(name.to_string(), target.clone());
        }
        out.push(target);

        if let Some(children) = device.get("children").and_then(Value::as_array) {
            let disk_name = if kind == TargetKind::Disk {
                Some(name)
            } else {
                parent_disk
            };
            walk_lsblk(children, disk_name, out, disks);
        }
    }
}

#[cfg(target_os = "linux")]
fn enrich_from_sysfs(target: &mut TargetInfo) {
    let sys = Path::new("/sys/class/block").join(&target.name);
    if !sys.exists() {
        target.sysfs = None;
        return;
    }

    // Partitions do not have their own queue/device directories; geometry and
    // model data live on the parent disk.  /sys/class/block/sda1 is a symlink
    // into .../block/sda/sda1, so the parent name identifies the disk.
    let mut base = sys.clone();
    if let Ok(canonical) = std::fs::canonicalize(&sys) {
        if canonical.join("partition").exists() {
            if let Some(parent) = canonical.parent().and_then(|parent| parent.file_name()) {
                base = Path::new("/sys/class/block").join(parent);
            }
        }
    }

    if let Some(size_sectors) = util::read_u64(&sys.join("size")) {
        if target.size_bytes == 0 {
            target.size_bytes = size_sectors.saturating_mul(512);
        }
    }
    if let Some(logical) = util::read_u64(&base.join("queue/logical_block_size")) {
        if logical > 0 {
            target.logical_sector_size = logical;
        }
    }
    target.physical_sector_size = util::read_u64(&base.join("queue/physical_block_size"));
    if let Some(rotational) = util::read_u64(&base.join("queue/rotational")) {
        target.rotational = Some(rotational != 0);
    }
    if let Some(removable) = util::read_u64(&base.join("removable")) {
        target.removable = removable != 0;
    }
    if let Some(ro) = util::read_u64(&sys.join("ro")) {
        target.read_only = ro != 0;
    }
    if target.model.is_none() {
        target.model = util::read_trim(&base.join("device/model"));
    }
    if target.vendor.is_none() {
        target.vendor = util::read_trim(&base.join("device/vendor"));
    }
    if target.serial.is_none() {
        target.serial = util::read_trim(&base.join("device/serial"))
            .or_else(|| util::read_trim(&base.join("serial")));
    }
    if target.firmware.is_none() {
        target.firmware = util::read_trim(&base.join("device/rev"))
            .or_else(|| util::read_trim(&base.join("device/firmware_rev")));
    }
    target.sysfs = Some(sys);
}

#[cfg(target_os = "linux")]
fn linux_sysfs_all() -> Vec<TargetInfo> {
    let Ok(entries) = std::fs::read_dir("/sys/class/block") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            !name.starts_with("loop") && !name.starts_with("ram") && !name.starts_with("zram")
        })
        .collect();
    names.sort();

    let mut targets = Vec::new();
    let mut disks: HashMap<String, TargetInfo> = HashMap::new();
    for name in names {
        let path = PathBuf::from("/dev").join(&name);
        if let Ok(mut target) = linux_target_from_sysfs(&path) {
            if let Some(parent) = &target.parent {
                if let Some(disk) = disks.get(parent) {
                    if target.model.is_none() {
                        target.model = disk.model.clone();
                    }
                    if target.serial.is_none() {
                        target.serial = disk.serial.clone();
                    }
                    if target.transport.is_none() {
                        target.transport = disk.transport.clone();
                    }
                    if target.rotational.is_none() {
                        target.rotational = disk.rotational;
                    }
                    target.removable = disk.removable;
                }
            }
            if target.kind == TargetKind::Disk {
                disks.insert(name, target.clone());
            }
            targets.push(target);
        }
    }
    targets
}

#[cfg(target_os = "linux")]
fn linux_target_from_sysfs(path: &Path) -> Result<TargetInfo, DeviceError> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| DeviceError::NotFound(path.display().to_string()))?;
    let sys = Path::new("/sys/class/block").join(&name);
    if !sys.exists() {
        return Err(DeviceError::NotFound(path.display().to_string()));
    }
    let canonical_sys = std::fs::canonicalize(&sys).unwrap_or_else(|_| sys.clone());
    let is_partition = canonical_sys.join("partition").exists();
    let parent = if is_partition {
        canonical_sys
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|parent| parent.to_string_lossy().to_string())
    } else {
        None
    };
    let base = parent
        .as_ref()
        .map(|parent| Path::new("/sys/class/block").join(parent))
        .unwrap_or_else(|| sys.clone());

    let size_bytes = util::read_u64(&sys.join("size"))
        .unwrap_or(0)
        .saturating_mul(512);
    let logical_sector_size = util::read_u64(&base.join("queue/logical_block_size"))
        .filter(|value| *value > 0)
        .unwrap_or(512);
    let kind = if is_partition {
        TargetKind::Partition
    } else if sys.join("device").exists() {
        TargetKind::Disk
    } else {
        TargetKind::Virtual
    };

    let mountpoints = util::mounts()
        .into_iter()
        .filter(|entry| same_path(Path::new(&entry.source), path))
        .map(|entry| entry.target.display().to_string())
        .collect();

    Ok(TargetInfo {
        path: path.to_path_buf(),
        name,
        kind,
        size_bytes,
        logical_sector_size,
        physical_sector_size: util::read_u64(&base.join("queue/physical_block_size")),
        model: util::read_trim(&base.join("device/model")),
        vendor: util::read_trim(&base.join("device/vendor")),
        serial: util::read_trim(&base.join("device/serial"))
            .or_else(|| util::read_trim(&base.join("serial"))),
        firmware: util::read_trim(&base.join("device/rev"))
            .or_else(|| util::read_trim(&base.join("device/firmware_rev"))),
        transport: None,
        removable: util::read_u64(&base.join("removable")).unwrap_or(0) != 0,
        rotational: util::read_u64(&base.join("queue/rotational")).map(|value| value != 0),
        read_only: util::read_u64(&sys.join("ro")).unwrap_or(0) != 0,
        filesystem: None,
        label: None,
        uuid: None,
        mountpoints,
        parent,
        partition_table: None,
        partuuid: None,
        sysfs: Some(sys),
    })
}

fn json_string(value: Option<&Value>) -> Option<String> {
    util::trim_opt(value.and_then(Value::as_str).map(str::to_string))
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn json_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(value) => Some(*value),
        Value::Number(number) => number.as_u64().map(|value| value != 0),
        Value::String(text) => match text.as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn json_mountpoints(device: &Value) -> Vec<String> {
    let mut result = Vec::new();
    if let Some(items) = device.get("mountpoints").and_then(Value::as_array) {
        for item in items {
            if let Some(path) = item.as_str() {
                if !path.is_empty() {
                    result.push(path.to_string());
                }
            }
        }
    }
    if result.is_empty() {
        if let Some(path) = device.get("mountpoint").and_then(Value::as_str) {
            if !path.is_empty() {
                result.push(path.to_string());
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_stable() {
        assert_eq!(TargetKind::Disk.label(), "disk");
        assert_eq!(TargetKind::Image.label(), "image file");
    }
}
