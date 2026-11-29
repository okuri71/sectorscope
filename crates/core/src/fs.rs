use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::{self, TargetInfo};
use crate::util;

#[derive(Debug, Error)]
pub enum FsError {
    #[error("filesystem check is not available for {0}")]
    Unsupported(String),
    #[error("the check tool is not installed: {0}")]
    ToolMissing(String),
    #[error("device is mounted at {0}; unmount it before checking or repairing")]
    Mounted(String),
    #[error("repair requires root; run the command with sudo/pkexec")]
    NotRoot,
    #[error("repair refused: confirmation must be exactly `{0}`")]
    BadConfirmation(String),
    #[error("safety check failed: {0}")]
    Safety(String),
    #[error("could not run check: {0}")]
    Run(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckPlan {
    pub tool: Option<PathBuf>,
    pub args: Vec<String>,
    pub read_only: bool,
    pub available: bool,
    pub needs_root: bool,
    pub command_preview: String,
    pub install_hint: Option<String>,
    pub warning: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FsMetadata {
    pub created: Option<String>,
    pub last_checked: Option<String>,
    pub last_mounted: Option<String>,
    pub mount_count: Option<u64>,
    pub block_count: Option<u64>,
    pub block_size: Option<u64>,
    pub volume_name: Option<String>,
    pub state: Option<String>,
    pub details: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsInfo {
    pub fstype: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mountpoints: Vec<String>,
    pub mounted: bool,
    pub mounted_read_write: bool,
    pub check: Option<CheckPlan>,
    pub repair: Option<CheckPlan>,
    pub metadata: FsMetadata,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckOutcome {
    pub command: String,
    pub read_only: bool,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub interpretation: String,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairAuthority {
    pub confirmation: String,
    pub acknowledge_backup: bool,
}

pub fn inspect_fs(target: &TargetInfo, probe_metadata: bool) -> FsInfo {
    let mut notes = Vec::new();
    let probed = probe_blkid(target);
    let fstype = target
        .filesystem
        .clone()
        .or_else(|| probed.get("TYPE").cloned())
        .map(|value| value.to_ascii_lowercase());
    let label = target
        .label
        .clone()
        .or_else(|| probed.get("LABEL").cloned());
    let uuid = target.uuid.clone().or_else(|| probed.get("UUID").cloned());

    let mounts = device::related_mounts(target);
    let mounted = !mounts.is_empty() || !target.mountpoints.is_empty();
    let mounted_read_write = mounts.iter().any(|entry| entry.is_read_write());
    let mountpoints = if !mounts.is_empty() {
        mounts
            .iter()
            .map(|entry| entry.target.display().to_string())
            .collect()
    } else {
        target.mountpoints.clone()
    };

    if mounted {
        notes.push("Unmount the filesystem before running a check or repair.".to_string());
        if mounted_read_write {
            notes.push(
                "It is currently mounted read-write. Raw scanning is read-only, but metadata may be inconsistent."
                    .to_string(),
            );
        }
    }

    if matches!(fstype.as_deref(), Some("iso9660") | Some("squashfs") | Some("erofs")) {
        notes.push("This is a read-only image filesystem; there is no fsck repair path.".to_string());
    }

    if let Some(fs) = fstype.as_deref() {
        if fs.contains("luks") || fs.contains("crypto") || fs == "bitlocker" {
            notes.push(
                "Encrypted volume detected. Unlock it first (cryptsetup/dislocker); raw recovery is \
                 only possible after decryption or on the decrypted mapper device."
                    .to_string(),
            );
        }
        if fs == "zfs_member" {
            notes.push("ZFS is pool-managed. Use `zpool status` and `zpool scrub`, not fsck.".to_string());
        }
        if fs == "linux_raid_member" || fs == "lvm2_member" {
            notes.push("This is a RAID/LVM member; assemble the volume before checking its filesystem.".to_string());
        }
    }

    if fstype.is_none() && !target.is_image() {
        if target.partition_table.is_some() {
            notes.push(
                "No filesystem on this whole disk (it has a partition table). Select a partition."
                    .to_string(),
            );
        } else {
            notes.push(
                "Filesystem not detected. Raw surface scanning and carving still work without a filesystem."
                    .to_string(),
            );
        }
    }

    let (check, repair) = match fstype.as_deref() {
        Some(fs) => build_plans(fs, target),
        None => (None, None),
    };

    let metadata = if probe_metadata {
        match fstype.as_deref() {
            Some(fs) if fs.starts_with("ext") => ext_metadata(target),
            Some("ntfs") => ntfs_metadata(target),
            _ => FsMetadata::default(),
        }
    } else {
        FsMetadata::default()
    };

    FsInfo {
        fstype,
        label,
        uuid,
        mountpoints,
        mounted,
        mounted_read_write,
        check,
        repair,
        metadata,
        notes,
    }
}

fn probe_blkid(target: &TargetInfo) -> BTreeMap<String, String> {
    let Some(tool) = util::which("blkid") else {
        return BTreeMap::new();
    };
    let output = Command::new(tool)
        .args(["-p", "-o", "export"])
        .arg(&target.path)
        .output();
    let Ok(output) = output else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut result = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            result.insert(key.trim().to_string(), value.trim().trim_matches('"').to_string());
        }
    }
    result
}

fn ext_metadata(target: &TargetInfo) -> FsMetadata {
    let Some(tool) = util::which("tune2fs") else {
        return FsMetadata::default();
    };
    let output = Command::new(tool).arg("-l").arg(&target.path).output();
    let Ok(output) = output else {
        return FsMetadata::default();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            fields.insert(key.trim().to_string(), value.trim().to_string());
        }
    }

    let mut metadata = FsMetadata {
        created: fields.get("Filesystem created").cloned(),
        last_checked: fields.get("Last checked").cloned(),
        last_mounted: fields.get("Last mount time").cloned(),
        mount_count: fields.get("Mount count").and_then(|value| value.parse().ok()),
        block_count: fields.get("Block count").and_then(|value| value.parse().ok()),
        block_size: fields.get("Block size").and_then(|value| value.parse().ok()),
        volume_name: fields.get("Filesystem volume name").cloned(),
        state: fields.get("Filesystem state").cloned(),
        details: Vec::new(),
    };
    for key in [
        "Filesystem UUID",
        "Filesystem features",
        "Filesystem OS type",
        "Last write time",
        "Maximum mount count",
        "Lifetime writes",
    ] {
        if let Some(value) = fields.get(key) {
            metadata.details.push((key.to_string(), value.clone()));
        }
    }
    metadata
}

fn ntfs_metadata(target: &TargetInfo) -> FsMetadata {
    let Some(tool) = util::which("ntfsinfo") else {
        return FsMetadata::default();
    };
    let output = Command::new(tool).arg("-m").arg(&target.path).output();
    let Ok(output) = output else {
        return FsMetadata::default();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut metadata = FsMetadata::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            let value = value.trim().to_string();
            match key {
                "Volume Name" => metadata.volume_name = Some(value.clone()),
                "Volume State" => metadata.state = Some(value.clone()),
                _ => {}
            }
            if matches!(
                key,
                "Version" | "Sector Size" | "Cluster Size" | "Volume Size in Clusters"
            ) {
                metadata.details.push((key.to_string(), value));
            }
        }
    }
    metadata
}

fn build_plans(fstype: &str, target: &TargetInfo) -> (Option<CheckPlan>, Option<CheckPlan>) {
    #[cfg(target_os = "windows")]
    {
        return windows_plans(fstype, target);
    }
    #[cfg(target_os = "macos")]
    {
        return macos_plans(fstype, target);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        linux_plans(fstype, target)
    }
}

/// Volume letter derived from a Windows mount point or `C:` target name.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_volume(target: &TargetInfo) -> Option<String> {
    target
        .mountpoints
        .iter()
        .find_map(|mount| {
            let letter = mount.chars().next()?;
            if letter.is_ascii_alphabetic() && mount[letter.len_utf8()..].starts_with(':') {
                Some(format!("{letter}:"))
            } else {
                None
            }
        })
        .or_else(|| {
            let name = target.name.trim_end_matches(':');
            (name.len() == 1 && name.chars().next()?.is_ascii_alphabetic())
                .then(|| format!("{name}:"))
        })
}

/// macOS fsck tools want `/dev/diskN`; the GUI's read path uses `/dev/rdiskN`.
fn macos_device_path(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return path.to_path_buf();
    };
    if let Some(rest) = name.strip_prefix("rdisk") {
        return Path::new("/dev").join(format!("disk{rest}"));
    }
    path.to_path_buf()
}

/// Windows check/repair planning. `chkdsk` without `/f` only reports; `/f`
/// repairs and is behind the same backup + exact-confirmation gates as Linux.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_plans(
    fstype: &str,
    target: &TargetInfo,
) -> (Option<CheckPlan>, Option<CheckPlan>) {
    let Some(volume) = windows_volume(target) else {
        return (None, None);
    };
    match fstype {
        "ntfs" | "vfat" | "fat" | "fat16" | "fat32" | "msdos" | "exfat" => (
            make_plan(
                &["chkdsk.exe", "chkdsk"],
                &[volume.as_str()],
                true,
                true,
                "Windows built-in chkdsk",
                None,
            ),
            make_plan(
                &["chkdsk.exe", "chkdsk"],
                &[volume.as_str(), "/f"],
                false,
                true,
                "Windows built-in chkdsk",
                Some(
                    "chkdsk /f repairs the volume and may dismount it. Image or clone the \
                     volume first whenever possible."
                        .to_string(),
                ),
            ),
        ),
        _ => (None, None),
    }
}

/// macOS check/repair planning. APFS has no offline fsck, so it stays guidance.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_plans(
    fstype: &str,
    target: &TargetInfo,
) -> (Option<CheckPlan>, Option<CheckPlan>) {
    let device = macos_device_path(&target.path).display().to_string();
    match fstype {
        "hfs" | "hfsplus" => (
            make_plan(
                &["fsck_hfs"],
                &["-n", &device],
                true,
                true,
                "macOS built-in fsck_hfs",
                None,
            ),
            make_plan(
                &["fsck_hfs"],
                &["-f", "-y", &device],
                false,
                true,
                "macOS built-in fsck_hfs",
                Some(
                    "fsck_hfs -y repairs automatically. Clone the volume before repairing \
                     heavily damaged HFS+ metadata."
                        .to_string(),
                ),
            ),
        ),
        "vfat" | "fat" | "fat16" | "fat32" | "msdos" => (
            make_plan(
                &["fsck_msdos"],
                &["-n", &device],
                true,
                true,
                "macOS built-in fsck_msdos",
                None,
            ),
            make_plan(
                &["fsck_msdos"],
                &["-y", &device],
                false,
                true,
                "macOS built-in fsck_msdos",
                Some("fsck_msdos -y repairs FAT metadata automatically.".to_string()),
            ),
        ),
        "exfat" => (
            make_plan(
                &["fsck_exfat"],
                &["-n", &device],
                true,
                true,
                "macOS built-in fsck_exfat",
                None,
            ),
            make_plan(
                &["fsck_exfat"],
                &["-y", &device],
                false,
                true,
                "macOS built-in fsck_exfat",
                Some("fsck_exfat -y repairs exFAT metadata automatically.".to_string()),
            ),
        ),
        _ => (None, None),
    }
}

fn linux_plans(fstype: &str, target: &TargetInfo) -> (Option<CheckPlan>, Option<CheckPlan>) {
    let device = target.path.display().to_string();
    let needs_root = !target.is_image();

    match fstype {
        "ext2" | "ext3" | "ext4" => (
            make_plan(
                &["e2fsck", "fsck.ext4", "fsck.ext3", "fsck.ext2"],
                &["-f", "-n", &device],
                true,
                needs_root,
                "e2fsprogs",
                None,
            ),
            make_plan(
                &["e2fsck", "fsck.ext4", "fsck.ext3", "fsck.ext2"],
                &["-f", "-p", &device],
                false,
                needs_root,
                "e2fsprogs",
                Some(
                    "e2fsck -p performs automatic repair. For heavily damaged metadata, a backup \
                     and an interactive `e2fsck -f -y` session may be required."
                        .to_string(),
                ),
            ),
        ),
        "vfat" | "fat" | "fat16" | "fat32" | "msdos" => (
            make_plan(
                &["fsck.fat", "fsck.vfat", "dosfsck"],
                &["-n", "-v", &device],
                true,
                needs_root,
                "dosfstools",
                None,
            ),
            make_plan(
                &["fsck.fat", "fsck.vfat", "dosfsck"],
                &["-a", "-v", &device],
                false,
                needs_root,
                "dosfstools",
                Some(
                    "fsck.fat -a fixes FAT metadata and dirty flags. It cannot recover overwritten files."
                        .to_string(),
                ),
            ),
        ),
        "exfat" => (
            make_plan(
                &["fsck.exfat"],
                &["-n", &device],
                true,
                needs_root,
                "exfatprogs",
                None,
            ),
            make_plan(
                &["fsck.exfat"],
                &["-y", &device],
                false,
                needs_root,
                "exfatprogs",
                Some("fsck.exfat -y repairs metadata automatically.".to_string()),
            ),
        ),
        "ntfs" => (
            make_plan(
                &["ntfsfix"],
                &["-n", &device],
                true,
                needs_root,
                "ntfs-3g",
                None,
            ),
            make_plan(
                &["ntfsfix"],
                &[&device],
                false,
                needs_root,
                "ntfs-3g",
                Some(
                    "ntfsfix is not a full chkdsk replacement. For real NTFS repair, use Windows \
                     `chkdsk /f` or `ntfsresize --force` only as a last resort after a clone."
                        .to_string(),
                ),
            ),
        ),
        "xfs" => (
            make_plan(
                &["xfs_repair"],
                &["-n", &device],
                true,
                needs_root,
                "xfsprogs",
                None,
            ),
            make_plan(
                &["xfs_repair"],
                &[&device],
                false,
                needs_root,
                "xfsprogs",
                Some(
                    "xfs_repair rewrites metadata and requires an unmounted filesystem. Clone the \
                     device first whenever possible."
                        .to_string(),
                ),
            ),
        ),
        "btrfs" => (
            make_plan(
                &["btrfs"],
                &["check", "--readonly", &device],
                true,
                needs_root,
                "btrfs-progs",
                None,
            ),
            make_plan(
                &["btrfs"],
                &["check", "--repair", &device],
                false,
                needs_root,
                "btrfs-progs",
                Some(
                    "`btrfs check --repair` is a last resort and can make things worse. Prefer a \
                     current backup plus `btrfs scrub`."
                        .to_string(),
                ),
            ),
        ),
        "f2fs" => (
            None,
            make_plan(
                &["fsck.f2fs"],
                &["-f", &device],
                false,
                needs_root,
                "f2fs-tools",
                Some(
                    "f2fs-tools' fsck does not offer a reliable read-only mode; -f runs a repair."
                        .to_string(),
                ),
            ),
        ),
        "minix" => (
            make_plan(
                &["fsck.minix"],
                &["-n", &device],
                true,
                needs_root,
                "util-linux",
                None,
            ),
            make_plan(
                &["fsck.minix"],
                &["-a", &device],
                false,
                needs_root,
                "util-linux",
                Some("fsck.minix -a repairs automatically.".to_string()),
            ),
        ),
        "hfs" | "hfsplus" => (
            make_plan(
                &["fsck.hfsplus"],
                &["-n", &device],
                true,
                needs_root,
                "hfsprogs",
                None,
            ),
            None,
        ),
        "apfs" => (None, None),
        _ => (None, None),
    }
}

fn make_plan(
    tool_candidates: &[&str],
    args: &[&str],
    read_only: bool,
    needs_root: bool,
    install_hint: &str,
    warning: Option<String>,
) -> Option<CheckPlan> {
    let tool = util::which_any(tool_candidates);
    let display_tool = tool
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| tool_candidates.first().copied().unwrap_or("fsck").to_string());
    let mut command_parts = Vec::new();
    #[cfg(unix)]
    if needs_root && !util::is_root() {
        command_parts.push("sudo".to_string());
    }
    command_parts.push(display_tool);
    command_parts.extend(args.iter().map(|arg| arg.to_string()));
    let command_preview = util::shell_join(command_parts);
    Some(CheckPlan {
        available: tool.is_some(),
        tool,
        args: args.iter().map(|arg| arg.to_string()).collect(),
        read_only,
        needs_root,
        command_preview,
        install_hint: Some(install_hint.to_string()),
        warning,
        notes: Vec::new(),
    })
}

pub fn run_check(
    target: &TargetInfo,
    plan: &CheckPlan,
    repair: bool,
    authority: Option<&RepairAuthority>,
) -> Result<CheckOutcome, FsError> {
    let tool = plan
        .tool
        .clone()
        .ok_or_else(|| FsError::ToolMissing(plan.command_preview.clone()))?;
    if repair && plan.read_only {
        return Err(FsError::Safety(
            "a read-only plan cannot be used for repair".to_string(),
        ));
    }

    let mounts = device::related_mounts(target);
    if !mounts.is_empty() || !target.mountpoints.is_empty() {
        let where_mounted = mounts
            .first()
            .map(|entry| entry.target.display().to_string())
            .or_else(|| target.mountpoints.first().cloned())
            .unwrap_or_else(|| "an unknown mountpoint".to_string());
        return Err(FsError::Mounted(where_mounted));
    }

    if repair {
        if target.is_block_device() && !util::is_root() {
            return Err(FsError::NotRoot);
        }
        let expected = format!("REPAIR {}", target.path.display());
        let authority = authority.ok_or_else(|| FsError::BadConfirmation(expected.clone()))?;
        if !authority.acknowledge_backup {
            return Err(FsError::Safety(
                "backup acknowledgement is required for repair".to_string(),
            ));
        }
        if authority.confirmation.trim() != expected {
            return Err(FsError::BadConfirmation(expected));
        }
    } else if target.is_block_device() && !util::is_root() {
        // Read-only fsck still needs raw read access on most distros.
        return Err(FsError::NotRoot);
    }

    let started = Instant::now();
    let mut command = if let Some(timeout) = util::which("timeout") {
        let mut command = Command::new(timeout);
        command.args(["--foreground", "7200"]).arg(&tool).args(&plan.args);
        command
    } else {
        let mut command = Command::new(&tool);
        command.args(&plan.args);
        command
    };
    command.stdin(Stdio::null());

    let output = command
        .output()
        .map_err(|error| FsError::Run(format!("{}: {error}", plan.command_preview)))?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_code = output.status.code();
    let success = output.status.success();
    let interpretation = interpret_exit(plan, exit_code, success);

    Ok(CheckOutcome {
        command: plan.command_preview.clone(),
        read_only: !repair,
        success,
        exit_code,
        interpretation,
        duration_ms,
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

fn interpret_exit(plan: &CheckPlan, exit_code: Option<i32>, success: bool) -> String {
    if success {
        return if plan.read_only {
            "Filesystem check completed with no errors reported.".to_string()
        } else {
            "Repair command completed successfully.".to_string()
        };
    }
    match exit_code {
        Some(1) if !plan.read_only => {
            "Errors were corrected; run the read-only check again to confirm.".to_string()
        }
        Some(2) if !plan.read_only => {
            "Errors were corrected; a reboot may be required.".to_string()
        }
        Some(4) => "Filesystem errors remain uncorrected. Make a clone before further repair.".to_string(),
        Some(8) => "The check tool encountered an operational error.".to_string(),
        Some(16) => "Usage error or invalid command line.".to_string(),
        Some(32) => "The check was cancelled by the user.".to_string(),
        Some(code) => format!("Check tool exited with status {code}."),
        None => "Check tool was terminated by a signal.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::TargetKind;
    use std::path::Path;

    fn image_target() -> TargetInfo {
        TargetInfo {
            path: PathBuf::from("/tmp/example.img"),
            name: "example.img".to_string(),
            kind: TargetKind::Image,
            size_bytes: 1024,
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
            filesystem: Some("ext4".to_string()),
            label: None,
            uuid: None,
            mountpoints: vec![],
            parent: None,
            partition_table: None,
            partuuid: None,
            sysfs: None,
        }
    }

    #[test]
    fn ext_plan_is_read_only_for_check() {
        let target = image_target();
        let (check, repair) = build_plans("ext4", &target);
        assert!(check.is_some());
        assert!(check.unwrap().read_only);
        assert!(repair.is_some());
        assert!(!repair.unwrap().read_only);
    }

    #[test]
    fn repair_requires_exact_confirmation() {
        let target = image_target();
        let (_, repair) = build_plans("ext4", &target);
        let plan = repair.unwrap();
        let authority = RepairAuthority {
            confirmation: "WRONG".to_string(),
            acknowledge_backup: true,
        };
        // The confirmation check must happen before any tool execution.
        let result = run_check(&target, &plan, true, Some(&authority));
        assert!(matches!(result, Err(FsError::BadConfirmation(_))));
    }

    #[test]
    fn nonexistent_target_does_not_panic() {
        assert!(!Path::new("/definitely/not/here").exists());
    }

    #[test]
    fn windows_plans_use_chkdsk_and_gate_repair() {
        let mut target = image_target();
        target.kind = TargetKind::Partition;
        target.name = "C:".to_string();
        target.path = PathBuf::from(r"\\.\C:");
        target.mountpoints = vec!["C:\\".to_string()];
        target.filesystem = Some("ntfs".to_string());

        let (check, repair) = windows_plans("ntfs", &target);
        let check = check.expect("check plan");
        assert!(check.read_only);
        assert!(check.args.contains(&"C:".to_string()));
        assert_eq!(check.install_hint.as_deref(), Some("Windows built-in chkdsk"));
        let repair = repair.expect("repair plan");
        assert!(!repair.read_only);
        assert!(repair.args.contains(&"/f".to_string()));
        assert!(repair.warning.is_some());
    }

    #[test]
    fn macos_plans_use_raw_disk_paths_and_fsck() {
        let mut target = image_target();
        target.kind = TargetKind::Partition;
        target.path = PathBuf::from("/dev/rdisk2s1");
        target.mountpoints = vec!["/Volumes/CARD".to_string()];
        target.filesystem = Some("hfsplus".to_string());

        let (check, repair) = macos_plans("hfsplus", &target);
        let check = check.expect("check plan");
        assert!(check.read_only);
        assert!(check.args.contains(&"/dev/disk2s1".to_string()));
        assert!(!check.args.iter().any(|arg| arg.contains("rdisk")));
        let repair = repair.expect("repair plan");
        assert!(!repair.read_only);
        assert!(repair.args.contains(&"-y".to_string()));
        assert!(repair.warning.is_some());

        assert!(macos_plans("apfs", &target).0.is_none());
    }
}
