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
        // SD/eMMC hosts report rotational=0 and often removable=0; without
        // this check they look like SSDs in the target list.
        if let Some(transport) = self.transport.as_deref() {
            if matches!(
                transport.to_ascii_lowercase().as_str(),
                "mmc" | "sd" | "sdio" | "emmc"
            ) {
                return "flash";
            }
        }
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
    #[cfg(target_os = "windows")]
    {
        windows_targets()
    }
    #[cfg(target_os = "macos")]
    {
        macos_targets()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err(DeviceError::Unsupported(
            "device enumeration is not implemented for this platform".to_string(),
        ))
    }
}

/// Parse `Get-CimInstance Win32_DiskDrive | ConvertTo-Json` output into whole
/// disks. Kept outside a `cfg` so the mapping is testable on any build host;
/// the command itself only runs on Windows.
pub fn parse_windows_drives(json: &[u8]) -> Result<Vec<TargetInfo>, DeviceError> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|error| DeviceError::Enumeration(format!("parsing disk-drive JSON: {error}")))?;
    let items: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![&value],
        _ => Vec::new(),
    };
    let mut targets = Vec::new();
    for item in items {
        let Some(index) = json_u64(item.get("Index")) else {
            continue;
        };
        let name = format!("PhysicalDrive{index}");
        let media = json_string(item.get("MediaType")).unwrap_or_default();
        targets.push(TargetInfo {
            path: PathBuf::from(format!(r"\\.\{name}")),
            name,
            kind: TargetKind::Disk,
            size_bytes: json_u64(item.get("Size")).unwrap_or(0),
            logical_sector_size: 512,
            physical_sector_size: None,
            model: json_string(item.get("Model")),
            vendor: None,
            serial: json_string(item.get("SerialNumber")),
            firmware: None,
            transport: json_string(item.get("InterfaceType")),
            removable: media.to_lowercase().contains("removable"),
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
        });
    }
    Ok(targets)
}

/// Parse `Get-Partition`/`Get-Volume` JSON into lettered partitions. A
/// partition without a drive letter has no generically openable Windows path
/// yet, so it is left out of the scaffold rather than given a wrong path.
pub fn parse_windows_partitions(json: &[u8]) -> Result<Vec<TargetInfo>, DeviceError> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|error| DeviceError::Enumeration(format!("parsing partition JSON: {error}")))?;
    let items: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![&value],
        _ => Vec::new(),
    };
    let mut targets = Vec::new();
    for item in items {
        let Some(disk) = json_u64(item.get("DiskNumber")) else {
            continue;
        };
        let Some(letter) = json_string(item.get("DriveLetter")) else {
            continue;
        };
        let letter = letter.trim_end_matches(':').to_string();
        targets.push(TargetInfo {
            path: PathBuf::from(format!(r"\\.\{letter}:")),
            name: format!("{letter}:"),
            kind: TargetKind::Partition,
            size_bytes: json_u64(item.get("Size")).unwrap_or(0),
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
            filesystem: json_string(item.get("FileSystem")),
            label: json_string(item.get("Label")),
            uuid: None,
            mountpoints: vec![format!("{letter}:\\")],
            parent: Some(format!("PhysicalDrive{disk}")),
            partition_table: None,
            partuuid: None,
            sysfs: None,
        });
    }
    Ok(targets)
}

/// Partition identifiers (`disk2s1`) from `diskutil list` plain text.
pub fn parse_diskutil_partitions(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let identifier = line.split_whitespace().last()?;
            is_partition_identifier(identifier).then(|| identifier.to_string())
        })
        .collect()
}

/// Physical whole-disk identifiers from `diskutil list` plain text.
pub fn parse_diskutil_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("/dev/disk") || !line.contains("physical)") {
                return None;
            }
            line.split_whitespace()
                .next()?
                .strip_prefix("/dev/")
                .filter(|name| name.starts_with("disk"))
                .map(str::to_string)
        })
        .collect()
}

/// Scalar `<key>`/value pairs from an XML plist. This deliberately avoids a
/// plist dependency: `diskutil info -plist` only uses string, integer and
/// boolean scalars at the top level.
fn plist_scalars(xml: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let mut rest = xml;
    while let Some(key_start) = rest.find("<key>") {
        let after_key = &rest[key_start + "<key>".len()..];
        let Some(key_end) = after_key.find("</key>") else {
            break;
        };
        let key = after_key[..key_end].to_string();
        let after = after_key[key_end + "</key>".len()..].trim_start();
        if let Some(text) = after.strip_prefix("<string>") {
            if let Some(end) = text.find("</string>") {
                values.insert(key, text[..end].to_string());
                rest = &text[end + "</string>".len()..];
                continue;
            }
        } else if let Some(text) = after.strip_prefix("<integer>") {
            if let Some(end) = text.find("</integer>") {
                values.insert(key, text[..end].to_string());
                rest = &text[end + "</integer>".len()..];
                continue;
            }
        } else if after.starts_with("<true/>") {
            values.insert(key, "true".to_string());
            rest = &after["<true/>".len()..];
            continue;
        } else if after.starts_with("<false/>") {
            values.insert(key, "false".to_string());
            rest = &after["<false/>".len()..];
            continue;
        }
        rest = after;
    }
    values
}

/// `disk2s1` is a partition of `disk2`; whole disks end after the digits.
fn is_partition_identifier(identifier: &str) -> bool {
    let rest = identifier.trim_start_matches("disk");
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    digits > 0 && rest[digits..].starts_with('s')
}

/// `disk2s3` -> `disk2`; `disk2` stays `disk2`.
fn whole_disk_identifier(identifier: &str) -> Option<&str> {
    let rest = identifier.strip_prefix("disk")?;
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    Some(&identifier[.."disk".len() + digits])
}

/// Parse `diskutil info -plist` for a whole disk or a partition. Mount state,
/// volume name and filesystem come from the same plist when present.
pub fn parse_diskutil_info(xml: &str) -> Option<TargetInfo> {
    let values = plist_scalars(xml);
    let identifier = values.get("DeviceIdentifier")?;
    if !identifier.starts_with("disk")
        || whole_disk_identifier(identifier).is_none()
    {
        return None;
    }
    if values
        .get("VirtualOrPhysical")
        .map(|value| value.eq_ignore_ascii_case("Virtual"))
        .unwrap_or(false)
    {
        return None;
    }
    let is_partition = is_partition_identifier(identifier);
    let size_bytes = values
        .get("TotalSize")
        .or_else(|| values.get("Size"))
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let block_size = values
        .get("DeviceBlockSize")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(512);
    let flag = |name: &str| values.get(name).map(|value| value == "true");
    let mountpoints: Vec<String> = values
        .get("MountPoint")
        .filter(|path| !path.is_empty() && path.as_str() != "Not mounted")
        .cloned()
        .into_iter()
        .collect();
    Some(TargetInfo {
        path: PathBuf::from(format!("/dev/r{identifier}")),
        name: identifier.clone(),
        kind: if is_partition {
            TargetKind::Partition
        } else {
            TargetKind::Disk
        },
        size_bytes,
        logical_sector_size: block_size,
        physical_sector_size: None,
        model: values
            .get("MediaName")
            .or_else(|| values.get("DeviceMediaName"))
            .cloned(),
        vendor: None,
        serial: None,
        firmware: None,
        transport: values.get("BusProtocol").cloned(),
        removable: flag("RemovableMedia").unwrap_or(false) || flag("Ejectable").unwrap_or(false),
        rotational: flag("SolidState").map(|solid| !solid),
        read_only: flag("MediaReadOnly").unwrap_or(false)
            || flag("VolumeReadOnly").unwrap_or(false),
        filesystem: values
            .get("FilesystemType")
            .or_else(|| values.get("FilesystemUserVisibleName"))
            .cloned(),
        label: values.get("VolumeName").cloned(),
        uuid: values.get("VolumeUUID").cloned(),
        mountpoints,
        parent: values.get("ParentWholeDisk").cloned().or_else(|| {
            is_partition.then(|| whole_disk_identifier(identifier).map(str::to_string))?
        }),
        partition_table: None,
        partuuid: None,
        sysfs: None,
    })
}

/// Copy whole-disk identity down to its partitions, matching the Linux path.
/// Only the Windows/macOS enumeration calls it; the tests call it on Linux.
#[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
fn with_inherited_disks(
    mut disks: Vec<TargetInfo>,
    mut partitions: Vec<TargetInfo>,
) -> Vec<TargetInfo> {
    for partition in &mut partitions {
        let Some(parent) = partition
            .parent
            .as_deref()
            .and_then(|name| disks.iter().find(|disk| disk.name == name))
        else {
            continue;
        };
        if partition.model.is_none() {
            partition.model = parent.model.clone();
        }
        if partition.vendor.is_none() {
            partition.vendor = parent.vendor.clone();
        }
        if partition.serial.is_none() {
            partition.serial = parent.serial.clone();
        }
        if partition.firmware.is_none() {
            partition.firmware = parent.firmware.clone();
        }
        if partition.transport.is_none() {
            partition.transport = parent.transport.clone();
        }
        if partition.rotational.is_none() {
            partition.rotational = parent.rotational;
        }
        partition.removable = parent.removable;
    }
    disks.extend(partitions);
    disks
}

#[cfg(target_os = "windows")]
fn windows_targets() -> Result<Vec<TargetInfo>, DeviceError> {
    Ok(with_inherited_disks(
        windows_disks()?,
        windows_partitions()?,
    ))
}

#[cfg(target_os = "windows")]
fn windows_disks() -> Result<Vec<TargetInfo>, DeviceError> {
    use std::process::Command;

    let script = "Get-CimInstance Win32_DiskDrive | Select-Object Index,Model,SerialNumber,Size,InterfaceType,MediaType,DeviceID | ConvertTo-Json -Compress";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|error| DeviceError::Enumeration(format!("running PowerShell: {error}")))?;
    if !output.status.success() {
        return Err(DeviceError::Enumeration(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    parse_windows_drives(&output.stdout)
}

#[cfg(target_os = "windows")]
fn windows_partitions() -> Result<Vec<TargetInfo>, DeviceError> {
    use std::process::Command;

    let script = r#"$vols = @{}; Get-Volume | Where-Object { $_.DriveLetter } | ForEach-Object { $vols[[string]$_.DriveLetter] = $_ }; Get-Partition | Sort-Object DiskNumber,PartitionNumber | Select-Object DiskNumber,PartitionNumber,DriveLetter,Size,Offset,Type,@{n='FileSystem';e={$vols[[string]$_.DriveLetter].FileSystem}},@{n='Label';e={$vols[[string]$_.DriveLetter].FileSystemLabel}} | ConvertTo-Json -Compress"#;
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|error| DeviceError::Enumeration(format!("running PowerShell: {error}")))?;
    if !output.status.success() {
        return Err(DeviceError::Enumeration(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    parse_windows_partitions(&output.stdout)
}

#[cfg(target_os = "macos")]
fn macos_targets() -> Result<Vec<TargetInfo>, DeviceError> {
    use std::process::Command;

    let listed = Command::new("diskutil")
        .arg("list")
        .output()
        .map_err(|error| DeviceError::Enumeration(format!("running diskutil: {error}")))?;
    if !listed.status.success() {
        return Err(DeviceError::Enumeration(
            String::from_utf8_lossy(&listed.stderr).trim().to_string(),
        ));
    }

    let text = String::from_utf8_lossy(&listed.stdout);
    let mut disks = Vec::new();
    for identifier in parse_diskutil_list(&text) {
        if let Some(target) = diskutil_info(&identifier) {
            disks.push(target);
        }
    }
    let mut partitions = Vec::new();
    for identifier in parse_diskutil_partitions(&text) {
        if let Some(target) = diskutil_info(&identifier) {
            partitions.push(target);
        }
    }
    Ok(with_inherited_disks(disks, partitions))
}

#[cfg(target_os = "macos")]
fn diskutil_info(identifier: &str) -> Option<TargetInfo> {
    use std::process::Command;

    let device = format!("/dev/{identifier}");
    let output = Command::new("diskutil")
        .args(["info", "-plist", &device])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_diskutil_info(&String::from_utf8_lossy(&output.stdout))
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
    #[cfg(target_os = "windows")]
    {
        // `\\.\PhysicalDriveN` is not a filesystem path, so `exists()` cannot
        // see it. Resolve it against the enumeration instead.
        let text = path.to_string_lossy();
        if text.starts_with(r"\\.\") {
            if let Ok(targets) = list_targets() {
                if let Some(found) = targets
                    .into_iter()
                    .find(|target| target.path.to_string_lossy().eq_ignore_ascii_case(&text))
                {
                    return Ok(found);
                }
            }
            return Err(DeviceError::NotFound(path.display().to_string()));
        }
    }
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
            #[cfg(target_os = "macos")]
            {
                // diskutil enumerates `/dev/rdiskN`; accept `/dev/diskN` too.
                let wanted = canonical
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .trim_start_matches('r')
                    .to_string();
                if let Ok(targets) = list_targets() {
                    if let Some(found) = targets
                        .into_iter()
                        .find(|target| target.name.trim_start_matches('r') == wanted.as_str())
                    {
                        return Ok(found);
                    }
                }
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
    #[cfg(target_os = "windows")]
    {
        if let Some(parent) = &target.parent {
            return PathBuf::from(format!(r"\\.\{parent}"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(parent) = &target.parent {
            return PathBuf::from(format!("/dev/r{parent}"));
        }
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

/// Windows/macOS have no `/proc`; the enumeration itself reports the mount
/// points, and an attached volume is treated as read/write (the conservative
/// choice for repair gates).
fn fallback_mount_entries(
    target: &TargetInfo,
    children: &[(PathBuf, Vec<String>)],
) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for mount in &target.mountpoints {
        entries.push(MountEntry {
            source: target.path.display().to_string(),
            target: PathBuf::from(mount),
            fstype: target.filesystem.clone().unwrap_or_default(),
            options: "rw".to_string(),
        });
    }
    for (path, mounts) in children {
        for mount in mounts {
            entries.push(MountEntry {
                source: path.display().to_string(),
                target: PathBuf::from(mount),
                fstype: String::new(),
                options: "rw".to_string(),
            });
        }
    }
    entries
}

/// Mount entries related to the target.  For a whole disk, mounts of child
/// partitions are included so a repair can refuse to touch a busy disk.
pub fn related_mounts(target: &TargetInfo) -> Vec<MountEntry> {
    let mut sources: Vec<PathBuf> = vec![target.path.clone()];
    let mut children: Vec<(PathBuf, Vec<String>)> = Vec::new();
    if target.kind == TargetKind::Disk || target.kind == TargetKind::Optical {
        if let Ok(targets) = list_targets() {
            for child in targets {
                if child.parent.as_deref() == Some(target.name.as_str()) {
                    sources.push(child.path.clone());
                    children.push((child.path, child.mountpoints));
                }
            }
        }
    }

    let entries = util::mounts();
    if entries.is_empty() {
        return fallback_mount_entries(target, &children);
    }
    entries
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

    #[test]
    fn parses_windows_diskdrive_json() {
        let json = br#"[
          {"Index":0,"Model":"Samsung SSD","SerialNumber":"S1","Size":500107862016,"InterfaceType":"SCSI","MediaType":"Fixed hard disk media","DeviceID":"\\\\.\\PHYSICALDRIVE0"},
          {"Index":1,"Model":"Ultra USB","SerialNumber":"","Size":"16008609792","InterfaceType":"USB","MediaType":"Removable Media","DeviceID":"\\\\.\\PHYSICALDRIVE1"}
        ]"#;
        let targets = parse_windows_drives(json).expect("parsed");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[1].name, "PhysicalDrive1");
        assert_eq!(targets[1].path, PathBuf::from(r"\\.\PhysicalDrive1"));
        assert_eq!(targets[1].transport.as_deref(), Some("USB"));
        assert!(targets[1].removable);
        assert_eq!(targets[1].size_bytes, 16_008_609_792);
        assert!(targets[1].serial.is_none());
    }

    #[test]
    fn parses_diskutil_list_and_info() {
        let list = "\
/dev/disk0 (internal, physical):\n\
   #:                       TYPE NAME                    SIZE       IDENTIFIER\n\
   0:      GUID_partition_scheme                        *500.3 GB   disk0\n\
/dev/disk2 (external, physical):\n\
   0:     FDisk_partition_scheme                        *15.9 GB    disk2\n\
   1:                 DOS_FAT_32 CARD                    7.8 GB     disk2s1\n\
   2:                  Linux Swap                    8.1 GB     disk2s2\n\
/dev/disk4 (disk image):\n";
        assert_eq!(parse_diskutil_list(list), vec!["disk0", "disk2"]);
        assert_eq!(
            parse_diskutil_partitions(list),
            vec!["disk2s1", "disk2s2"]
        );
        assert!(!is_partition_identifier("disk2"));
        assert!(is_partition_identifier("disk2s1"));
        assert_eq!(whole_disk_identifier("disk2s3"), Some("disk2"));
        assert_eq!(whole_disk_identifier("disk10"), Some("disk10"));

        let info = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>DeviceIdentifier</key><string>disk2</string>
  <key>MediaName</key><string>Generic USB SD Reader</string>
  <key>TotalSize</key><integer>16008609792</integer>
  <key>DeviceBlockSize</key><integer>512</integer>
  <key>RemovableMedia</key><true/>
  <key>Ejectable</key><true/>
  <key>SolidState</key><false/>
  <key>BusProtocol</key><string>USB</string>
  <key>VirtualOrPhysical</key><string>Physical</string>
  <key>WholeMedia</key><true/>
</dict></plist>"#;
        let target = parse_diskutil_info(info).expect("target");
        assert_eq!(target.name, "disk2");
        assert_eq!(target.path, PathBuf::from("/dev/rdisk2"));
        assert_eq!(target.model.as_deref(), Some("Generic USB SD Reader"));
        assert_eq!(target.transport.as_deref(), Some("USB"));
        assert_eq!(target.logical_sector_size, 512);
        assert_eq!(target.rotational, Some(true));
        assert!(target.removable);

        let partition = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>DeviceIdentifier</key><string>disk2s1</string>
  <key>ParentWholeDisk</key><string>disk2</string>
  <key>VolumeName</key><string>CARD</string>
  <key>FilesystemType</key><string>msdos</string>
  <key>MountPoint</key><string>/Volumes/CARD</string>
  <key>TotalSize</key><integer>15900000000</integer>
  <key>DeviceBlockSize</key><integer>512</integer>
  <key>RemovableMedia</key><true/>
  <key>VirtualOrPhysical</key><string>Physical</string>
</dict></plist>"#;
        let target = parse_diskutil_info(partition).expect("partition");
        assert_eq!(target.kind, TargetKind::Partition);
        assert_eq!(target.name, "disk2s1");
        assert_eq!(target.path, PathBuf::from("/dev/rdisk2s1"));
        assert_eq!(target.parent.as_deref(), Some("disk2"));
        assert_eq!(target.filesystem.as_deref(), Some("msdos"));
        assert_eq!(target.label.as_deref(), Some("CARD"));
        assert_eq!(target.mountpoints, vec!["/Volumes/CARD"]);
    }

    #[test]
    fn parses_windows_partition_json_and_skips_letterless_entries() {
        let json = br#"[
          {"DiskNumber":0,"PartitionNumber":1,"DriveLetter":"C","Size":499000000000,"Offset":1048576,"Type":"GPT:Basic Data","FileSystem":"NTFS","Label":"System"},
          {"DiskNumber":0,"PartitionNumber":2,"DriveLetter":null,"Size":104857600,"Offset":500000000000,"Type":"GPT:EFI","FileSystem":null,"Label":null}
        ]"#;
        let targets = parse_windows_partitions(json).expect("parsed");
        assert_eq!(targets.len(), 1);
        let partition = &targets[0];
        assert_eq!(partition.name, "C:");
        assert_eq!(partition.path, PathBuf::from(r"\\.\C:"));
        assert_eq!(partition.kind, TargetKind::Partition);
        assert_eq!(partition.parent.as_deref(), Some("PhysicalDrive0"));
        assert_eq!(partition.filesystem.as_deref(), Some("NTFS"));
        assert_eq!(partition.label.as_deref(), Some("System"));
        assert_eq!(partition.mountpoints, vec!["C:\\"]);
    }

    #[test]
    fn mmc_transport_is_flash_not_ssd() {
        let mut target = image_target(PathBuf::from("card.img"), 1024);
        target.kind = TargetKind::Disk;
        target.transport = Some("mmc".to_string());
        target.rotational = Some(false);
        target.removable = false;
        assert_eq!(target.media_type(), "flash");
    }

    #[test]
    fn partitions_inherit_parent_disk_identity() {
        let disks = parse_windows_drives(
            br#"[{"Index":1,"Model":"Ultra USB","SerialNumber":"S9","Size":16000000000,"InterfaceType":"USB","MediaType":"Removable Media"}]"#,
        )
        .unwrap();
        let partitions = parse_windows_partitions(
            br#"[{"DiskNumber":1,"PartitionNumber":1,"DriveLetter":"E","Size":15900000000,"FileSystem":"exFAT","Label":"CARD"}]"#,
        )
        .unwrap();
        let merged = with_inherited_disks(disks, partitions);
        assert_eq!(merged.len(), 2);
        let partition = merged
            .iter()
            .find(|target| target.kind == TargetKind::Partition)
            .expect("partition");
        assert_eq!(partition.transport.as_deref(), Some("USB"));
        assert_eq!(partition.model.as_deref(), Some("Ultra USB"));
        assert_eq!(partition.serial.as_deref(), Some("S9"));
        assert!(partition.removable);
    }

    #[test]
    fn platform_mount_fallback_treats_attached_volumes_as_busy() {
        let mut target = image_target(PathBuf::from("disk.img"), 1024);
        target.kind = TargetKind::Disk;
        target.filesystem = Some("exfat".to_string());
        target.mountpoints = vec!["/Volumes/CARD".to_string()];
        let entries = fallback_mount_entries(
            &target,
            &[(
                PathBuf::from("/dev/rdisk2s1"),
                vec!["/Volumes/CARD2".to_string()],
            )],
        );
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.is_read_write()));
        assert!(entries
            .iter()
            .any(|entry| entry.target == PathBuf::from("/Volumes/CARD2")));
    }
}
